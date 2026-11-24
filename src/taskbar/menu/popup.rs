//! Shared isolated Win32 popup-menu infrastructure and menu-slot coordination.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::time::Duration;

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW,
            DestroyMenu, DestroyWindow, GetCursorPos, HMENU, IsWindow, LWA_ALPHA, MENU_ITEM_FLAGS,
            PostMessageW, SW_SHOWNA, SetForegroundWindow, SetLayeredWindowAttributes, ShowWindow,
            TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
            WM_CANCELMODE, WM_NULL, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        },
    },
    core::{PCWSTR, w},
};

use super::diag;

static NEXT_MENU_TOKEN: AtomicU64 = AtomicU64::new(1);
static ACTIVE_MENU_TOKEN: AtomicU64 = AtomicU64::new(0);
static ACTIVE_POPUP_HWND: AtomicIsize = AtomicIsize::new(0);

struct PopupMenuGuard {
    token: u64,
    hwnd: AtomicIsize,
}

impl Drop for PopupMenuGuard {
    fn drop(&mut self) {
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let _ = ACTIVE_POPUP_HWND.compare_exchange(raw, 0, Ordering::AcqRel, Ordering::Acquire);
        }
        release_menu_token(self.token);
    }
}

pub(super) fn encode_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub(super) fn append_menu_text(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str) {
    let wide = encode_wide(text);
    unsafe {
        let _ = AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr()));
    }
}

pub(super) fn truncate_menu_label(label: &str, max_chars: usize) -> String {
    let mut chars = label.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Immediately claims ownership for a new menu (preempting any prior glass or native menu)
/// without ever blocking the GPUI UI thread or allowing a stale lock to starve future clicks.
pub(super) fn claim_menu_token() -> u64 {
    let token = NEXT_MENU_TOKEN.fetch_add(1, Ordering::AcqRel).max(1);
    let prev = ACTIVE_MENU_TOKEN.swap(token, Ordering::AcqRel);
    if prev != 0 {
        diag::trace("slot", || format!("preempt prev_token={prev} -> token={token}"));
        super::glass_menu::dismiss_active_menu();
        dismiss_active_popup();
    }
    token
}

pub(super) fn is_current_token(token: u64) -> bool {
    token != 0 && ACTIVE_MENU_TOKEN.load(Ordering::Acquire) == token
}

pub(super) fn release_menu_token(token: u64) {
    if token != 0 {
        let _ = ACTIVE_MENU_TOKEN.compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

pub(super) fn dismiss_active_popup() {
    let raw = ACTIVE_POPUP_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        } else {
            let _ = ACTIVE_POPUP_HWND.compare_exchange(raw, 0, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}

pub(super) fn has_live_popup() -> bool {
    let raw = ACTIVE_POPUP_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            true
        } else {
            let _ = ACTIVE_POPUP_HWND.compare_exchange(raw, 0, Ordering::AcqRel, Ordering::Acquire);
            false
        }
    }
}

/// Waits briefly for a native `TrackPopupMenu` on another thread to finish dismissing.
/// Returns `false` if a newer click already superseded `token`.
pub(super) fn wait_native_popup_closed(token: u64) -> bool {
    for _ in 0..24 {
        if !is_current_token(token) {
            return false;
        }
        if !has_live_popup() {
            return true;
        }
        dismiss_active_popup();
        std::thread::sleep(Duration::from_millis(5));
    }
    is_current_token(token)
}

/// Runs on a newly spawned native popup worker thread (never on the UI thread) so any
/// prior native or glass menu finishes dismissing before `TrackPopupMenu` takes capture.
/// Returns `false` if a newer click already superseded `token`.
fn wait_prior_menus_closed(token: u64) -> bool {
    for _ in 0..24 {
        if !is_current_token(token) {
            return false;
        }
        if !super::glass_menu::has_live_menu() && !has_live_popup() {
            return true;
        }
        super::glass_menu::dismiss_active_menu();
        dismiss_active_popup();
        std::thread::sleep(Duration::from_millis(5));
    }
    let still_current = is_current_token(token);
    if still_current {
        diag::trace("slot", || {
            format!(
                "token={token} proceeding after wait (live_glass={} live_popup={})",
                super::glass_menu::has_live_menu(),
                has_live_popup()
            )
        });
    }
    still_current
}

pub(super) fn spawn_isolated_popup_menu<B, H>(thread_name: &str, build_menu: B, on_command: H)
where
    B: FnOnce(HMENU) -> bool + Send + 'static,
    H: FnOnce(usize) + Send + 'static,
{
    let token = claim_menu_token();

    let mut pt = POINT::default();
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = GetCursorPos(&mut pt);
    }
    diag::trace("popup", || {
        format!("spawn name={thread_name} token={token} pt=({},{})", pt.x, pt.y)
    });

    if std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let guard = PopupMenuGuard {
                token,
                hwnd: AtomicIsize::new(0),
            };
            if !wait_prior_menus_closed(token) {
                diag::trace("popup", || format!("token={token} superseded before open"));
                return;
            }
            let cmd = unsafe {
                let Ok(h_inst) = GetModuleHandleW(None) else {
                    return;
                };
                let Ok(helper) = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                    w!("Static"),
                    w!(""),
                    WS_POPUP,
                    pt.x,
                    pt.y,
                    1,
                    1,
                    None,
                    None,
                    Some(h_inst.into()),
                    None,
                ) else {
                    return;
                };
                let raw = helper.0 as isize;
                guard.hwnd.store(raw, Ordering::Release);
                ACTIVE_POPUP_HWND.store(raw, Ordering::Release);
                let _ = SetLayeredWindowAttributes(helper, COLORREF(0), 0, LWA_ALPHA);
                let _ = ShowWindow(helper, SW_SHOWNA);
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let fg_ok = SetForegroundWindow(helper).as_bool();
                diag::trace("popup", || {
                    format!("token={token} helper={raw:#x} set_fg={fg_ok}")
                });

                let Ok(menu) = CreatePopupMenu() else {
                    let _ = DestroyWindow(helper);
                    return;
                };

                if !build_menu(menu) {
                    let _ = DestroyMenu(menu);
                    let _ = DestroyWindow(helper);
                    return;
                }

                let cmd = TrackPopupMenu(
                    menu,
                    TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_BOTTOMALIGN,
                    pt.x,
                    pt.y,
                    None,
                    helper,
                    None,
                );
                let _ = PostMessageW(Some(helper), WM_NULL, WPARAM(0), LPARAM(0));
                let _ = DestroyMenu(menu);
                let _ = DestroyWindow(helper);
                diag::trace("popup", || format!("token={token} closed cmd={}", cmd.0));
                cmd.0
            };
            drop(guard);

            if cmd != 0 {
                on_command(cmd as usize);
            }
        })
        .is_err()
    {
        release_menu_token(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preempted_token_release_never_clears_newer_menu_token() {
        let t1 = claim_menu_token();
        assert!(is_current_token(t1));

        let t2 = claim_menu_token();
        assert_ne!(t1, t2);
        assert!(!is_current_token(t1));
        assert!(is_current_token(t2));

        // Late drop of t1 must not clear t2.
        release_menu_token(t1);
        assert!(is_current_token(t2));

        release_menu_token(t2);
        assert!(!is_current_token(t2));
    }
}
