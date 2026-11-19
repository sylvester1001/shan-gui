use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use gpui::RenderImage;
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;
use windows::{
    Win32::{
        Foundation::{COLORREF, ERROR_SUCCESS, HWND, LPARAM, POINT, PROPERTYKEY, RECT, SIZE, WPARAM},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{
                BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS,
                DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, ReleaseDC,
            },
        },
        Storage::{
            EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchIconResource},
            FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
            Packaging::Appx::GetApplicationUserModelId,
        },
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
                StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
            },
            LibraryLoader::GetModuleHandleW,
            Threading::{
                GetCurrentProcessId, OpenProcess, PROCESS_NAME_FORMAT,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::{
            Shell::{
                ExtractIconExW, IShellItemImageFactory,
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON,
                SHGetFileInfoW, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW,
                DestroyIcon, DestroyMenu, DestroyWindow, EnumChildWindows, EnumWindows, GCLP_HICON,
                GCLP_HICONSM, GW_OWNER, GWL_EXSTYLE, GetClassLongPtrW, GetClassNameW, GetCursorPos,
                GetForegroundWindow, GetIconInfo, GetWindow, GetWindowLongPtrW, GetWindowRect,
                GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HICON, HMENU,
                ICON_BIG, ICON_SMALL, ICON_SMALL2, ICONINFO, IsIconic, IsWindow, IsWindowVisible,
                IsZoomed, LWA_ALPHA, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_SEPARATOR,
                MF_STRING, MF_UNCHECKED, PostMessageW, SC_CLOSE, SMTO_ABORTIFHUNG, SW_MAXIMIZE, SW_MINIMIZE,
                SW_RESTORE, SW_SHOWNA, SendMessageTimeoutW, SetForegroundWindow,
                SetLayeredWindowAttributes, ShowWindowAsync, TPM_BOTTOMALIGN, TPM_NONOTIFY,
                TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_GETICON, WM_NULL, WM_SYSCOMMAND,
                WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
                WS_POPUP,
            },
        },
    },
    core::{BOOL, PCWSTR, PWSTR, w},
};

use crate::config::{
    BarConfig, CombineMode, InactiveCardStyle, ResolvedAlignment, ResolvedCombineMode,
    SystemTaskbarSettings, TaskbarAlignment, UiFontPreset,
};

static LAST_EXTERNAL_FG: AtomicIsize = AtomicIsize::new(0);
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
static BAR_CONFIG_DIRTY: AtomicBool = AtomicBool::new(false);
static BAR_TOGGLE_TAKEOVER_REQUESTED: AtomicBool = AtomicBool::new(false);
static BAR_QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn take_bar_config_dirty() -> bool {
    BAR_CONFIG_DIRTY.swap(false, Ordering::AcqRel)
}

pub fn take_bar_menu_actions() -> (bool, bool) {
    (
        BAR_TOGGLE_TAKEOVER_REQUESTED.swap(false, Ordering::AcqRel),
        BAR_QUIT_REQUESTED.swap(false, Ordering::AcqRel),
    )
}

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
    pub app_key: String,
    pub title: String,
    pub is_active: bool,
    pub is_minimized: bool,
    /// `consent.exe` UAC prompt waiting for confirmation (SYSTEM integrity).
    pub is_uac: bool,
    pub icon: Option<Arc<RenderImage>>,
}

#[derive(Clone)]
pub struct TaskAppGroup {
    pub app_key: String,
    pub label: String,
    pub is_active: bool,
    pub any_minimized: bool,
    pub all_minimized: bool,
    pub has_uac: bool,
    pub icon: Option<Arc<RenderImage>>,
    pub windows: Vec<TaskWindowItem>,
}

/// Group taskbar windows by `app_key` while preserving first-seen taskbar order.
pub fn group_windows_by_app(items: &[TaskWindowItem]) -> Vec<TaskAppGroup> {
    let mut groups: Vec<TaskAppGroup> = Vec::with_capacity(items.len());
    let mut index_by_key: HashMap<&str, usize> = HashMap::with_capacity(items.len());

    for item in items {
        if let Some(&idx) = index_by_key.get(item.app_key.as_str()) {
            let group = &mut groups[idx];
            if item.is_active {
                group.is_active = true;
                group.label = item.title.clone();
                if item.icon.is_some() {
                    group.icon = item.icon.clone();
                }
            } else if group.icon.is_none() && item.icon.is_some() {
                group.icon = item.icon.clone();
            }
            group.any_minimized |= item.is_minimized;
            group.all_minimized &= item.is_minimized;
            group.has_uac |= item.is_uac;
            group.windows.push(item.clone());
        } else {
            let idx = groups.len();
            index_by_key.insert(item.app_key.as_str(), idx);
            groups.push(TaskAppGroup {
                app_key: item.app_key.clone(),
                label: item.title.clone(),
                is_active: item.is_active,
                any_minimized: item.is_minimized,
                all_minimized: item.is_minimized,
                has_uac: item.is_uac,
                icon: item.icon.clone(),
                windows: vec![item.clone()],
            });
        }
    }

    groups
}

