use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use gpui::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[cfg(target_os = "windows")]
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{
                DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_CLOAK, DWMWA_COLOR_NONE,
                DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
                DwmSetWindowAttribute,
            },
            Gdi::{
                ClientToScreen, CreateRoundRectRgn, DeleteObject, GetMonitorInfoW,
                MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, SetWindowRgn,
            },
        },
        System::{
            SystemInformation::GetTickCount64,
            Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::{
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::{
                GWL_EXSTYLE, GetClientRect, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
                GetWindowThreadProcessId, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, IsWindow,
                MA_NOACTIVATE, PostMessageW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
                SWP_NOSIZE, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos,
                WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WINDOW_EX_STYLE, WM_LBUTTONDOWN,
                WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCRBUTTONUP, WM_RBUTTONUP, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            },
        },
    },
    core::BOOL,
};

use crate::layout::PhysRect;

#[cfg(target_os = "windows")]
const WM_ACTIVATE: u32 = 0x0006;
#[cfg(target_os = "windows")]
const WM_MOUSELEAVE: u32 = 0x02A3;

pub const FLYOUT_NONE: u8 = 0;
pub const FLYOUT_START_MENU: u8 = 1;
pub const FLYOUT_SEARCH: u8 = 2;
pub const FLYOUT_SHELL_PANEL: u8 = 3;

static DISMISSED_FLYOUT_KIND: AtomicU8 = AtomicU8::new(FLYOUT_NONE);
static DISMISSED_FLYOUT_TICK: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "windows")]
pub fn foreground_shell_flyout_hwnd() -> Option<(u8, HWND)> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return None;
        };
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            proc_handle,
            windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(proc_handle);
        if !ok || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let exe = path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let kind = match exe.as_str() {
            "startmenuexperiencehost.exe" => FLYOUT_START_MENU,
            "searchhost.exe" | "searchapp.exe" => FLYOUT_SEARCH,
            "shellexperiencehost.exe" | "controlcenter.exe" | "shellhost.exe" => FLYOUT_SHELL_PANEL,
            _ => return None,
        };
        Some((kind, fg))
    }
}

#[cfg(target_os = "windows")]
pub fn current_foreground_flyout() -> u8 {
    // Check Start menu first via FindWindowExW: on Windows 11 24H2+, Start can keep
    // SearchHost.exe as GetForegroundWindow() while StartMenuExperienceHost is open.
    if crate::taskbar::flyout::start_menu_shown() {
        return FLYOUT_START_MENU;
    }
    foreground_shell_flyout_hwnd()
        .map(|(k, _)| k)
        .unwrap_or(FLYOUT_NONE)
}

#[cfg(target_os = "windows")]
fn capture_shell_flyout_before_dismiss() {
    let kind = current_foreground_flyout();
    if kind != FLYOUT_NONE {
        DISMISSED_FLYOUT_KIND.store(kind, Ordering::Release);
        DISMISSED_FLYOUT_TICK.store(unsafe { GetTickCount64() }, Ordering::Release);
    }
}

/// Returns which shell flyout (if any) was in the foreground when the mouse was pressed on
/// the bar within the last `within_ms`, and clears the record.
#[cfg(target_os = "windows")]
pub fn take_flyout_at_press(within_ms: u64) -> u8 {
    let kind = DISMISSED_FLYOUT_KIND.swap(FLYOUT_NONE, Ordering::AcqRel);
    let elapsed =
        unsafe { GetTickCount64() }.saturating_sub(DISMISSED_FLYOUT_TICK.load(Ordering::Acquire));
    if elapsed <= within_ms {
        kind
    } else {
        FLYOUT_NONE
    }
}

#[cfg(not(target_os = "windows"))]
pub fn current_foreground_flyout() -> u8 {
    FLYOUT_NONE
}

#[cfg(not(target_os = "windows"))]
pub fn take_flyout_at_press(_within_ms: u64) -> u8 {
    FLYOUT_NONE
}

