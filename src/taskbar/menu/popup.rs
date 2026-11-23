//! Shared isolated Win32 popup-menu infrastructure.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::{
    Win32::{
        Foundation::{COLORREF, LPARAM, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW,
            DestroyMenu, DestroyWindow, GetCursorPos, HMENU, LWA_ALPHA, MENU_ITEM_FLAGS,
            PostMessageW, SW_SHOWNA, SetForegroundWindow, SetLayeredWindowAttributes,
            ShowWindowAsync, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
            TrackPopupMenu, WM_NULL, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        },
    },
    core::{PCWSTR, w},
};

static MENU_OPEN: AtomicBool = AtomicBool::new(false);

struct MenuOpenGuard;

impl Drop for MenuOpenGuard {
    fn drop(&mut self) {
        end_menu();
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

pub(super) fn try_begin_menu() -> bool {
    MENU_OPEN
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

pub(super) fn end_menu() {
    MENU_OPEN.store(false, Ordering::Release);
}

pub(super) fn spawn_isolated_popup_menu<B, H>(thread_name: &str, build_menu: B, on_command: H)
where
    B: FnOnce(HMENU) -> bool + Send + 'static,
    H: FnOnce(usize) + Send + 'static,
{
    if !try_begin_menu() {
        return;
    }

    let mut pt = POINT::default();
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = GetCursorPos(&mut pt);
    }

    if std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let _guard = MenuOpenGuard;
            unsafe {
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
                let _ = SetLayeredWindowAttributes(helper, COLORREF(0), 0, LWA_ALPHA);
                let _ = ShowWindowAsync(helper, SW_SHOWNA);
                let _ = SetForegroundWindow(helper);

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

                if cmd.0 != 0 {
                    on_command(cmd.0 as usize);
                }
            }
        })
        .is_err()
    {
        end_menu();
    }
}