/// Keep existing keys in their original slots, drop disappeared keys, and append new ones.
fn stabilize_key_order<K: Eq + std::hash::Hash + Clone>(
    known_order: &mut Vec<K>,
    live_keys: impl IntoIterator<Item = K>,
) {
    let live_ordered: Vec<K> = live_keys.into_iter().collect();
    let live_set: HashSet<&K> = live_ordered.iter().collect();
    known_order.retain(|k| live_set.contains(k));

    let mut seen: HashSet<&K> = known_order.iter().collect();
    let mut to_add = Vec::new();
    for key in &live_ordered {
        if seen.insert(key) {
            to_add.push(key.clone());
        }
    }
    known_order.extend(to_add);
}

/// Preserve stable taskbar tab slots across Z-order changes when clicking windows.
pub fn stabilize_window_order(
    known_hwnds: &mut Vec<isize>,
    items: Vec<TaskWindowItem>,
) -> Vec<TaskWindowItem> {
    stabilize_key_order(known_hwnds, items.iter().map(|w| w.hwnd_raw));
    let mut by_hwnd: HashMap<isize, TaskWindowItem> =
        items.into_iter().map(|w| (w.hwnd_raw, w)).collect();
    known_hwnds
        .iter()
        .filter_map(|hwnd| by_hwnd.remove(hwnd))
        .collect()
}

/// Group windows by `app_key` while keeping compact app icon slots fixed across clicks.
pub fn group_windows_by_app_ordered(
    items: &[TaskWindowItem],
    known_apps: &mut Vec<String>,
) -> Vec<TaskAppGroup> {
    let groups = group_windows_by_app(items);
    stabilize_key_order(known_apps, groups.iter().map(|g| g.app_key.clone()));
    let mut by_key: HashMap<String, TaskAppGroup> = groups
        .into_iter()
        .map(|g| (g.app_key.clone(), g))
        .collect();
    known_apps
        .iter()
        .filter_map(|key| by_key.remove(key))
        .collect()
}

#[derive(Clone)]
struct WindowIdentity {
    app_key: String,
    aumid: Option<String>,
    relaunch_icon: Option<String>,
    exe_path: Option<String>,
    is_packaged: bool,
}

#[derive(Default)]
pub struct IconCache {
    by_hicon: HashMap<(isize, usize), Arc<RenderImage>>,
    by_exe: HashMap<String, Option<Arc<RenderImage>>>,
    by_aumid: HashMap<String, Option<Arc<RenderImage>>>,
    by_icon_spec: HashMap<String, Option<Arc<RenderImage>>>,
    identity_by_hwnd: HashMap<isize, WindowIdentity>,
}

impl IconCache {
    fn resolve_identity(
        &mut self,
        hwnd: HWND,
        class_name: &str,
        live_hwnds: &HashSet<isize>,
    ) -> WindowIdentity {
        let hwnd_raw = hwnd.0 as isize;
        if let Some(cached) = self.identity_by_hwnd.get(&hwnd_raw) {
            return cached.clone();
        }

        let ident = query_window_identity(hwnd, class_name);
        // UWP `ApplicationFrameWindow` can briefly report `ApplicationFrameHost.exe`
        // before its hosted CoreWindow finishes attaching; avoid pinning that transient state.
        let is_transient_host = class_name == "ApplicationFrameWindow"
            && !ident.is_packaged
            && ident.aumid.is_none()
            && ident
                .exe_path
                .as_deref()
                .map(|p| p.to_ascii_lowercase().ends_with("applicationframehost.exe"))
                .unwrap_or(false);

        if !is_transient_host {
            self.identity_by_hwnd.retain(|h, _| live_hwnds.contains(h));
            self.identity_by_hwnd.insert(hwnd_raw, ident.clone());
        }
        ident
    }

    pub fn resolve_app_key_and_icon(
        &mut self,
        hwnd: HWND,
        class_name: &str,
        live_hwnds: &HashSet<isize>,
    ) -> (String, Option<Arc<RenderImage>>) {
        let ident = self.resolve_identity(hwnd, class_name, live_hwnds);
        let app_key = ident.app_key.clone();

        // 1. Explicit window relaunch icon resource (PWAs, custom Shell shortcuts).
        if let Some(ref icon_spec) = ident.relaunch_icon {
            if let Some(img) = self.cached_relaunch_icon(icon_spec) {
                return (app_key, Some(img));
            }
        }

        // 2. Packaged UWP / MSIX apps (Settings, Terminal, Store, Notepad) get modern
        // unplated icons via `shell:AppsFolder\<AUMID>` rather than legacy `.exe` icons.
        let prefer_aumid = ident.is_packaged || class_name == "ApplicationFrameWindow";
        if prefer_aumid {
            if let Some(ref aumid) = ident.aumid {
                if let Some(img) = self.cached_aumid_icon(aumid) {
                    return (app_key, Some(img));
                }
            }
        }

        // 3. Classic Win32 per-window HICON (captures dynamic tabs/profiles).
        if let Some(hicon) = query_window_hicon(hwnd) {
            let key = (hwnd.0 as isize, hicon.0 as usize);
            if let Some(cached) = self.by_hicon.get(&key) {
                return (app_key, Some(cached.clone()));
            }
            if let Some(img) = hicon_to_render_image(hicon) {
                self.by_hicon.retain(|(h, _), _| live_hwnds.contains(h));
                self.by_hicon.insert(key, img.clone());
                return (app_key, Some(img));
            }
        }

        // 4. Non-packaged AUMID fallback (if window set PKEY_AppUserModel_ID without HICON).
        if !prefer_aumid {
            if let Some(ref aumid) = ident.aumid {
                if let Some(img) = self.cached_aumid_icon(aumid) {
                    return (app_key, Some(img));
                }
            }
        }

        // 5. Fallback to executable file icon.
        if let Some(ref exe_path) = ident.exe_path {
            if let Some(cached) = self.by_exe.get(exe_path) {
                if cached.is_some() {
                    return (app_key, cached.clone());
                }
            } else {
                let extracted = extract_file_icon(exe_path);
                if self.by_exe.len() > 64 {
                    self.by_exe.clear();
                }
                self.by_exe.insert(exe_path.clone(), extracted.clone());
                if extracted.is_some() {
                    return (app_key, extracted);
                }
            }
        }

        (app_key, None)
    }

