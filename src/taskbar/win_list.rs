use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use gpui::RenderImage;
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{
                BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS,
                DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC,
            },
        },
        Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{
                GetCurrentProcessId, OpenProcess, PROCESS_NAME_FORMAT,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::{
            Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW},
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW,
                DestroyIcon, DestroyMenu, DestroyWindow, EnumChildWindows, EnumWindows, GCLP_HICON,
                GCLP_HICONSM, GW_OWNER, GWL_EXSTYLE, GetClassLongPtrW, GetClassNameW, GetCursorPos,
                GetForegroundWindow, GetIconInfo, GetWindow, GetWindowLongPtrW, GetWindowRect,
                GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HICON, ICON_BIG,
                ICON_SMALL, ICON_SMALL2, ICONINFO, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
                LWA_ALPHA, MF_GRAYED, MF_SEPARATOR, MF_STRING, PostMessageW, SC_CLOSE,
                SMTO_ABORTIFHUNG, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOWNA,
                SendMessageTimeoutW, SetForegroundWindow, SetLayeredWindowAttributes,
                ShowWindowAsync, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
                TrackPopupMenu, WM_GETICON, WM_NULL, WM_SYSCOMMAND, WS_EX_APPWINDOW, WS_EX_LAYERED,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{BOOL, PCWSTR, PWSTR, w},
};

static LAST_EXTERNAL_FG: AtomicIsize = AtomicIsize::new(0);
static MENU_OPEN: AtomicBool = AtomicBool::new(false);

pub fn record_external_foreground(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    if is_own_process_window(hwnd) {
        return;
    }
    LAST_EXTERNAL_FG.store(hwnd_raw, Ordering::Relaxed);
}

#[derive(Clone)]
pub struct TaskWindowItem {
    pub hwnd_raw: isize,
    pub title: String,
    pub is_active: bool,
    pub is_minimized: bool,
    pub icon: Option<Arc<RenderImage>>,
}

#[derive(Default)]
pub struct IconCache {
    by_hicon: HashMap<(isize, usize), Arc<RenderImage>>,
    by_exe: HashMap<String, Arc<RenderImage>>,
}

impl IconCache {
    pub fn resolve_for_window(
        &mut self,
        hwnd: HWND,
        class_name: &str,
        live_hwnds: &HashSet<isize>,
    ) -> Option<Arc<RenderImage>> {
        if let Some(hicon) = query_window_hicon(hwnd) {
            let key = (hwnd.0 as isize, hicon.0 as usize);
            if let Some(cached) = self.by_hicon.get(&key) {
                return Some(cached.clone());
            }
            if let Some(img) = hicon_to_render_image(hicon) {
                self.by_hicon.retain(|(h, _), _| live_hwnds.contains(h));
                self.by_hicon.insert(key, img.clone());
                return Some(img);
            }
        }

        let pid = resolve_effective_pid(hwnd, class_name);
        if let Some(exe_path) = query_process_exe_path(pid) {
            if let Some(cached) = self.by_exe.get(&exe_path) {
                return Some(cached.clone());
            }
            if let Some(img) = extract_file_icon(&exe_path) {
                if self.by_exe.len() > 64 {
                    self.by_exe.clear();
                }
                self.by_exe.insert(exe_path, img.clone());
                return Some(img);
            }
        }

        None
    }
}

pub fn extract_file_icon(path: &str) -> Option<Arc<RenderImage>> {
    let wide: Vec<u16> = OsStr::new(path).encode_wide().chain(Some(0)).collect();
    let mut sfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok == 0 || sfi.hIcon.is_invalid() {
        return None;
    }
    let img = hicon_to_render_image(sfi.hIcon);
    unsafe {
        let _ = DestroyIcon(sfi.hIcon);
    }
    img
}