#[cfg(target_os = "windows")]
pub fn hwnd_from_gpui_window(window: &Window) -> Option<HWND> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    Some(HWND(win32.hwnd.get() as *mut core::ffi::c_void))
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn ui_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    _ref_data: usize,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            capture_shell_flyout_before_dismiss();
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_LBUTTONDOWN => {
            capture_shell_flyout_before_dismiss();
        }
        WM_RBUTTONUP | WM_NCRBUTTONUP => {
            crate::taskbar::menu::diag::trace("win32", || {
                let x = (lparam.0 as u32 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 as u32 >> 16) & 0xFFFF) as i16 as i32;
                let kind = if msg == WM_RBUTTONUP {
                    "WM_RBUTTONUP"
                } else {
                    "WM_NCRBUTTONUP"
                };
                format!(
                    "{kind} pt=({x},{y}) fg={:#x} fs_hidden={}",
                    unsafe { GetForegroundWindow().0 as isize },
                    crate::taskbar::fullscreen::is_fullscreen_hidden()
                )
            });
        }
        WM_ACTIVATE => {
            // Capture the previously active external window before our bar took focus.
            if (wparam.0 & 0xFFFF) != 0 && lparam.0 != 0 {
                crate::taskbar::tasks::record_external_foreground(lparam.0);
            }
        }
        WM_MOUSELEAVE => {
            // GPUI Windows backend does not move mouse_position offscreen on WM_MOUSELEAVE;
            // send an offscreen WM_MOUSEMOVE so button hover states reset cleanly.
            let offscreen =
                LPARAM(((-4000i16 as u16 as usize) | ((-4000i16 as u16 as usize) << 16)) as isize);
            unsafe {
                let _ = DefSubclassProc(hwnd, WM_MOUSEMOVE, WPARAM(0), offscreen);
            }
        }
        m if m == crate::taskbar::fullscreen::WM_APP_FULLSCREEN_SYNC => {
            // Read live authoritative phase instead of queued message params so rapid
            // fullscreen / Alt+Tab transitions can never apply a stale Z-order.
            let phase = crate::taskbar::fullscreen::yield_phase();
            apply_ui_fullscreen_zorder(hwnd, phase);
            let glass_raw = crate::taskbar::fullscreen::glass_hwnd_raw();
            if glass_raw != 0 {
                let glass_hwnd = HWND(glass_raw as *mut core::ffi::c_void);
                unsafe {
                    if IsWindow(Some(glass_hwnd)).as_bool() {
                        let _ = PostMessageW(Some(glass_hwnd), m, WPARAM(0), LPARAM(0));
                    }
                }
            }
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Configures the GPUI UI window as a topmost, non-activating, Alt-Tab-hidden overlay,
/// excludes it from desktop capture, and aligns its client area to `bar_phys`.
/// Must be called outside any active `RefCell<App>` borrow (e.g. from `foreground_executor`).
#[cfg(target_os = "windows")]
pub fn configure_ui_hwnd(hwnd_raw: isize, bar_phys: PhysRect, corner_radius_phys: i32) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);

    unsafe {
        let ex_style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let new_ex = ex_style | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex.0 as isize);

        // Disable Windows 11 DWM outer rectangular frame/border/rounding
        let policy = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            &policy as *const _ as *const _,
            std::mem::size_of_val(&policy) as u32,
        );
        let border_none = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border_none as *const _ as *const _,
            std::mem::size_of_val(&border_none) as u32,
        );
        let no_round = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &no_round as *const _ as *const _,
            std::mem::size_of_val(&no_round) as u32,
        );

        // Capture exclusion is chosen later. WGC keeps WDA_NONE so screenshots show
        // the bar. Desktop Duplication sets WDA_EXCLUDEFROMCAPTURE before DuplicateOutput.
        register_bar_hwnd(hwnd_raw);

        // Align exact Client Area to bar_phys (compensating for any GPUI WM_NCCALCSIZE insets)
        let mut win_rect = RECT::default();
        let mut client_rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut win_rect);
        let _ = GetClientRect(hwnd, &mut client_rect);
        let mut client_tl = POINT { x: 0, y: 0 };
        let _ = ClientToScreen(hwnd, &mut client_tl);

        let ox = client_tl.x - win_rect.left;
        let oy = client_tl.y - win_rect.top;
        let border_w = (win_rect.right - win_rect.left) - (client_rect.right - client_rect.left);
        let border_h = (win_rect.bottom - win_rect.top) - (client_rect.bottom - client_rect.top);

        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            bar_phys.left - ox,
            bar_phys.top - oy,
            bar_phys.width() + border_w,
            bar_phys.height() + border_h,
            SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );

        // Clip GPUI's outer WM_NCCALCSIZE resize frame and rounded corners outside the bar pill
        // so clicks right above/around the visible bar pass cleanly to underlying apps.
        // Passing 0 ellipse diameter (flush_bottom_left) preserves corner hit-testing at (0, bottom - 1).
        let diam = corner_radius_phys.max(0) * 2;
        let rgn = CreateRoundRectRgn(
            ox,
            oy,
            ox + bar_phys.width() + 1,
            oy + bar_phys.height() + 1,
            diam,
            diam,
        );
        if !rgn.is_invalid() && SetWindowRgn(hwnd, Some(rgn), true) == 0 {
            let _ = DeleteObject(rgn.into());
        }

        let _ = SetWindowSubclass(hwnd, Some(ui_subclass_proc), 3001, 0);
    }
}