    fn cached_aumid_icon(&mut self, aumid: &str) -> Option<Arc<RenderImage>> {
        if let Some(cached) = self.by_aumid.get(aumid) {
            return cached.clone();
        }
        let img = extract_aumid_icon(aumid);
        if self.by_aumid.len() > 64 {
            self.by_aumid.clear();
        }
        self.by_aumid.insert(aumid.to_string(), img.clone());
        img
    }

    fn cached_relaunch_icon(&mut self, spec: &str) -> Option<Arc<RenderImage>> {
        if let Some(cached) = self.by_icon_spec.get(spec) {
            return cached.clone();
        }
        let img = extract_icon_resource(spec);
        if self.by_icon_spec.len() > 64 {
            self.by_icon_spec.clear();
        }
        self.by_icon_spec.insert(spec.to_string(), img.clone());
        img
    }
}

/// Extract modern Shell / AppX icon via `IShellItemImageFactory` for an `AUMID`.
pub fn extract_aumid_icon(aumid: &str) -> Option<Arc<RenderImage>> {
    if aumid.is_empty() {
        return None;
    }
    let parsing_name = format!("shell:AppsFolder\\{aumid}");
    let wide: Vec<u16> = OsStr::new(&parsing_name)
        .encode_wide()
        .chain(Some(0))
        .collect();

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        struct ComUninit(bool);
        impl Drop for ComUninit {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let _com = ComUninit(hr.is_ok());

        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItemImageFactory>(
                PCWSTR(wide.as_ptr()),
                None,
            )
            .ok()?;

        let hbmp = factory
            .GetImage(
                SIZE { cx: 48, cy: 48 },
                SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK,
            )
            .ok()?;

        let img = hbitmap_to_render_image(hbmp);
        let _ = DeleteObject(hbmp.into());
        img
    }
}

