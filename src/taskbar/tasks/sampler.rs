//! Background STA thread for taskbar window enumeration and icon extraction.
//!
//! Keeps `EnumWindows`, `DwmGetWindowAttribute`, COM `IPropertyStore`, `WM_GETICON`,
//! and shell icon extraction completely off the GPUI UI thread so 120Hz animations and
//! popup transitions never hitch when new windows open or icons reprobe.

use std::future::Future;
use std::sync::{
    Arc, Condvar, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::task::{Poll, Waker};
use std::time::Duration;

use gpui::RenderImage;

use super::enumerate::enumerate_taskbar_windows;
use super::icons::IconCache;
use super::model::TaskWindowItem;

/// Fallback poll interval for rare background title/close changes that do not fire
/// `EVENT_SYSTEM_FOREGROUND` / `MINIMIZESTART` / `MINIMIZEEND` (those wake immediately in <1ms).
const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

static SAMPLER_STARTED: AtomicBool = AtomicBool::new(false);
static SAMPLE_GEN: AtomicU64 = AtomicU64::new(0);
static FIRST_SAMPLE_WAKER: Mutex<Option<Waker>> = Mutex::new(None);

#[derive(Default)]
struct PublishedSample {
    generation: u64,
    items: Vec<TaskWindowItem>,
}

fn published_sample() -> &'static Mutex<PublishedSample> {
    static SNAPSHOT: OnceLock<Mutex<PublishedSample>> = OnceLock::new();
    SNAPSHOT.get_or_init(|| Mutex::new(PublishedSample::default()))
}

fn wake_signal() -> &'static (Mutex<u64>, Condvar) {
    static WAKE: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();
    WAKE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

fn publish_sample(items: Vec<TaskWindowItem>) {
    let next_gen = {
        let mut guard = published_sample()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.generation = guard.generation.wrapping_add(1).max(1);
        guard.items = items;
        guard.generation
    };
    SAMPLE_GEN.store(next_gen, Ordering::Release);
    if next_gen == 1 {
        wake_first_sample_waiter();
    }
}

fn wake_first_sample_waiter() {
    if let Some(waker) = FIRST_SAMPLE_WAKER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        waker.wake();
    }
}

fn icon_ptr(icon: &Option<Arc<RenderImage>>) -> usize {
    icon.as_ref().map_or(0, |img| Arc::as_ptr(img) as usize)
}

fn items_changed(prev: &[TaskWindowItem], next: &[TaskWindowItem]) -> bool {
    if prev.len() != next.len() {
        return true;
    }
    prev.iter().zip(next.iter()).any(|(a, b)| {
        a.hwnd_raw != b.hwnd_raw
            || a.app_key != b.app_key
            || a.aumid != b.aumid
            || a.exe_path != b.exe_path
            || a.is_packaged != b.is_packaged
            || a.relaunch_command != b.relaunch_command
            || a.title != b.title
            || a.is_active != b.is_active
            || a.is_minimized != b.is_minimized
            || a.is_uac != b.is_uac
            || icon_ptr(&a.icon) != icon_ptr(&b.icon)
    })
}

