//! Active-window IME 中/英 status probing and IMM/TSF toggle helper.

use std::time::Duration;

use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::{
        Input::{
            Ime::ImmGetDefaultIMEWnd,
            KeyboardAndMouse::{
                GetKeyboardLayout, GetKeyboardLayoutList, VK_LWIN, VK_SHIFT, VK_SPACE,
            },
        },
        WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId, PostMessageW, SMTO_ABORTIFHUNG,
            SendMessageTimeoutW,
        },
    },
};

use crate::taskbar::pinned::send_key_chord;

const WM_IME_CONTROL: u32 = 0x0283;
const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_SETCONVERSIONMODE: usize = 0x0002;
const IMC_GETOPENSTATUS: usize = 0x0005;
const IME_CMODE_NATIVE: usize = 0x0001;

pub(super) fn toggle_ime_for_hwnd(own_hwnd: isize) {
    std::thread::Builder::new()
        .name("toggle-ime".into())
        .spawn(move || {
            let before = read_ime_label(own_hwnd);
            unsafe {
                let fg = GetForegroundWindow();
                let mut primary_lang = 0usize;
                let mut ime_wnd = HWND::default();
                if !fg.is_invalid() {
                    let tid = GetWindowThreadProcessId(fg, None);
                    let hkl = GetKeyboardLayout(tid);
                    primary_lang = (hkl.0 as usize) & 0x3FF;
                    if primary_lang == 0x04 {
                        ime_wnd = ImmGetDefaultIMEWnd(fg);
                    }
                }

                if primary_lang == 0x04 {
                    // First try flipping IME_CMODE_NATIVE via WM_IME_CONTROL.
                    if !ime_wnd.is_invalid() {
                        let mut conv: usize = 0;
                        let ok = SendMessageTimeoutW(
                            ime_wnd,
                            WM_IME_CONTROL,
                            WPARAM(IMC_GETCONVERSIONMODE),
                            LPARAM(0),
                            SMTO_ABORTIFHUNG,
                            25,
                            Some(&mut conv),
                        )
                        .0 != 0;
                        if ok {
                            let next_conv = conv ^ IME_CMODE_NATIVE;
                            let _ = PostMessageW(
                                Some(ime_wnd),
                                WM_IME_CONTROL,
                                WPARAM(IMC_SETCONVERSIONMODE),
                                LPARAM(next_conv as isize),
                            );
                            std::thread::sleep(Duration::from_millis(50));
                            let after_imc = read_ime_label(own_hwnd);
                            if after_imc != before {
                                log::debug!(
                                    "IME toggled via IMC_SETCONVERSIONMODE: {before} -> {after_imc}"
                                );
                                return;
                            }
                        }
                    }

                    // Modern TSF IMEs (e.g. WeType / 微信输入法, Microsoft Pinyin) ignore cross-process
                    // IMC_SETCONVERSIONMODE; tapping Shift toggles 中/英 directly in the active window.
                    send_key_chord(&[VK_SHIFT]);
                    std::thread::sleep(Duration::from_millis(50));
                    let after_shift = read_ime_label(own_hwnd);
                    log::debug!("IME toggled via Shift tap: {before} -> {after_shift}");
                    if after_shift == before && GetKeyboardLayoutList(None) > 1 {
                        send_key_chord(&[VK_LWIN, VK_SPACE]);
                    }
                    return;
                }

                let count = GetKeyboardLayoutList(None);
                if count > 1 {
                    send_key_chord(&[VK_LWIN, VK_SPACE]);
                    log::debug!("IME layout cycled via Win+Space (was {before})");
                }
            }
        })
        .ok();
}

pub(super) fn read_ime_label(own_ui_hwnd: isize) -> &'static str {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() || fg.0 as isize == own_ui_hwnd {
            return "英";
        }
        let tid = GetWindowThreadProcessId(fg, None);
        if tid == 0 {
            return "英";
        }
        let hkl = GetKeyboardLayout(tid);
        let primary_lang = (hkl.0 as usize) & 0x3FF;
        if primary_lang != 0x04 {
            return "英";
        }

        let ime_wnd = ImmGetDefaultIMEWnd(fg);
        if ime_wnd.is_invalid() {
            return "中";
        }
        let mut open_status: usize = 0;
        let ok = SendMessageTimeoutW(
            ime_wnd,
            WM_IME_CONTROL,
            WPARAM(IMC_GETOPENSTATUS),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            25,
            Some(&mut open_status),
        )
        .0 != 0;
        if !ok {
            return "中";
        }
        if open_status == 0 {
            return "英";
        }
        let mut conv_mode: usize = 0;
        let conv_ok = SendMessageTimeoutW(
            ime_wnd,
            WM_IME_CONTROL,
            WPARAM(IMC_GETCONVERSIONMODE),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            25,
            Some(&mut conv_mode),
        )
        .0 != 0;
        if !conv_ok || (conv_mode & IME_CMODE_NATIVE) != 0 {
            "中"
        } else {
            "英"
        }
    }
}