pub fn enumerate_taskbar_windows(
    self_ui_hwnd_raw: isize,
    cache: &mut IconCache,
) -> Vec<TaskWindowItem> {
    let self_pid = unsafe { GetCurrentProcessId() };
    let fg = unsafe { GetForegroundWindow() };

    if !fg.is_invalid() && !is_own_process_window(fg) {
        LAST_EXTERNAL_FG.store(fg.0 as isize, Ordering::Relaxed);
    }

    // Only highlight a window as active if it is currently foreground, OR our own bar
    // momentarily took focus while clicking and `LAST_EXTERNAL_FG` points to it.
    let active_hwnd_raw = if !fg.is_invalid() && (fg.0 as isize) == self_ui_hwnd_raw {
        let last = LAST_EXTERNAL_FG.load(Ordering::Relaxed);
        let last_hwnd = HWND(last as *mut _);
        if last != 0 && unsafe { IsWindow(Some(last_hwnd)) }.as_bool() {
            last
        } else {
            0
        }
    } else {
        fg.0 as isize
    };

    struct CollectCtx {
        self_pid: u32,
        found: Vec<(HWND, String, String)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut CollectCtx) };
        if !is_taskbar_window(hwnd, ctx.self_pid) {
            return BOOL(1);
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            return BOOL(1);
        }
        let class_name = get_window_class(hwnd);
        if is_ignored_shell_window(&class_name) {
            return BOOL(1);
        }
        ctx.found.push((hwnd, title, class_name));
        BOOL(1)
    }

    let mut ctx = CollectCtx {
        self_pid,
        found: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize));
    }

    let live_set: HashSet<isize> = ctx.found.iter().map(|(h, _, _)| h.0 as isize).collect();

    ctx.found
        .into_iter()
        .map(|(hwnd, title, class_name)| {
            let hwnd_raw = hwnd.0 as isize;
            let is_minimized = unsafe { IsIconic(hwnd) }.as_bool();
            let is_active = hwnd_raw == active_hwnd_raw && !is_minimized;
            let icon = cache.resolve_for_window(hwnd, &class_name, &live_set);
            TaskWindowItem {
                hwnd_raw,
                title,
                is_active,
                is_minimized,
                icon,
            }
        })
        .collect()
}

pub fn activate_or_toggle_minimize(hwnd_raw: isize) {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let fg = GetForegroundWindow();
        let last_ext = LAST_EXTERNAL_FG.load(Ordering::Relaxed);
        let was_foreground = (fg.0 as isize == hwnd_raw)
            || (is_own_process_window(fg) && last_ext == hwnd_raw);

        if was_foreground && !IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
            LAST_EXTERNAL_FG.store(0, Ordering::Relaxed);
            return;
        }

        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        LAST_EXTERNAL_FG.store(hwnd_raw, Ordering::Relaxed);
    }
}

struct MenuOpenGuard;
impl Drop for MenuOpenGuard {
    fn drop(&mut self) {
        MENU_OPEN.store(false, Ordering::Release);
    }
}

pub fn request_window_context_menu(_owner_ui_hwnd_raw: isize, target_hwnd_raw: isize) {
    if target_hwnd_raw == 0 {
        return;
    }
    if MENU_OPEN
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let mut pt = POINT::default();
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = GetCursorPos(&mut pt);
    }

    std::thread::Builder::new()
        .name("taskbar-ctx-menu".into())
        .spawn(move || {
            let _guard = MenuOpenGuard;
            show_window_context_menu_isolated(target_hwnd_raw, pt);
        })
        .ok();
}

fn show_window_context_menu_isolated(target_hwnd_raw: isize, pt: POINT) {
    let target = HWND(target_hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(target)).as_bool() {
            return;
        }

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

        let is_min = IsIconic(target).as_bool();
        let is_max = IsZoomed(target).as_bool();

        const CMD_RESTORE_OR_MAX: usize = 1;
        const CMD_MINIMIZE: usize = 2;
        const CMD_CLOSE: usize = 3;

        if is_min || is_max {
            let _ = AppendMenuW(menu, MF_STRING, CMD_RESTORE_OR_MAX, w!("还原 (Restore)"));
        } else {
            let _ = AppendMenuW(menu, MF_STRING, CMD_RESTORE_OR_MAX, w!("最大化 (Maximize)"));
        }

        let min_flags = if is_min { MF_STRING | MF_GRAYED } else { MF_STRING };
        let _ = AppendMenuW(menu, min_flags, CMD_MINIMIZE, w!("最小化 (Minimize)"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, CMD_CLOSE, w!("关闭窗口 (Close)"));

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

        match cmd.0 as usize {
            CMD_RESTORE_OR_MAX => {
                if is_min || is_max {
                    let _ = ShowWindowAsync(target, SW_RESTORE);
                } else {
                    let _ = ShowWindowAsync(target, SW_MAXIMIZE);
                }
                let _ = SetForegroundWindow(target);
                LAST_EXTERNAL_FG.store(target_hwnd_raw, Ordering::Relaxed);
            }
            CMD_MINIMIZE => {
                let _ = ShowWindowAsync(target, SW_MINIMIZE);
                LAST_EXTERNAL_FG.store(0, Ordering::Relaxed);
            }
            CMD_CLOSE => {
                let _ = PostMessageW(Some(target), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
            }
            _ => {}
        }
    }
}

fn is_own_process_window(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid == GetCurrentProcessId()
    }
}