fn extract_icon_resource(spec: &str) -> Option<Arc<RenderImage>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.starts_with('@') {
        return None;
    }
    let (raw_path, index) = match trimmed.rsplit_once(',') {
        Some((p, idx_str)) => (p.trim(), idx_str.trim().parse::<i32>().unwrap_or(0)),
        None => (trimmed, 0),
    };
    let clean_path = raw_path.trim_matches('"');
    if clean_path.is_empty() {
        return None;
    }

    let wide: Vec<u16> = OsStr::new(clean_path).encode_wide().chain(Some(0)).collect();
    let mut large_icon = HICON::default();
    let count = unsafe {
        ExtractIconExW(
            PCWSTR(wide.as_ptr()),
            index,
            Some(&mut large_icon),
            None,
            1,
        )
    };
    if count > 0 && !large_icon.is_invalid() {
        let img = hicon_to_render_image(large_icon);
        unsafe {
            let _ = DestroyIcon(large_icon);
        }
        return img;
    }
    extract_file_icon(clean_path)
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
            let (app_key, icon) = cache.resolve_app_key_and_icon(hwnd, &class_name, &live_set);
            let exe_path = cache
                .resolve_identity(hwnd, &class_name, &live_set)
                .exe_path;
            let is_uac = is_uac_window(exe_path.as_deref(), &class_name, &title);
            TaskWindowItem {
                hwnd_raw,
                app_key,
                title,
                is_active,
                is_minimized,
                is_uac,
                icon,
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickOutcome {
    Activated,
    Minimized,
    Ignored,
}

/// Detects the UAC consent prompt (`consent.exe`, SYSTEM integrity). When the process path is
/// unreadable we fall back to the dialog class + localized title.
fn is_uac_window(exe_path: Option<&str>, class_name: &str, title: &str) -> bool {
    if let Some(path) = exe_path {
        return path.to_ascii_lowercase().ends_with("\\consent.exe");
    }
    let uac_title = UAC_TITLES.iter().any(|t| title.contains(t));
    uac_title && matches!(class_name, "#32770" | "Credential Dialog Xaml Host")
}

const UAC_TITLES: [&str; 2] = ["用户帐户控制", "User Account Control"];

/// Target description used to find the matching button on the native `Shell_TrayWnd`.
#[derive(Clone, Debug)]
pub struct NativeButtonTarget {
    pub hwnd_raw: isize,
    pub title: String,
    pub exe_file_name: Option<String>,
    pub aumid: Option<String>,
    pub is_uac: bool,
}

/// Win11 native per-window task buttons expose `AutomationId = "Window: 0x<hwnd>"`.
pub fn native_button_exact(auto_id: &str, target: &NativeButtonTarget) -> bool {
    auto_id.eq_ignore_ascii_case(&format!("Window: 0x{:x}", target.hwnd_raw))
}

/// Fuzzy fallback: decide whether a native taskbar button (UIA `Name` / `AutomationId`)
/// belongs to `target` when the exact window id is not exposed (e.g. grouped buttons).
pub fn native_button_matches(name: &str, auto_id: &str, target: &NativeButtonTarget) -> bool {
    let name_l = name.to_lowercase();
    let id_l = auto_id.to_lowercase();
    if target.is_uac {
        return UAC_TITLES.iter().any(|t| name_l.contains(&t.to_lowercase()))
            || id_l.contains("consent");
    }
    let title_l = target.title.to_lowercase();
    if !title_l.is_empty()
        && (name_l == title_l || name_l.starts_with(&format!("{title_l} - ")))
    {
        return true;
    }
    if let Some(aumid) = target.aumid.as_deref() {
        if !aumid.is_empty() && id_l.contains(&aumid.to_lowercase()) {
            return true;
        }
    }
    if let Some(file) = target.exe_file_name.as_deref() {
        if !file.is_empty() && id_l.contains(&file.to_lowercase()) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectedState {
    Foreground,
    Minimized,
}

fn build_native_target(hwnd: HWND) -> NativeButtonTarget {
    let class_name = get_window_class(hwnd);
    let title = get_window_title(hwnd);
    let ident = query_window_identity(hwnd, &class_name);
    let exe_file_name = ident
        .exe_path
        .as_deref()
        .and_then(|p| p.rsplit('\\').next())
        .map(str::to_string);
    let is_uac = is_uac_window(ident.exe_path.as_deref(), &class_name, &title);
    NativeButtonTarget {
        hwnd_raw: hwnd.0 as isize,
        title,
        exe_file_name,
        aumid: ident.aumid,
        is_uac,
    }
}

fn window_state_reached(hwnd: HWND, expected: ExpectedState) -> bool {
    unsafe {
        match expected {
            ExpectedState::Foreground => !IsIconic(hwnd).as_bool() && GetForegroundWindow() == hwnd,
            ExpectedState::Minimized => IsIconic(hwnd).as_bool(),
        }
    }
}

/// Windows UIPI silently rejects `ShowWindowAsync` from a normal-integrity process against
/// elevated (High) or SYSTEM windows (synchronous `ShowWindow` / `CloseWindow` and native taskbar
/// UIA clicks were verified to be rejected too for elevated app windows). Verify shortly after
/// the direct attempt and, if the window did not reach the expected state, delegate the click to
/// the native taskbar button — this reliably raises the dimmed Secure Desktop UAC prompt.
/// Reliable control of elevated app windows requires running this bar elevated as well.
fn spawn_uipi_fallback(hwnd_raw: isize, expected: ExpectedState) {
    let _ = std::thread::Builder::new()
        .name("uipi-fallback".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(180));
            let hwnd = HWND(hwnd_raw as *mut _);
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() || window_state_reached(hwnd, expected) {
                return;
            }
            let target = build_native_target(hwnd);
            log::info!("[uipi-fallback] delegating to native taskbar: {target:?}");
            crate::taskbar::tray_probe::invoke_native_taskbar_window(target);
        });
}

pub fn activate_or_toggle_minimize(hwnd_raw: isize) -> ClickOutcome {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return ClickOutcome::Ignored;
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let fg = GetForegroundWindow();
        let last_ext = LAST_EXTERNAL_FG.load(Ordering::Relaxed);
        let was_foreground = (fg.0 as isize == hwnd_raw)
            || (is_own_process_window(fg) && last_ext == hwnd_raw);

        if was_foreground && !IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
            LAST_EXTERNAL_FG.store(0, Ordering::Relaxed);
            spawn_uipi_fallback(hwnd_raw, ExpectedState::Minimized);
            return ClickOutcome::Minimized;
        }

        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        LAST_EXTERNAL_FG.store(hwnd_raw, Ordering::Relaxed);
        spawn_uipi_fallback(hwnd_raw, ExpectedState::Foreground);
        ClickOutcome::Activated
    }
}

struct MenuOpenGuard;
impl Drop for MenuOpenGuard {
    fn drop(&mut self) {
        MENU_OPEN.store(false, Ordering::Release);
    }
}

fn encode_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn append_menu_text(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str) {
    let wide = encode_wide(text);
    unsafe {
        let _ = AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr()));
    }
}

fn truncate_menu_label(label: &str, max_chars: usize) -> String {
    let mut chars = label.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn spawn_isolated_popup_menu<B, H>(thread_name: &str, build_menu: B, on_command: H)
where
    B: FnOnce(HMENU) -> bool + Send + 'static,
    H: FnOnce(usize) + Send + 'static,
{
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
        MENU_OPEN.store(false, Ordering::Release);
    }
}

pub fn activate_window_foreground(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        LAST_EXTERNAL_FG.store(hwnd_raw, Ordering::Relaxed);
    }
    spawn_uipi_fallback(hwnd_raw, ExpectedState::Foreground);
}