/// Spawns the background window-enumeration & icon-extraction thread (idempotent).
pub fn start_window_sampler(ui_hwnd_raw: isize) {
    if SAMPLER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let spawn_res = std::thread::Builder::new()
        .name("task-window-sampler".into())
        .spawn(move || {
            let _com = crate::win32::com::ComGuard::sta();
            let mut icon_cache = IconCache::default();

            // Always publish an initial snapshot immediately so startup uncloaks with the
            // full window list even if another window is currently fullscreen.
            let mut prev = enumerate_taskbar_windows(ui_hwnd_raw, &mut icon_cache);
            publish_sample(prev.clone());

            let (lock, cv) = wake_signal();
            let mut seen_seq = *lock.lock().unwrap_or_else(|e| e.into_inner());

            loop {
                {
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard == seen_seq {
                        let (after, _) = cv
                            .wait_timeout(guard, SAMPLE_INTERVAL)
                            .unwrap_or_else(|e| e.into_inner());
                        seen_seq = *after;
                    } else {
                        seen_seq = *guard;
                    }
                }

                if crate::glass::control::is_desktop_paused()
                    || crate::taskbar::fullscreen::is_fullscreen_hidden()
                {
                    continue;
                }

                let next = enumerate_taskbar_windows(ui_hwnd_raw, &mut icon_cache);
                if items_changed(&prev, &next) {
                    publish_sample(next.clone());
                    prev = next;
                }
            }
        });

    if let Err(err) = spawn_res {
        log::error!("failed to spawn task-window-sampler thread: {err}");
        // Unblock any startup waiter even in the unlikely event of thread spawn failure.
        if SAMPLE_GEN.load(Ordering::Acquire) == 0 {
            SAMPLE_GEN.store(1, Ordering::Release);
            wake_first_sample_waiter();
        }
    }
}

/// Wakes the background sampler immediately (e.g. on foreground/minimize WinEvents or
/// fullscreen resume) instead of waiting for the next 150ms fallback tick.
pub fn request_window_sample() {
    if !SAMPLER_STARTED.load(Ordering::Acquire) {
        return;
    }
    let (lock, cv) = wake_signal();
    let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    cv.notify_one();
}

/// Lock-free generation counter (`0` before the first sample completes).
pub fn window_sample_generation() -> u64 {
    SAMPLE_GEN.load(Ordering::Acquire)
}

/// Clones the latest background-sampled window list together with its generation.
pub fn current_window_sample() -> (u64, Vec<TaskWindowItem>) {
    let guard = published_sample()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    (guard.generation, guard.items.clone())
}

/// Resolves as soon as the background sampler finishes publishing its initial snapshot.
pub fn wait_first_window_sample() -> impl Future<Output = ()> {
    std::future::poll_fn(|cx| {
        if SAMPLE_GEN.load(Ordering::Acquire) > 0 {
            return Poll::Ready(());
        }
        *FIRST_SAMPLE_WAKER
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
        if SAMPLE_GEN.load(Ordering::Acquire) > 0 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Frame, ImageBuffer, Rgba};
    use smallvec::SmallVec;

    fn fake_item(hwnd_raw: isize, title: &str, active: bool) -> TaskWindowItem {
        TaskWindowItem {
            hwnd_raw,
            app_key: format!("app-{hwnd_raw}"),
            aumid: None,
            exe_path: None,
            is_packaged: false,
            relaunch_command: None,
            title: title.to_string(),
            is_active: active,
            is_minimized: false,
            is_uac: false,
            icon: None,
        }
    }

    fn fake_icon() -> Arc<RenderImage> {
        let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(1, 1, vec![255, 255, 255, 255])
            .expect("1x1 rgba");
        Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(buf), 1)))
    }

    #[test]
    fn items_changed_ignores_identical_snapshots_and_detects_state_or_icon_updates() {
        let icon_a = fake_icon();
        let icon_b = fake_icon();

        let mut prev = vec![fake_item(1, "Editor", true)];
        prev[0].icon = Some(icon_a.clone());

        let mut same = vec![fake_item(1, "Editor", true)];
        same[0].icon = Some(icon_a.clone());
        assert!(!items_changed(&prev, &same));

        let mut renamed = same.clone();
        renamed[0].title = "Editor *".to_string();
        assert!(items_changed(&prev, &renamed));

        let mut deactivated = same.clone();
        deactivated[0].is_active = false;
        assert!(items_changed(&prev, &deactivated));

        let mut reprobed_icon = same.clone();
        reprobed_icon[0].icon = Some(icon_b);
        assert!(items_changed(&prev, &reprobed_icon));

        let extra = vec![same[0].clone(), fake_item(2, "Terminal", false)];
        assert!(items_changed(&prev, &extra));
    }
}