/// Cloaks or uncloaks a window at the DWM compositor level without `SW_HIDE`/`SW_SHOW`
/// or cross-thread `WndProc` re-entrancy (`RefCell` safe).
#[cfg(target_os = "windows")]
pub fn set_window_cloaked(hwnd_raw: isize, cloaked: bool) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let val = BOOL::from(cloaked);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CLOAK,
                &val as *const _ as *const _,
                std::mem::size_of_val(&val) as u32,
            );
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn set_window_cloaked(_hwnd_raw: isize, _cloaked: bool) {}

#[cfg(target_os = "windows")]
pub(crate) fn has_topmost_style(hwnd: HWND) -> bool {
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    (ex & WS_EX_TOPMOST.0) != 0
}

/// Moves `hwnd` immediately after `insert_after` in Z-order without activating or resizing.
#[cfg(target_os = "windows")]
pub(crate) fn set_window_zorder(hwnd: HWND, insert_after: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(insert_after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// Places `ui_hwnd` behind the active fullscreen window or back on `HWND_TOPMOST`.
#[cfg(target_os = "windows")]
fn apply_ui_fullscreen_zorder(hwnd: HWND, phase: crate::taskbar::fullscreen::YieldPhase) {
    unsafe {
        match phase {
            crate::taskbar::fullscreen::YieldPhase::Yielded { fg_hwnd, .. } => {
                set_window_zorder(hwnd, HWND_NOTOPMOST);
                if fg_hwnd != 0 {
                    let fg = HWND(fg_hwnd as *mut core::ffi::c_void);
                    if IsWindow(Some(fg)).as_bool() && !has_topmost_style(fg) {
                        set_window_zorder(hwnd, fg);
                    }
                } else {
                    set_window_zorder(hwnd, HWND_BOTTOM);
                }
            }
            crate::taskbar::fullscreen::YieldPhase::Visible
            | crate::taskbar::fullscreen::YieldPhase::PendingUncloak => {
                set_window_zorder(hwnd, HWND_TOPMOST);
                crate::taskbar::shell_bar::ensure_tray_hidden_on_resume();
            }
        }
    }
}

#[cfg(target_os = "windows")]
static BAR_HWNDS: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Records a UI or glass HWND so every capture session can exclude the whole bar.
#[cfg(target_os = "windows")]
pub fn register_bar_hwnd(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let mut hwnds = BAR_HWNDS.lock().unwrap_or_else(|err| err.into_inner());
    if !hwnds.contains(&hwnd_raw) {
        hwnds.push(hwnd_raw);
    }
}

#[cfg(target_os = "windows")]
pub fn bar_hwnds() -> Vec<HWND> {
    let hwnds = BAR_HWNDS.lock().unwrap_or_else(|err| err.into_inner());
    hwnds
        .iter()
        .copied()
        .map(|raw| HWND(raw as *mut core::ffi::c_void))
        .filter(|hwnd| unsafe { IsWindow(Some(*hwnd)) }.as_bool())
        .collect()
}

/// `exclude` selects `WDA_EXCLUDEFROMCAPTURE` for Desktop Duplication.
/// WGC passes `false`, which is `WDA_NONE`, so screenshots and recordings show the bar.
/// Call this before `DuplicateOutput` when falling back, after the windows exist.
#[cfg(target_os = "windows")]
pub fn set_bar_capture_exclusion(exclude: bool) {
    let affinity = if exclude {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    for hwnd in bar_hwnds() {
        let _ = unsafe { SetWindowDisplayAffinity(hwnd, affinity) };
    }
}

/// Live screen coordinates of the bar window's client origin `(0, 0)` in physical pixels.
#[cfg(target_os = "windows")]
pub fn client_origin_phys(hwnd_raw: isize) -> Option<(i32, i32)> {
    if hwnd_raw == 0 {
        return None;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() && ClientToScreen(hwnd, &mut pt).as_bool() {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn client_origin_phys(_hwnd_raw: isize) -> Option<(i32, i32)> {
    None
}

/// Work area of the monitor that contains `(x, y)`, in physical pixels.
#[cfg(target_os = "windows")]
pub fn work_area_at(x: i32, y: i32) -> Option<PhysRect> {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let work = info.rcWork;
        Some(PhysRect {
            left: work.left,
            top: work.top,
            right: work.right,
            bottom: work.bottom,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeSubsystem {
    WindowsGui,
    WindowsCui,
    Other(u16),
}

/// Reads the PE optional-header `Subsystem` field of a Windows executable without loading it.
/// Returns `None` if the file cannot be opened or is not a valid PE32/PE32+ image.
pub fn read_pe_subsystem(path: &std::path::Path) -> Option<PeSubsystem> {
    let mut file = std::fs::File::open(path).ok()?;
    parse_pe_subsystem(&mut file)
}

fn parse_pe_subsystem<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Option<PeSubsystem> {
    use std::io::SeekFrom;

    let mut dos = [0u8; 64];
    reader.read_exact(&mut dos).ok()?;
    if &dos[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]) as u64;
    if pe_offset < 64 {
        return None;
    }

    // 4-byte "PE\0\0" + 20-byte COFF header + first 70 bytes of Optional Header
    // (`Subsystem` sits at offset 68 in both PE32 and PE32+ optional headers -> 24 + 68 = 92).
    reader.seek(SeekFrom::Start(pe_offset)).ok()?;
    let mut pe = [0u8; 94];
    reader.read_exact(&mut pe).ok()?;
    if &pe[0..4] != b"PE\0\0" {
        return None;
    }
    let magic = u16::from_le_bytes([pe[24], pe[25]]);
    if magic != 0x010b && magic != 0x020b {
        return None;
    }
    let subsystem = u16::from_le_bytes([pe[92], pe[93]]);
    Some(match subsystem {
        2 => PeSubsystem::WindowsGui,
        3 => PeSubsystem::WindowsCui,
        other => PeSubsystem::Other(other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn synthetic_pe(magic: u16, subsystem: u16) -> Vec<u8> {
        let pe_off = 0x80usize;
        let mut buf = vec![0u8; pe_off + 96];
        buf[0..2].copy_from_slice(b"MZ");
        buf[60..64].copy_from_slice(&(pe_off as u32).to_le_bytes());
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        buf[pe_off + 24..pe_off + 26].copy_from_slice(&magic.to_le_bytes());
        buf[pe_off + 92..pe_off + 94].copy_from_slice(&subsystem.to_le_bytes());
        buf
    }

    #[test]
    fn parses_pe32_and_pe32_plus_subsystems() {
        assert_eq!(
            parse_pe_subsystem(&mut Cursor::new(synthetic_pe(0x020b, 2))),
            Some(PeSubsystem::WindowsGui)
        );
        assert_eq!(
            parse_pe_subsystem(&mut Cursor::new(synthetic_pe(0x010b, 3))),
            Some(PeSubsystem::WindowsCui)
        );
        assert_eq!(
            parse_pe_subsystem(&mut Cursor::new(b"not a pe file".as_slice())),
            None
        );
    }
}