pub fn request_window_context_menu(_owner_ui_hwnd_raw: isize, target_hwnd_raw: isize) {
    if target_hwnd_raw == 0 {
        return;
    }
    const CMD_RESTORE_OR_MAX: usize = 1;
    const CMD_MINIMIZE: usize = 2;
    const CMD_CLOSE: usize = 3;

    spawn_isolated_popup_menu(
        "taskbar-ctx-menu",
        move |menu| {
            let target = HWND(target_hwnd_raw as *mut _);
            unsafe {
                if !IsWindow(Some(target)).as_bool() {
                    return false;
                }
                let is_min = IsIconic(target).as_bool();
                let is_max = IsZoomed(target).as_bool();
                let restore_label = if is_min || is_max {
                    "还原 (Restore)"
                } else {
                    "最大化 (Maximize)"
                };
                append_menu_text(menu, MF_STRING, CMD_RESTORE_OR_MAX, restore_label);
                let min_flags = if is_min {
                    MF_STRING | MF_GRAYED
                } else {
                    MF_STRING
                };
                append_menu_text(menu, min_flags, CMD_MINIMIZE, "最小化 (Minimize)");
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                append_menu_text(menu, MF_STRING, CMD_CLOSE, "关闭窗口 (Close)");
            }
            true
        },
        move |cmd| {
            let target = HWND(target_hwnd_raw as *mut _);
            unsafe {
                if !IsWindow(Some(target)).as_bool() {
                    return;
                }
                match cmd {
                    CMD_RESTORE_OR_MAX => {
                        if IsIconic(target).as_bool() || IsZoomed(target).as_bool() {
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
                        let _ = PostMessageW(
                            Some(target),
                            WM_SYSCOMMAND,
                            WPARAM(SC_CLOSE as usize),
                            LPARAM(0),
                        );
                    }
                    _ => {}
                }
            }
        },
    );
}

/// Show a window switcher menu when clicking a grouped taskbar button with multiple windows.
pub fn request_group_window_picker(entries: Vec<(isize, String, bool)>) {
    if entries.is_empty() {
        return;
    }
    const CMD_WINDOW_BASE: usize = 100;
    const CMD_MINIMIZE_ALL: usize = 2;
    const CMD_CLOSE_ALL: usize = 3;

    let cmd_entries = entries.clone();
    spawn_isolated_popup_menu(
        "taskbar-group-picker",
        move |menu| {
            for (idx, (_, title, is_active)) in entries.iter().enumerate() {
                let flags = MF_STRING | if *is_active { MF_CHECKED } else { MF_UNCHECKED };
                let label = truncate_menu_label(title, 52);
                append_menu_text(menu, flags, CMD_WINDOW_BASE + idx, &label);
            }
            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }
            append_menu_text(menu, MF_STRING, CMD_MINIMIZE_ALL, "全部最小化 (Minimize all)");
            append_menu_text(menu, MF_STRING, CMD_CLOSE_ALL, "全部关闭 (Close all)");
            true
        },
        move |cmd| match cmd {
            CMD_MINIMIZE_ALL => {
                unsafe {
                    for (hwnd_raw, _, _) in &cmd_entries {
                        let hwnd = HWND(*hwnd_raw as *mut _);
                        if IsWindow(Some(hwnd)).as_bool() {
                            let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
                        }
                    }
                }
                LAST_EXTERNAL_FG.store(0, Ordering::Relaxed);
            }
            CMD_CLOSE_ALL => unsafe {
                for (hwnd_raw, _, _) in &cmd_entries {
                    let hwnd = HWND(*hwnd_raw as *mut _);
                    if IsWindow(Some(hwnd)).as_bool() {
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_SYSCOMMAND,
                            WPARAM(SC_CLOSE as usize),
                            LPARAM(0),
                        );
                    }
                }
            },
            id if id >= CMD_WINDOW_BASE => {
                if let Some((hwnd_raw, _, _)) = cmd_entries.get(id - CMD_WINDOW_BASE) {
                    activate_window_foreground(*hwnd_raw);
                }
            }
            _ => {}
        },
    );
}