fn is_taskbar_window(hwnd: HWND, self_pid: u32) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == self_pid {
            return false;
        }

        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 || (ex_style & WS_EX_NOACTIVATE.0) != 0 {
            return false;
        }

        let has_owner = GetWindow(hwnd, GW_OWNER).map(|h| !h.is_invalid()).unwrap_or(false);
        if has_owner && (ex_style & WS_EX_APPWINDOW.0) == 0 {
            return false;
        }

        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }

        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_ok() && ((rc.right - rc.left) <= 0 || (rc.bottom - rc.top) <= 0) {
            return false;
        }

        true
    }
}

fn is_ignored_shell_window(class_name: &str) -> bool {
    matches!(
        class_name,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Progman"
            | "WorkerW"
            | "Windows.UI.Core.CoreWindow"
            | "ApplicationManager_ImmersiveShellWindow"
            | "TopLevelWindowForOverflowXamlIsland"
    )
}

fn get_window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..copied.max(0) as usize])
    }
}

fn get_window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..len.max(0) as usize])
}

fn query_window_hicon(hwnd: HWND) -> Option<HICON> {
    unsafe {
        for msg_arg in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
            let mut result: usize = 0;
            let sent = SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(msg_arg as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                40,
                Some(&mut result),
            );
            if sent.0 != 0 && result != 0 {
                return Some(HICON(result as *mut _));
            }
        }

        let big = GetClassLongPtrW(hwnd, GCLP_HICON);
        if big != 0 {
            return Some(HICON(big as *mut _));
        }
        let small = GetClassLongPtrW(hwnd, GCLP_HICONSM);
        if small != 0 {
            return Some(HICON(small as *mut _));
        }
    }
    None
}

fn resolve_effective_pid(hwnd: HWND, class_name: &str) -> u32 {
    let mut parent_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut parent_pid));
    }
    if class_name != "ApplicationFrameWindow" {
        return parent_pid;
    }

    struct ChildPid {
        parent_pid: u32,
        child_pid: u32,
    }
    unsafe extern "system" fn find_core_window(child: HWND, lparam: LPARAM) -> BOOL {
        let state = unsafe { &mut *(lparam.0 as *mut ChildPid) };
        let mut cpid = 0u32;
        unsafe { GetWindowThreadProcessId(child, Some(&mut cpid)) };
        if cpid != 0 && cpid != state.parent_pid {
            state.child_pid = cpid;
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut state = ChildPid {
        parent_pid,
        child_pid: 0,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(find_core_window),
            LPARAM(&mut state as *mut _ as isize),
        );
    }
    if state.child_pid != 0 {
        state.child_pid
    } else {
        parent_pid
    }
}

fn query_process_exe_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return None;
        };
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        if ok && len > 0 {
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        } else {
            None
        }
    }
}

fn hicon_to_render_image(hicon: HICON) -> Option<Arc<RenderImage>> {
    if hicon.is_invalid() {
        return None;
    }

    unsafe {
        let mut info = ICONINFO::default();
        if GetIconInfo(hicon, &mut info).is_err() {
            return None;
        }

        let result = extract_icon_bgra(&info);

        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask.into());
        }

        let (w, h, bgra) = result?;
        let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(w, h, bgra)?;
        Some(Arc::new(RenderImage::new(SmallVec::from_elem(
            Frame::new(buf),
            1,
        ))))
    }
}

unsafe fn extract_icon_bgra(info: &ICONINFO) -> Option<(u32, u32, Vec<u8>)> {
    if info.hbmColor.is_invalid() {
        return None;
    }

    let mut bmp = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            info.hbmColor.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bmp as *mut _ as *mut _),
        )
    };
    if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
        return None;
    }

    let w = bmp.bmWidth as u32;
    let h = bmp.bmHeight as u32;

    let screen_dc = unsafe { GetDC(None) };
    let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: -(h as i32), // top-down scanlines
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };

    let mut bgra = vec![0u8; (w * h * 4) as usize];
    let lines = unsafe {
        GetDIBits(
            mem_dc,
            info.hbmColor,
            0,
            h,
            Some(bgra.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };

    let has_alpha = bgra.chunks_exact(4).any(|px| px[3] != 0);
    if !has_alpha && !info.hbmMask.is_invalid() {
        let mut mask_bgra = vec![0u8; (w * h * 4) as usize];
        let mask_lines = unsafe {
            GetDIBits(
                mem_dc,
                info.hbmMask,
                0,
                h,
                Some(mask_bgra.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if mask_lines > 0 {
            for (px, mpx) in bgra.chunks_exact_mut(4).zip(mask_bgra.chunks_exact(4)) {
                px[3] = if mpx[0] == 0 { 255 } else { 0 };
            }
        }
    }

    unsafe {
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }

    if lines > 0 {
        Some((w, h, bgra))
    } else {
        None
    }
}
