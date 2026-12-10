//! Background STA icon resolver that patches deferred Jump List icons into the live menu.

use std::sync::{Mutex, OnceLock};

use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

use super::model::{MenuIcon, MenuState};
use super::popup::is_current_token;
use super::render::{blit_icon_bilinear, composite_row_band, publish_dirty_bands};
use crate::taskbar::jumplist::JumpIconSpec;
use crate::taskbar::popup::IconBitmap;

pub(super) const WM_APP_MENU_ICONS: u32 = WM_APP + 0x22;

static PENDING_ICON_UPDATES: Mutex<Vec<IconUpdate>> = Mutex::new(Vec::new());
static ICON_WORKER: OnceLock<std::sync::mpsc::Sender<IconJob>> = OnceLock::new();

struct IconJob {
    token: u64,
    host_hwnd: isize,
    items: Vec<(usize, JumpIconSpec)>,
}

pub(super) struct IconUpdate {
    token: u64,
    row_index: usize,
    icon: Option<IconBitmap>,
}

pub(super) fn enqueue_icon_job(host_hwnd: isize, token: u64, items: Vec<(usize, JumpIconSpec)>) {
    if host_hwnd == 0 {
        return;
    }
    let tx = ICON_WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<IconJob>();
        let _ = std::thread::Builder::new()
            .name("glass-menu-icons".to_string())
            .spawn(move || run_icon_worker(rx));
        tx
    });
    let _ = tx.send(IconJob {
        token,
        host_hwnd,
        items,
    });
}

fn run_icon_worker(rx: std::sync::mpsc::Receiver<IconJob>) {
    let _com = crate::win32::com::ComGuard::sta();
    while let Ok(mut job) = rx.recv() {
        // Always jump straight to the newest open menu if a newer job is queued.
        while let Ok(newer) = rx.try_recv() {
            job = newer;
        }
        if !is_current_token(job.token) {
            continue;
        }
        let host = HWND(job.host_hwnd as *mut core::ffi::c_void);
        for (row_index, spec) in job.items {
            if !is_current_token(job.token) {
                break;
            }
            let icon = crate::taskbar::jumplist::resolve_jump_icon(&spec);
            if !is_current_token(job.token) {
                break;
            }
            let should_post = if let Ok(mut queue) = PENDING_ICON_UPDATES.lock() {
                let was_empty = queue.is_empty();
                queue.push(IconUpdate {
                    token: job.token,
                    row_index,
                    icon,
                });
                was_empty
            } else {
                false
            };
            if should_post {
                unsafe {
                    let _ = PostMessageW(Some(host), WM_APP_MENU_ICONS, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

pub(super) fn take_pending_icon_updates() -> Vec<IconUpdate> {
    PENDING_ICON_UPDATES
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

pub(super) fn apply_icon_updates(state: &mut MenuState, updates: Vec<IconUpdate>) {
    let icon_sz = state.icon_sz.max(1);
    let mut dirty_bands: Vec<(u32, u32)> = Vec::new();
    for update in updates {
        if update.token != state.token {
            continue;
        }
        let Some(row) = state.rows.get_mut(update.row_index) else {
            continue;
        };
        if !matches!(row.icon, Some(MenuIcon::Pending(_))) {
            continue;
        }
        let enabled = row.enabled;
        row.icon = update.icon.clone().map(MenuIcon::Bitmap);
        if let Some(bmp) = update.icon {
            if let Some(top) = state.tops.get(update.row_index).copied() {
                let icon_y = top + (state.row_h - icon_sz) / 2;
                let opacity = if enabled { 1.0 } else { 0.55 };
                blit_icon_bilinear(
                    &mut state.content_pixels,
                    state.width,
                    state.height,
                    &bmp,
                    state.pad_x,
                    icon_y,
                    icon_sz,
                    icon_sz,
                    opacity,
                );
                if let Some(band) = composite_row_band(
                    state,
                    update.row_index,
                    state.rendered_hot == Some(update.row_index),
                ) {
                    dirty_bands.push(band);
                }
            }
        }
    }
    if !dirty_bands.is_empty() && state.generation != 0 {
        publish_dirty_bands(state, &dirty_bands);
    }
}