/// Show quick taskbar alignment, combine mode, idle pill style, and shell actions menu.
pub fn request_bar_settings_menu(
    config_path: PathBuf,
    current: BarConfig,
    sys: SystemTaskbarSettings,
    takeover_active: bool,
) {
    const CMD_ALIGN_INHERIT: usize = 10;
    const CMD_ALIGN_CENTER: usize = 11;
    const CMD_ALIGN_LEFT: usize = 12;
    const CMD_COMBINE_INHERIT: usize = 20;
    const CMD_COMBINE_ALWAYS: usize = 21;
    const CMD_COMBINE_WHEN_FULL: usize = 22;
    const CMD_COMBINE_NEVER: usize = 23;
    const CMD_STYLE_CHARCOAL: usize = 30;
    const CMD_STYLE_MIST: usize = 31;
    const CMD_FONT_AUTO: usize = 35;
    const CMD_FONT_GOOGLE_SANS: usize = 34;
    const CMD_FONT_INTER: usize = 39;
    const CMD_FONT_MISANS: usize = 36;
    const CMD_FONT_NOTO: usize = 37;
    const CMD_FONT_SYSTEM: usize = 38;
    const CMD_CJK_W_400: usize = 45;
    const CMD_CJK_W_450: usize = 46;
    const CMD_CJK_W_500: usize = 47;
    const CMD_TOGGLE_TAKEOVER: usize = 40;
    const CMD_QUIT_BAR: usize = 41;

    let sys_align_label = match sys.alignment {
        ResolvedAlignment::Center => "居中",
        ResolvedAlignment::Left => "靠左",
    };
    let sys_combine_label = match sys.combine_mode {
        ResolvedCombineMode::Always => "始终",
        ResolvedCombineMode::WhenFull => "已满时",
        ResolvedCombineMode::Never => "从不",
    };

    let build_cfg = current.clone();
    spawn_isolated_popup_menu(
        "taskbar-bar-menu",
        move |menu| {
            let checked = |on: bool| MF_STRING | if on { MF_CHECKED } else { MF_UNCHECKED };
            append_menu_text(menu, MF_STRING | MF_GRAYED, 0, "任务栏对齐 (Alignment)");
            append_menu_text(
                menu,
                checked(build_cfg.alignment == TaskbarAlignment::Inherit),
                CMD_ALIGN_INHERIT,
                &format!("跟随系统 ({sys_align_label})"),
            );
            append_menu_text(
                menu,
                checked(build_cfg.alignment == TaskbarAlignment::Center),
                CMD_ALIGN_CENTER,
                "居中 (Center)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.alignment == TaskbarAlignment::Left),
                CMD_ALIGN_LEFT,
                "靠左 (Left)",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            append_menu_text(menu, MF_STRING | MF_GRAYED, 0, "合并按钮并隐藏标签 (Combine)");
            append_menu_text(
                menu,
                checked(build_cfg.combine_mode == CombineMode::Inherit),
                CMD_COMBINE_INHERIT,
                &format!("跟随系统 ({sys_combine_label})"),
            );
            append_menu_text(
                menu,
                checked(build_cfg.combine_mode == CombineMode::Always),
                CMD_COMBINE_ALWAYS,
                "始终 (仅图标)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.combine_mode == CombineMode::WhenFull),
                CMD_COMBINE_WHEN_FULL,
                "任务栏已满时",
            );
            append_menu_text(
                menu,
                checked(build_cfg.combine_mode == CombineMode::Never),
                CMD_COMBINE_NEVER,
                "从不 (图标 + 标题)",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            append_menu_text(menu, MF_STRING | MF_GRAYED, 0, "未激活标题底衬 (对比预览)");
            append_menu_text(
                menu,
                checked(build_cfg.inactive_card_style == InactiveCardStyle::SoftCharcoal),
                CMD_STYLE_CHARCOAL,
                "柔和深炭小胶囊",
            );
            append_menu_text(
                menu,
                checked(build_cfg.inactive_card_style == InactiveCardStyle::ClearMist),
                CMD_STYLE_MIST,
                "极淡暗雾通透",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            append_menu_text(menu, MF_STRING | MF_GRAYED, 0, "界面字体");
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::Auto),
                CMD_FONT_AUTO,
                "自动探测 (优先 MiSans)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::GoogleSans),
                CMD_FONT_GOOGLE_SANS,
                "Google Sans Flex (英文 + MiSans 中文)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::Inter),
                CMD_FONT_INTER,
                "Inter (开源现代英文 + MiSans 中文)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::MiSans),
                CMD_FONT_MISANS,
                "MiSans (中英统一)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::NotoSansSC),
                CMD_FONT_NOTO,
                "Noto Sans SC (中英统一)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::System),
                CMD_FONT_SYSTEM,
                "系统原生 (Segoe UI Variable)",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            append_menu_text(menu, MF_STRING | MF_GRAYED, 0, "中文字重 (CJK Weight)");
            append_menu_text(
                menu,
                checked(build_cfg.cjk_font_weight <= 425),
                CMD_CJK_W_400,
                "较轻 400 (-100 / Regular)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.cjk_font_weight > 425 && build_cfg.cjk_font_weight < 475),
                CMD_CJK_W_450,
                "适中 450 (MiSans Medium)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.cjk_font_weight >= 475),
                CMD_CJK_W_500,
                "同英文 500",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            let takeover_label = if takeover_active {
                "切换显示原生任务栏"
            } else {
                "接管并隐藏原生任务栏"
            };
            append_menu_text(menu, MF_STRING, CMD_TOGGLE_TAKEOVER, takeover_label);
            append_menu_text(menu, MF_STRING, CMD_QUIT_BAR, "退出任务栏 (Quit)");
            true
        },
        move |cmd| {
            let mut next = current.clone();
            match cmd {
                CMD_ALIGN_INHERIT => next.alignment = TaskbarAlignment::Inherit,
                CMD_ALIGN_CENTER => next.alignment = TaskbarAlignment::Center,
                CMD_ALIGN_LEFT => next.alignment = TaskbarAlignment::Left,
                CMD_COMBINE_INHERIT => next.combine_mode = CombineMode::Inherit,
                CMD_COMBINE_ALWAYS => next.combine_mode = CombineMode::Always,
                CMD_COMBINE_WHEN_FULL => next.combine_mode = CombineMode::WhenFull,
                CMD_COMBINE_NEVER => next.combine_mode = CombineMode::Never,
                CMD_STYLE_CHARCOAL => next.inactive_card_style = InactiveCardStyle::SoftCharcoal,
                CMD_STYLE_MIST => next.inactive_card_style = InactiveCardStyle::ClearMist,
                CMD_FONT_AUTO => next.font_preset = UiFontPreset::Auto,
                CMD_FONT_GOOGLE_SANS => next.font_preset = UiFontPreset::GoogleSans,
                CMD_FONT_INTER => next.font_preset = UiFontPreset::Inter,
                CMD_FONT_MISANS => next.font_preset = UiFontPreset::MiSans,
                CMD_FONT_NOTO => next.font_preset = UiFontPreset::NotoSansSC,
                CMD_FONT_SYSTEM => next.font_preset = UiFontPreset::System,
                CMD_CJK_W_400 => next.cjk_font_weight = 400,
                CMD_CJK_W_450 => next.cjk_font_weight = 450,
                CMD_CJK_W_500 => next.cjk_font_weight = 500,
                CMD_TOGGLE_TAKEOVER => {
                    BAR_TOGGLE_TAKEOVER_REQUESTED.store(true, Ordering::Release);
                    return;
                }
                CMD_QUIT_BAR => {
                    BAR_QUIT_REQUESTED.store(true, Ordering::Release);
                    return;
                }
                _ => return,
            }
            if next != current {
                if let Err(err) = next.save(&config_path) {
                    eprintln!("[bar-config] save failed: {err}");
                } else {
                    BAR_CONFIG_DIRTY.store(true, Ordering::Release);
                }
            }
        },
    );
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

        // Minimized windows may report degenerate rects; only filter zero-size visible ones.
        let mut rc = RECT::default();
        if !IsIconic(hwnd).as_bool()
            && GetWindowRect(hwnd, &mut rc).is_ok()
            && ((rc.right - rc.left) <= 0 || (rc.bottom - rc.top) <= 0)
        {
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

fn prop_store_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let mut pv = store.GetValue(key).ok()?;
        let res = PropVariantToStringAlloc(&pv).ok().map(|pw| {
            let s = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const _));
            s
        });
        let _ = PropVariantClear(&mut pv);
        res.filter(|s| !s.is_empty())
    }
}

fn query_window_identity(hwnd: HWND, class_name: &str) -> WindowIdentity {
    let (prop_aumid, relaunch_icon) = unsafe {
        match SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) {
            Ok(store) => (
                prop_store_string(&store, &PKEY_AppUserModel_ID),
                prop_store_string(&store, &PKEY_AppUserModel_RelaunchIconResource),
            ),
            Err(_) => (None, None),
        }
    };

    let pid = resolve_effective_pid(hwnd, class_name);
    let (exe_path, proc_aumid) = query_process_identity(pid);
    let is_packaged = proc_aumid.is_some();
    let aumid = prop_aumid.or(proc_aumid);

    let app_key = aumid
        .as_deref()
        .map(str::to_lowercase)
        .or_else(|| exe_path.as_deref().map(str::to_lowercase))
        .unwrap_or_else(|| format!("class:{}", class_name.to_lowercase()));

    WindowIdentity {
        app_key,
        aumid,
        relaunch_icon,
        exe_path,
        is_packaged,
    }
}

fn query_process_identity(pid: u32) -> (Option<String>, Option<String>) {
    if pid == 0 {
        return (None, None);
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return (None, None);
        };

        let mut path_buf = vec![0u16; 512];
        let mut path_len = path_buf.len() as u32;
        let path_ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(path_buf.as_mut_ptr()),
            &mut path_len,
        )
        .is_ok();
        let exe_path = (path_ok && path_len > 0)
            .then(|| String::from_utf16_lossy(&path_buf[..path_len as usize]));

        let mut aumid_len: u32 = 0;
        let probe = GetApplicationUserModelId(handle, &mut aumid_len, None);
        let proc_aumid = if aumid_len > 1 && probe != ERROR_SUCCESS {
            let mut aumid_buf = vec![0u16; aumid_len as usize];
            let err = GetApplicationUserModelId(
                handle,
                &mut aumid_len,
                Some(PWSTR(aumid_buf.as_mut_ptr())),
            );
            if err == ERROR_SUCCESS {
                let text = String::from_utf16_lossy(&aumid_buf[..aumid_len as usize])
                    .trim_end_matches('\0')
                    .to_string();
                (!text.is_empty()).then_some(text)
            } else {
                None
            }
        } else {
            None
        };

        let _ = windows::Win32::Foundation::CloseHandle(handle);
        (exe_path, proc_aumid)
    }
}

fn bgra_to_render_image(w: u32, h: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(w, h, bgra)?;
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(
        Frame::new(buf),
        1,
    ))))
}

fn hbitmap_to_render_image(hbm_color: HBITMAP) -> Option<Arc<RenderImage>> {
    if hbm_color.is_invalid() {
        return None;
    }
    let (w, h, bgra) = unsafe { extract_bitmap_bgra(hbm_color, None) }?;
    bgra_to_render_image(w, h, bgra)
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

        let mask = (!info.hbmMask.is_invalid()).then_some(info.hbmMask);
        let result = extract_bitmap_bgra(info.hbmColor, mask);

        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask.into());
        }

        let (w, h, bgra) = result?;
        bgra_to_render_image(w, h, bgra)
    }
}

unsafe fn extract_bitmap_bgra(
    hbm_color: HBITMAP,
    hbm_mask: Option<HBITMAP>,
) -> Option<(u32, u32, Vec<u8>)> {
    if hbm_color.is_invalid() {
        return None;
    }

    let mut bmp = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            hbm_color.into(),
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
            hbm_color,
            0,
            h,
            Some(bgra.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };

    let has_alpha = bgra.chunks_exact(4).any(|px| px[3] != 0);
    if !has_alpha {
        if let Some(mask) = hbm_mask {
            let mut mask_bgra = vec![0u8; (w * h * 4) as usize];
            let mask_lines = unsafe {
                GetDIBits(
                    mem_dc,
                    mask,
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
        } else if bgra.chunks_exact(4).any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0) {
            for px in bgra.chunks_exact_mut(4) {
                px[3] = 255;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_win(hwnd: isize, app_key: &str, title: &str, active: bool, minimized: bool) -> TaskWindowItem {
        TaskWindowItem {
            hwnd_raw: hwnd,
            app_key: app_key.to_string(),
            title: title.to_string(),
            is_active: active,
            is_minimized: minimized,
            is_uac: false,
            icon: None,
        }
    }

    #[test]
    fn uac_window_detection_by_exe_or_dialog_title() {
        assert!(is_uac_window(Some(r"C:\Windows\System32\consent.exe"), "", ""));
        assert!(!is_uac_window(Some(r"C:\Windows\System32\taskmgr.exe"), "#32770", "用户帐户控制"));
        assert!(is_uac_window(None, "Credential Dialog Xaml Host", "用户帐户控制"));
        assert!(is_uac_window(None, "#32770", "User Account Control"));
        assert!(!is_uac_window(None, "#32770", "Properties"));
    }

    #[test]
    fn native_button_matching_prefers_uac_then_title_then_exe() {
        let uac = NativeButtonTarget {
            hwnd_raw: 0x1,
            title: "用户帐户控制".into(),
            exe_file_name: Some("consent.exe".into()),
            aumid: None,
            is_uac: true,
        };
        assert!(native_button_matches("用户帐户控制 - 1 个运行窗口", "Appid: x", &uac));
        assert!(!native_button_matches("Firefox", "Appid: firefox.exe", &uac));

        let tm = NativeButtonTarget {
            hwnd_raw: 0x110886,
            title: "Task Manager".into(),
            exe_file_name: Some("Taskmgr.exe".into()),
            aumid: None,
            is_uac: false,
        };
        assert!(native_button_exact("Window: 0x110886", &tm));
        assert!(!native_button_exact("Window: 0x30c12", &tm));
        assert!(native_button_matches("Task Manager - 1 running window", "", &tm));
        assert!(native_button_matches("任务管理器", "Appid: C:\\Windows\\System32\\taskmgr.exe", &tm));
        assert!(!native_button_matches("Firefox", "Appid: firefox.exe", &tm));

        // "PowerShell" must not fuzzy-match the elevated "管理员:PowerShell" button.
        let ps = NativeButtonTarget {
            hwnd_raw: 0x30c12,
            title: "PowerShell".into(),
            exe_file_name: None,
            aumid: None,
            is_uac: false,
        };
        assert!(native_button_matches("PowerShell - 2 个运行窗口", "Window: 0x30c12", &ps));
        assert!(!native_button_matches("管理员:PowerShell - 2 个运行窗口", "Window: 0xa12ea", &ps));
    }

    #[test]
    fn groups_preserve_first_seen_order_and_track_state() {
        let items = vec![
            fake_win(1, "c:\\app\\code.exe", "repo-a", false, true),
            fake_win(2, "c:\\app\\chrome.exe", "Docs", false, false),
            fake_win(3, "c:\\app\\code.exe", "repo-b", true, false),
        ];
        let groups = group_windows_by_app(&items);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].app_key, "c:\\app\\code.exe");
        assert_eq!(groups[0].windows.len(), 2);
        assert!(groups[0].is_active);
        assert_eq!(groups[0].label, "repo-b");
        assert!(groups[0].any_minimized);
        assert!(!groups[0].all_minimized);

        assert_eq!(groups[1].app_key, "c:\\app\\chrome.exe");
        assert_eq!(groups[1].windows.len(), 1);
        assert!(!groups[1].is_active);
    }

    #[test]
    fn stable_order_keeps_slots_when_z_order_flips_and_drops_closed() {
        let mut known_hwnds = vec![10, 20, 30];
        let reordered = vec![
            fake_win(30, "a", "A3", true, false),
            fake_win(40, "b", "B4", false, false),
            fake_win(10, "c", "C1", false, false),
        ];
        let out = stabilize_window_order(&mut known_hwnds, reordered);
        let ids: Vec<isize> = out.iter().map(|w| w.hwnd_raw).collect();
        assert_eq!(ids, vec![10, 30, 40]);

        let mut known_apps = vec!["app_a".to_string(), "app_b".to_string()];
        let items = vec![
            fake_win(2, "app_b", "B", true, false),
            fake_win(3, "app_c", "C", false, false),
            fake_win(1, "app_a", "A", false, false),
        ];
        let groups = group_windows_by_app_ordered(&items, &mut known_apps);
        let keys: Vec<&str> = groups.iter().map(|g| g.app_key.as_str()).collect();
        assert_eq!(keys, vec!["app_a", "app_b", "app_c"]);
    }

    #[test]
    fn settings_aumid_extracts_modern_shell_icon() {
        let img = extract_aumid_icon(
            "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel",
        );
        assert!(img.is_some(), "Windows Settings AUMID icon should resolve via IShellItemImageFactory");
    }
}
