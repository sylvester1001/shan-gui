//! Single-host, zero-injection Windows 11 system tray proxy (`Shell_TrayWnd`).
//!
//! Creates a hidden topmost `Shell_TrayWnd` proxy window (plus child `TrayNotifyWnd`),
//! mirrors Explorer's cross-process safe shell window properties (`TaskbandHWND`, monitor/DPI
//! metadata) so WinUI 3 / WindowsAppSDK / `ITaskbarList::HrInit()` apps launch cleanly,
//! exclusively owns `WM_COPYDATA` `dwData == 1` (`Shell_NotifyIcon`) and `dwData == 3`
//! (`Shell_NotifyIconGetRect`), and forwards all other shell IPC (`dwData == 0/2`,
//! `WM_ACTIVATEAPP`, `WM_COMMAND`, `WM_USER+` including `WM_USER + 449` virtual desktop
//! swipe) to Explorer's real `Shell_TrayWnd`.
//!
//! Promoted icons (from `HKCU\Control Panel\NotifyIconSettings`) are published for the main
//! bar next to `^`; all remaining icons (including ShanGui's own tray icon) are published
//! for ShanGui's Liquid Glass `^` overflow popup from the exact same single source of truth.

mod promoted;
pub mod protocol;

use std::cell::RefCell;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering},
};

use gpui::RenderImage;
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            DataExchange::COPYDATASTRUCT,
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            LibraryLoader::GetModuleHandleW,
            SystemInformation::GetTickCount64,
            Threading::{
                GetCurrentProcessId, OpenProcess, PROCESS_NAME_FORMAT,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, ChangeWindowMessageFilterEx, CreateWindowExW,
            DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, FindWindowW,
            GWL_STYLE, GetForegroundWindow, GetMessageW, GetPropW, GetSystemMetrics,
            GetWindowLongW, GetWindowThreadProcessId, HICON, HWND_BROADCAST, HWND_TOPMOST,
            IsWindow, KillTimer, MSG, MSGFLT_ALLOW, PostMessageW, PostQuitMessage, RegisterClassW,
            RegisterWindowMessageW, RemovePropW, SM_CXSCREEN, SM_CYSCREEN, SMTO_ABORTIFHUNG,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
            SendMessageTimeoutW, SendNotifyMessageW, SetForegroundWindow, SetPropW, SetTimer,
            SetWindowLongW, SetWindowPos, TranslateMessage, WINDOWPOS, WM_ACTIVATEAPP, WM_APP,
            WM_CLOSE, WM_COMMAND, WM_COPYDATA, WM_DESTROY, WM_TIMER, WM_USER, WM_WINDOWPOSCHANGED,
            WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
        },
    },
    core::{PCWSTR, PWSTR, w},
};

pub use self::protocol::TrayClickKind;
use self::promoted::{
    TrayMatchCandidate, import_native_promoted_tray_icons, match_promoted_indices,
    normalize_tray_exe_path,
};
use self::protocol::{
    COPYDATA_APPBAR, COPYDATA_GET_ICON_RECT, COPYDATA_SERVICE_OBJECT, COPYDATA_TRAY_NOTIFY,
    NIF_GUID, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS,
    NIM_SETVERSION, NIS_HIDDEN, ParsedIconRectRequest, ParsedTrayPacket, WireGuid,
    build_click_messages, build_hover_messages, pack_xy_lresult, parse_icon_rect_request,
    parse_shell_tray_data,
};
use crate::config::{BarConfigWatcher, PinnedTrayIconConfig};
use crate::layout::PhysRect;
use crate::taskbar::popup::IconBitmap;
use crate::taskbar::tasks::extract_file_icon;
use crate::win32::icon::hicon_to_bgra;

const TIMER_MAINTENANCE_ID: usize = 1;
const TIMER_MAINTENANCE_MS: u32 = 1_500;
const WM_APP_RELOAD_RULES: u32 = WM_APP + 17;

/// Explorer shell message forwarded asynchronously via `PostMessageW` (ManagedShell convention)
/// to avoid cross-process SendMessage deadlocks.
const WM_SHELL_POST_FORWARD: u32 = WM_USER + 372;
/// Explorer virtual-desktop touchpad swipe message sent to the topmost `Shell_TrayWnd`.
const WM_VIRTUAL_DESKTOP_SWIPE: u32 = WM_USER + 449;

/// Explorer system tray icons already rendered natively by ShanGui's Quick Settings pill
/// (Volume, Network, Power). Bluetooth and Safely Remove Hardware are intentionally kept.
pub(super) const SUPPRESSED_SYSTEM_GUIDS: &[&str] = &[
    "{7820AE73-23E3-4229-82C1-E41CB67D5B9C}", // Volume
    "{7820AE74-23E3-4229-82C1-E41CB67D5B9C}", // Network
    "{7820AE75-23E3-4229-82C1-E41CB67D5B9C}", // Power / Battery
];

/// Cross-process safe shell properties mirrored from Explorer's `Shell_TrayWnd` onto our proxy
/// so `explorerframe!CTaskbarList::HrInit()` (used by WinUI 3 / MSIX apps like Muse) succeeds
/// instead of returning `E_NOTIMPL (0x80004001)`.
const MIRRORED_SHELL_PROPS: &[PCWSTR] = &[
    w!("TaskbandHWND"),
    w!("TaskbarMonitor"),
    w!("TaskbarDPI_NotificationArea"),
    w!("TaskbarDPI_Deskband"),
    w!("TaskbarDPI_AllTaskbars"),
    w!("IsAutoHideEnabled"),
    w!("AllowConsentToStealFocus"),
];

static HOST_STARTED: AtomicBool = AtomicBool::new(false);
static HOST_STOPPED: AtomicBool = AtomicBool::new(false);
static PROXY_HWND: AtomicIsize = AtomicIsize::new(0);
static NOTIFY_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static LAST_SELF_BROADCAST_MS: AtomicU64 = AtomicU64::new(0);
static TRAY_GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TrayIconKey {
    pub hwnd_raw: isize,
    pub uid: u32,
    pub guid: Option<WireGuid>,
}

impl TrayIconKey {
    fn matches_rect_req(&self, req: &ParsedIconRectRequest) -> bool {
        if let (Some(a), Some(b)) = (self.guid, req.guid) {
            if a == b {
                return true;
            }
        }
        req.hwnd_raw != 0 && self.hwnd_raw == req.hwnd_raw && self.uid == req.uid
    }
}

/// Snapshot of one visible tray icon (either promoted on ShanGui's bar or inside `^` overflow).
#[derive(Clone)]
pub struct TrayIconEntry {
    pub key: TrayIconKey,
    pub tooltip: String,
    pub exe_name: String,
    pub exe_path: Option<String>,
    pub icon: Option<Arc<RenderImage>>,
    pub icon_bitmap: Option<IconBitmap>,
    pub callback_message: u32,
    pub version: u32,
    pub is_self: bool,
}

impl TrayIconEntry {
    pub fn display_tooltip(&self) -> String {
        let trimmed = self.tooltip.trim();
        if !trimmed.is_empty() {
            trimmed.to_string()
        } else {
            self.exe_name.clone()
        }
    }

    /// Builds a persistent `PinnedTrayIconConfig` rule for this icon (GUID-first, then exe + uID).
    #[allow(dead_code)]
    pub fn to_pinned_config(&self) -> PinnedTrayIconConfig {
        let guid = self.key.guid.map(WireGuid::to_braced_upper);
        let exe_path = self
            .exe_path
            .as_deref()
            .map(normalize_tray_exe_path)
            .filter(|s| !s.is_empty());
        let uid = if guid.is_some() {
            None
        } else {
            Some(self.key.uid)
        };
        let label = self
            .display_tooltip()
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        PinnedTrayIconConfig {
            guid,
            exe_path,
            uid,
            label,
        }
    }
}

#[derive(Clone)]
struct CapturedTrayIcon {
    first_seen_seq: u64,
    hwnd_raw: isize,
    pid: u32,
    uid: u32,
    guid: Option<WireGuid>,
    callback_message: u32,
    version: u32,
    tooltip: String,
    exe_path: Option<String>,
    hidden: bool,
    has_ever_had_icon: bool,
    icon_hash: u64,
    icon: Option<Arc<RenderImage>>,
    icon_bitmap: Option<IconBitmap>,
}

impl CapturedTrayIcon {
    fn key(&self) -> TrayIconKey {
        TrayIconKey {
            hwnd_raw: self.hwnd_raw,
            uid: self.uid,
            guid: self.guid,
        }
    }

    fn matches_packet(&self, pkt: &ParsedTrayPacket) -> bool {
        if let (Some(a), Some(b)) = (self.guid, pkt.guid) {
            if a == b {
                return true;
            }
        }
        self.hwnd_raw == pkt.hwnd_raw && self.uid == pkt.uid
    }

    fn matches_rect_req(&self, req: &ParsedIconRectRequest) -> bool {
        self.key().matches_rect_req(req)
    }

    fn exe_name(&self) -> String {
        self.exe_path
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    }

    fn is_suppressed_system_icon(&self) -> bool {
        let Some(g) = self.guid else {
            return false;
        };
        let braced = g.to_braced_upper();
        SUPPRESSED_SYSTEM_GUIDS.iter().any(|&s| s == braced)
    }
}

#[derive(Default)]
struct PublishedTraySnapshot {
    generation: u64,
    promoted: Vec<TrayIconEntry>,
    overflow: Vec<TrayIconEntry>,
}

fn published_snapshot() -> &'static Mutex<PublishedTraySnapshot> {
    static SNAP: OnceLock<Mutex<PublishedTraySnapshot>> = OnceLock::new();
    SNAP.get_or_init(|| Mutex::new(PublishedTraySnapshot::default()))
}

#[derive(Clone, Default)]
pub struct TrayRectSnapshot {
    pub chevron_rect: Option<PhysRect>,
    pub bar_icon_rects: Vec<(TrayIconKey, PhysRect)>,
    pub overflow_popup_rect: Option<PhysRect>,
}

#[derive(Default)]
struct TrayRectRegistry {
    chevron_rect: Option<PhysRect>,
    bar_icon_rects: Vec<(TrayIconKey, PhysRect)>,
    overflow_icon_rects: Vec<(TrayIconKey, PhysRect)>,
    overflow_popup_rect: Option<PhysRect>,
}

fn rect_registry() -> &'static Mutex<TrayRectRegistry> {
    static REG: OnceLock<Mutex<TrayRectRegistry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(TrayRectRegistry::default()))
}

fn shared_pinned_rules() -> &'static Mutex<Vec<PinnedTrayIconConfig>> {
    static RULES: OnceLock<Mutex<Vec<PinnedTrayIconConfig>>> = OnceLock::new();
    RULES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Imports Windows 11 `NotifyIconSettings` promoted tray icons into `config.toml` once
/// (when `pinned_tray_icons_initialized == false`), then publishes the ordered list to
/// `tray_host`. Subsequent launches strictly use `config.toml` so order stays stable.
pub fn import_native_tray_pins_if_needed(watcher: &mut BarConfigWatcher) {
    if !watcher.config().pinned_tray_icons_initialized {
        let imported = import_native_promoted_tray_icons();
        log::info!(
            "[tray-host] imported {} promoted tray icon(s) from Windows NotifyIconSettings into config.toml",
            imported.len()
        );
        let mut next = watcher.config().clone();
        next.pinned_tray_icons = imported;
        next.pinned_tray_icons_initialized = true;
        watcher.update_and_save(next);
    }
    set_pinned_tray_icons(watcher.config().pinned_tray_icons.clone());
}

/// Replaces the active ordered list of promoted bar tray icons and immediately wakes
/// `tray-proxy-host` to re-sort and republish the bar & overflow snapshots.
pub fn set_pinned_tray_icons(rules: Vec<PinnedTrayIconConfig>) {
    apply_pinned_tray_icons(rules, false);
}

fn apply_pinned_tray_icons(rules: Vec<PinnedTrayIconConfig>, sync_republish: bool) {
    if let Ok(mut guard) = shared_pinned_rules().lock() {
        if *guard == rules {
            return;
        }
        *guard = rules;
    }
    let raw = PROXY_HWND.load(Ordering::Acquire);
    if raw != 0 {
        let hwnd = HWND(raw as *mut _);
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                if sync_republish {
                    let ok = SendMessageTimeoutW(
                        hwnd,
                        WM_APP_RELOAD_RULES,
                        WPARAM(0),
                        LPARAM(0),
                        SMTO_ABORTIFHUNG,
                        100,
                        None,
                    );
                    if ok.0 != 0 {
                        return;
                    }
                }
                let _ = PostMessageW(Some(hwnd), WM_APP_RELOAD_RULES, WPARAM(0), LPARAM(0));
            }
        }
    }
}

struct ProxyState {
    self_pid: u32,
    next_seq: u64,
    icons: Vec<CapturedTrayIcon>,
    pinned_rules: Vec<PinnedTrayIconConfig>,
    last_promoted_sig: Vec<(isize, u32, String, u64)>,
    last_overflow_sig: Vec<(isize, u32, String, u64)>,
}

thread_local! {
    static PROXY_STATE: RefCell<Option<ProxyState>> = const { RefCell::new(None) };
}

/// Finds Explorer's real `Shell_TrayWnd`, strictly skipping ShanGui's own proxy `Shell_TrayWnd`.
///
/// Lock-free and allocation-free so it is safe to call even from crash recovery hooks.
pub fn find_native_shell_tray_hwnd() -> Option<HWND> {
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut prev = HWND::default();
    unsafe {
        loop {
            let Ok(next) = FindWindowExW(
                None,
                (!prev.is_invalid()).then_some(prev),
                w!("Shell_TrayWnd"),
                PCWSTR::null(),
            ) else {
                return None;
            };
            if next.is_invalid() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(next, Some(&mut pid));
            if pid != 0 && pid != self_pid {
                return Some(next);
            }
            prev = next;
        }
    }
}

/// Returns true right after ShanGui's tray proxy itself broadcasted `TaskbarCreated`,
/// so `shell_bar` does not misinterpret our own probe broadcast as an Explorer crash/restart.
pub fn is_recent_self_taskbar_broadcast() -> bool {
    let last = LAST_SELF_BROADCAST_MS.load(Ordering::Acquire);
    if last == 0 {
        return false;
    }
    let now = unsafe { GetTickCount64() };
    now.saturating_sub(last) < 1_500
}

fn broadcast_self_taskbar_created(msg: u32) {
    if msg == 0 {
        return;
    }
    LAST_SELF_BROADCAST_MS.store(unsafe { GetTickCount64() }, Ordering::Release);
    unsafe {
        let _ = SendNotifyMessageW(HWND_BROADCAST, msg, WPARAM(0), LPARAM(0));
    }
}

/// Starts the background `Shell_TrayWnd` single-host proxy thread once.
pub fn spawn_tray_host_once() {
    if std::env::var_os("SHAN_GUI_NO_SHELL_TAKEOVER").is_some() {
        return;
    }
    if HOST_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    HOST_STOPPED.store(false, Ordering::Release);
    let _ = std::thread::Builder::new()
        .name("tray-proxy-host".into())
        .spawn(run_proxy_thread);
}

/// Destroys the proxy `Shell_TrayWnd` and broadcasts `TaskbarCreated` so running apps
/// reconnect directly to Explorer's native taskbar.
pub fn shutdown_tray_host() {
    HOST_STOPPED.store(true, Ordering::Release);
    let raw = PROXY_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        let hwnd = HWND(raw as *mut _);
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Lock-free generation counter for promoted or overflow tray icon changes.
pub fn tray_host_generation() -> u64 {
    TRAY_GEN.load(Ordering::Acquire)
}

/// Clones the currently visible promoted tray icons (shown to the right of `^`).
pub fn promoted_tray_icons() -> (u64, Vec<TrayIconEntry>) {
    let guard = published_snapshot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    (guard.generation, guard.promoted.clone())
}

/// Clones the currently visible overflow tray icons (shown inside ShanGui's `^` glass popup).
pub fn overflow_tray_icons() -> (u64, Vec<TrayIconEntry>) {
    let guard = published_snapshot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    (guard.generation, guard.overflow.clone())
}

/// Publishes the exact physical screen rect of ShanGui's `^` chevron button (used as the
/// `Shell_NotifyIconGetRect` anchor for hidden/overflow icons when the popup is closed).
pub fn set_chevron_rect(rect: PhysRect) {
    if let Ok(mut reg) = rect_registry().lock() {
        if reg.chevron_rect == Some(rect) {
            return;
        }
        reg.chevron_rect = Some(rect);
    }
    align_proxy_geometry(rect);
}

/// Publishes the exact physical screen rects of promoted tray icons currently on the bar.
pub fn set_bar_icon_rects(rects: Vec<(TrayIconKey, PhysRect)>) {
    if let Ok(mut reg) = rect_registry().lock() {
        reg.bar_icon_rects = rects;
    }
}

/// Publishes the exact physical screen rects of overflow tray icons and popup bounds
/// while the `^` popup is open.
pub fn set_overflow_icon_rects(popup_rect: PhysRect, rects: Vec<(TrayIconKey, PhysRect)>) {
    if let Ok(mut reg) = rect_registry().lock() {
        reg.overflow_popup_rect = Some(popup_rect);
        reg.overflow_icon_rects = rects;
    }
}

pub fn clear_overflow_icon_rects() {
    if let Ok(mut reg) = rect_registry().lock() {
        reg.overflow_popup_rect = None;
        reg.overflow_icon_rects.clear();
    }
}

/// Returns a snapshot of the live physical rects used for cross-window tray drag hit testing.
pub fn tray_rect_snapshot() -> TrayRectSnapshot {
    rect_registry()
        .lock()
        .map(|reg| TrayRectSnapshot {
            chevron_rect: reg.chevron_rect,
            bar_icon_rects: reg.bar_icon_rects.clone(),
            overflow_popup_rect: reg.overflow_popup_rect,
        })
        .unwrap_or_default()
}

/// Persists a tray promote or bar-reorder mutation into `config.toml` and immediately
/// updates `tray_host` + marks `BarConfigWatcher` dirty so all views stay in sync.
pub fn commit_promote_or_reorder(entry: &TrayIconEntry, insert_before_visible_idx: usize) -> bool {
    if entry.is_self {
        return false;
    }
    let (_, promoted_now) = promoted_tray_icons();
    let visible_cands: Vec<TrayMatchCandidate> = promoted_now
        .iter()
        .map(|e| TrayMatchCandidate::new(e.key.guid, e.exe_path.as_deref(), e.key.uid))
        .collect();
    let entry_cand = TrayMatchCandidate::new(entry.key.guid, entry.exe_path.as_deref(), entry.key.uid);
    let entry_cfg = entry.to_pinned_config();

    let path = crate::paths::config_file_path();
    let mut cfg = crate::config::BarConfig::load_or_default(&path);
    cfg.pinned_tray_icons_initialized = true;
    let changed = promoted::promote_or_reorder_tray_icon(
        &mut cfg.pinned_tray_icons,
        &entry_cand,
        entry_cfg,
        &visible_cands,
        insert_before_visible_idx,
    );
    log::info!(
        "[tray-host] promote/reorder exe={:?} guid={:?} uid={} insert_idx={} changed={changed}",
        entry.exe_path,
        entry.key.guid.map(WireGuid::to_braced_upper),
        entry.key.uid,
        insert_before_visible_idx
    );
    if !changed {
        return false;
    }
    if let Err(err) = cfg.save(&path) {
        log::warn!("[tray-host] failed to save reordered tray pins to {:?}: {err}", path);
        return false;
    }
    apply_pinned_tray_icons(cfg.pinned_tray_icons, true);
    crate::taskbar::menu::mark_bar_config_dirty();
    true
}

/// Persists a tray demote (hide into `^` overflow) mutation into `config.toml` and immediately
/// updates `tray_host` + marks `BarConfigWatcher` dirty.
pub fn commit_demote_tray_icon(entry: &TrayIconEntry) -> bool {
    if entry.is_self {
        return false;
    }
    let (_, promoted_now) = promoted_tray_icons();
    let (_, overflow_now) = overflow_tray_icons();
    let mut all_cands: Vec<TrayMatchCandidate> = Vec::with_capacity(promoted_now.len() + overflow_now.len());
    for e in promoted_now.iter().chain(overflow_now.iter()) {
        if !e.is_self {
            all_cands.push(TrayMatchCandidate::new(
                e.key.guid,
                e.exe_path.as_deref(),
                e.key.uid,
            ));
        }
    }
    let entry_cand = TrayMatchCandidate::new(entry.key.guid, entry.exe_path.as_deref(), entry.key.uid);

    let path = crate::paths::config_file_path();
    let mut cfg = crate::config::BarConfig::load_or_default(&path);
    cfg.pinned_tray_icons_initialized = true;
    if !promoted::demote_tray_icon(&mut cfg.pinned_tray_icons, &entry_cand, &all_cands) {
        return false;
    }
    if let Err(err) = cfg.save(&path) {
        log::warn!("[tray-host] failed to save demoted tray pins to {:?}: {err}", path);
        return false;
    }
    apply_pinned_tray_icons(cfg.pinned_tray_icons, true);
    crate::taskbar::menu::mark_bar_config_dirty();
    true
}

fn align_proxy_geometry(rect: PhysRect) {
    let w = rect.width().max(1);
    let h = rect.height().max(1);
    let proxy_raw = PROXY_HWND.load(Ordering::Acquire);
    if proxy_raw != 0 {
        unsafe {
            let _ = SetWindowPos(
                HWND(proxy_raw as *mut _),
                None,
                rect.left,
                rect.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }
    let notify_raw = NOTIFY_HWND.load(Ordering::Acquire);
    if notify_raw != 0 {
        unsafe {
            let _ = SetWindowPos(
                HWND(notify_raw as *mut _),
                None,
                0,
                0,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }
}

/// Dispatches a left / double-left / right / middle click to a captured tray icon's owner window,
/// routing elevated targets through the high-integrity broker pipe because `SendNotifyMessageW`
/// silently drops UIPI-blocked messages while still returning `TRUE`.
pub fn dispatch_tray_click(entry: &TrayIconEntry, click: TrayClickKind, cursor_x: i32, cursor_y: i32) {
    if entry.callback_message == 0 {
        return;
    }
    let needs_broker = crate::taskbar::tasks::window_needs_broker(entry.key.hwnd_raw);
    log::debug!(
        "[tray-host] click tip={:?} hwnd={:#x} uid={} cb={:#x} ver={} kind={:?} needs_broker={needs_broker}",
        entry.tooltip,
        entry.key.hwnd_raw,
        entry.key.uid,
        entry.callback_message,
        entry.version,
        click,
    );

    if needs_broker {
        if crate::broker::is_available() {
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
            let req = crate::broker::TrayClickRequest {
                hwnd_raw: entry.key.hwnd_raw,
                uid: entry.key.uid,
                callback_message: entry.callback_message,
                version: entry.version,
                click,
                cursor_x,
                cursor_y,
            };
            let _ = std::thread::Builder::new()
                .name("broker-tray-click".into())
                .spawn(move || {
                    if let Err(err) = crate::broker::send_tray_click(req) {
                        log::warn!(
                            "[tray-host] broker tray click failed hwnd={:#x} uid={}: {err}; trying direct fallback",
                            req.hwnd_raw,
                            req.uid
                        );
                        let _ = dispatch_tray_click_raw(
                            req.hwnd_raw,
                            req.uid,
                            req.callback_message,
                            req.version,
                            req.click,
                            req.cursor_x,
                            req.cursor_y,
                        );
                    }
                });
            return;
        }
        log::info!(
            "[tray-host] elevated tray click hwnd={:#x} uid={} needs broker (broker not running)",
            entry.key.hwnd_raw,
            entry.key.uid
        );
    }

    if let Err(code) = dispatch_tray_click_raw(
        entry.key.hwnd_raw,
        entry.key.uid,
        entry.callback_message,
        entry.version,
        click,
        cursor_x,
        cursor_y,
    ) {
        if code == ERROR_ACCESS_DENIED.0 && crate::broker::is_available() {
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
            let req = crate::broker::TrayClickRequest {
                hwnd_raw: entry.key.hwnd_raw,
                uid: entry.key.uid,
                callback_message: entry.callback_message,
                version: entry.version,
                click,
                cursor_x,
                cursor_y,
            };
            let _ = std::thread::Builder::new()
                .name("broker-tray-click".into())
                .spawn(move || {
                    let _ = crate::broker::send_tray_click(req);
                });
        } else {
            log::debug!(
                "[tray-host] tray click delivery failed hwnd={:#x} uid={} win32_err={code}",
                entry.key.hwnd_raw,
                entry.key.uid
            );
        }
    }
}

/// Low-level tray callback click delivery shared by both direct UI dispatch and the elevated
/// broker helper. Returns `Err(win32_error_code)` when `SendNotifyMessageW` fails (e.g.
/// `ERROR_ACCESS_DENIED` on UIPI block against an elevated tray owner).
pub(crate) fn dispatch_tray_click_raw(
    hwnd_raw: isize,
    uid: u32,
    callback_message: u32,
    version: u32,
    click: TrayClickKind,
    cursor_x: i32,
    cursor_y: i32,
) -> Result<(), u32> {
    let hwnd = HWND(hwnd_raw as *mut _);
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(0);
    }
    if callback_message == 0 {
        return Err(0);
    }
    let msgs = build_click_messages(version, uid, click, cursor_x, cursor_y);
    unsafe {
        let mut target_pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        let fg = GetForegroundWindow();
        let mut fg_pid = 0u32;
        if !fg.is_invalid() {
            GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        }

        let asfw_pid_ok = if target_pid != 0 {
            AllowSetForegroundWindow(target_pid).is_ok()
        } else {
            false
        };
        let _ = AllowSetForegroundWindow(ASFW_ANY);

        // When the Dock / glass popup uses `WS_EX_NOACTIVATE`, Windows may reject
        // `AllowSetForegroundWindow` if another process still holds foreground lock.
        // Hand foreground to the target's tray window as a fallback when another app is active.
        if !asfw_pid_ok && target_pid != 0 && fg_pid != target_pid {
            let _ = SetForegroundWindow(hwnd);
        }

        for (wp, lp) in msgs {
            if let Err(err) = SendNotifyMessageW(hwnd, callback_message, wp, lp) {
                let hr = err.code().0 as u32;
                let code = if hr & 0xFFFF_0000 == 0x8007_0000 {
                    hr & 0xFFFF
                } else {
                    hr
                };
                return Err(code);
            }
        }
    }
    Ok(())
}

/// Dispatches pointer hover enter/leave messages (`WM_MOUSEMOVE` + `NIN_POPUPOPEN`/`CLOSE` on v4).
pub fn dispatch_tray_hover(entry: &TrayIconEntry, enter: bool, cursor_x: i32, cursor_y: i32) {
    let hwnd = HWND(entry.key.hwnd_raw as *mut _);
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return;
    }
    if entry.callback_message == 0 {
        return;
    }
    let msgs = build_hover_messages(entry.version, entry.key.uid, enter, cursor_x, cursor_y);
    unsafe {
        for (wp, lp) in msgs {
            let _ = SendNotifyMessageW(hwnd, entry.callback_message, wp, lp);
        }
    }
}

unsafe extern "system" fn notify_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn run_proxy_thread() {
    let _com = crate::win32::com::ComGuard::sta();
    unsafe {
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return;
        };
        let class_name = w!("Shell_TrayWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proxy_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let notify_class = w!("TrayNotifyWnd");
        let wc_notify = WNDCLASSW {
            lpfnWndProc: Some(notify_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: notify_class,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc_notify);

        let Ok(proxy_hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class_name,
            w!(""),
            WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) else {
            log::warn!("[tray-host] failed to create Shell_TrayWnd proxy");
            return;
        };
        if proxy_hwnd.is_invalid() {
            return;
        }

        let notify_hwnd = CreateWindowExW(
            Default::default(),
            notify_class,
            w!(""),
            WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            1,
            1,
            Some(proxy_hwnd),
            None,
            Some(hinstance.into()),
            None,
        )
        .ok();

        ensure_proxy_above_explorer(proxy_hwnd);
        mirror_explorer_shell_props(proxy_hwnd);

        // Allow elevated apps to register tray icons and allow virtual desktop swipe IPC.
        let _ = ChangeWindowMessageFilterEx(proxy_hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);
        let _ = ChangeWindowMessageFilterEx(
            proxy_hwnd,
            WM_VIRTUAL_DESKTOP_SWIPE,
            MSGFLT_ALLOW,
            None,
        );

        let taskbar_created_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED_MSG.store(taskbar_created_msg, Ordering::Release);
        let self_pid = GetCurrentProcessId();
        let pinned_rules = shared_pinned_rules()
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        PROXY_HWND.store(proxy_hwnd.0 as isize, Ordering::Release);
        if let Some(nh) = notify_hwnd {
            NOTIFY_HWND.store(nh.0 as isize, Ordering::Release);
        }
        PROXY_STATE.with(|slot| {
            *slot.borrow_mut() = Some(ProxyState {
                self_pid,
                next_seq: 1,
                icons: Vec::new(),
                pinned_rules,
                last_promoted_sig: Vec::new(),
                last_overflow_sig: Vec::new(),
            });
        });

        let _ = SetTimer(
            Some(proxy_hwnd),
            TIMER_MAINTENANCE_ID,
            TIMER_MAINTENANCE_MS,
            None,
        );

        if taskbar_created_msg != 0 && !HOST_STOPPED.load(Ordering::Acquire) {
            broadcast_self_taskbar_created(taskbar_created_msg);
            log::info!(
                "[tray-host] single-host Shell_TrayWnd active (hwnd={:#x}); broadcasted TaskbarCreated",
                proxy_hwnd.0 as isize
            );
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        PROXY_HWND.store(0, Ordering::Release);
        NOTIFY_HWND.store(0, Ordering::Release);
        PROXY_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
        HOST_STARTED.store(false, Ordering::Release);

        // Return tray icon ownership back to Explorer on clean exit.
        broadcast_self_taskbar_created(taskbar_created_msg);
    }
}

unsafe extern "system" fn proxy_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COPYDATA => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            match cds.dwData {
                COPYDATA_TRAY_NOTIFY => {
                    // Single-host exclusive ownership: never forward `dwData == 1` to Explorer.
                    return if handle_tray_notify(cds) {
                        LRESULT(1)
                    } else {
                        LRESULT(0)
                    };
                }
                COPYDATA_GET_ICON_RECT => {
                    return handle_get_icon_rect(cds);
                }
                COPYDATA_APPBAR | COPYDATA_SERVICE_OBJECT => {
                    return forward_to_explorer(msg, wparam, lparam);
                }
                _ => {
                    return forward_to_explorer(msg, wparam, lparam);
                }
            }
        }
        WM_WINDOWPOSCHANGED => {
            if lparam.0 != 0 {
                let wp = unsafe { &*(lparam.0 as *const WINDOWPOS) };
                if (wp.flags.0 & SWP_SHOWWINDOW.0) != 0 {
                    unsafe {
                        let style = GetWindowLongW(hwnd, GWL_STYLE);
                        SetWindowLongW(hwnd, GWL_STYLE, style & !(WS_VISIBLE.0 as i32));
                    }
                }
            }
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        WM_APP_RELOAD_RULES => {
            let latest_rules = shared_pinned_rules()
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            PROXY_STATE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    st.pinned_rules = latest_rules;
                    publish_if_changed(st);
                }
            });
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == TIMER_MAINTENANCE_ID => {
            run_maintenance_tick(hwnd);
            return LRESULT(0);
        }
        WM_CLOSE => {
            clear_mirrored_shell_props(hwnd);
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_MAINTENANCE_ID);
                let notify = NOTIFY_HWND.swap(0, Ordering::AcqRel);
                if notify != 0 {
                    let _ = DestroyWindow(HWND(notify as *mut _));
                }
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }

    // Re-assert Z-order and re-mirror shell properties (e.g. new `TaskbandHWND`) if Explorer
    // restarts and broadcasts `TaskbarCreated`.
    let tc_msg = TASKBAR_CREATED_MSG.load(Ordering::Acquire);
    if tc_msg != 0 && msg == tc_msg {
        if !is_recent_self_taskbar_broadcast() {
            ensure_proxy_above_explorer(hwnd);
            mirror_explorer_shell_props(hwnd);
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    if msg == WM_ACTIVATEAPP || msg == WM_COMMAND || msg >= WM_USER {
        return forward_to_explorer(msg, wparam, lparam);
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn mirror_explorer_shell_props(proxy_hwnd: HWND) {
    let Some(explorer_hwnd) = find_native_shell_tray_hwnd() else {
        return;
    };
    unsafe {
        for &prop in MIRRORED_SHELL_PROPS {
            let val = GetPropW(explorer_hwnd, prop);
            if !val.is_invalid() {
                let prev = GetPropW(proxy_hwnd, prop);
                if prev != val {
                    let _ = SetPropW(proxy_hwnd, prop, Some(val));
                }
            }
        }
    }
}

fn clear_mirrored_shell_props(proxy_hwnd: HWND) {
    unsafe {
        for &prop in MIRRORED_SHELL_PROPS {
            let _ = RemovePropW(proxy_hwnd, prop);
        }
    }
}

fn forward_to_explorer(msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(explorer_hwnd) = find_native_shell_tray_hwnd() else {
        return LRESULT(0);
    };
    if msg == WM_SHELL_POST_FORWARD {
        unsafe {
            let _ = PostMessageW(Some(explorer_hwnd), msg, wparam, lparam);
        }
        return LRESULT(0);
    }
    let mut res: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            explorer_hwnd,
            msg,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG,
            500,
            Some(&mut res),
        )
    };
    if ok.0 != 0 {
        LRESULT(res as isize)
    } else {
        LRESULT(0)
    }
}

enum IconUpdate {
    Keep,
    Clear,
    Pixels {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
        hash: u64,
    },
}

fn handle_tray_notify(cds: &COPYDATASTRUCT) -> bool {
    if cds.lpData.is_null() || cds.cbData == 0 {
        return false;
    }
    let slice = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
    let Some(pkt) = parse_shell_tray_data(slice) else {
        return false;
    };

    // Extract raw HICON pixels synchronously before `WM_COPYDATA` returns because callers may
    // destroy the HICON immediately after `Shell_NotifyIconW` returns.
    let icon_update = if (pkt.flags & NIF_ICON) != 0 {
        if pkt.hicon_raw == 0 {
            IconUpdate::Clear
        } else if let Some((width, height, bgra)) = hicon_to_bgra(HICON(pkt.hicon_raw as *mut _)) {
            let hash = hash_bgra_pixels(width, height, &bgra);
            IconUpdate::Pixels {
                width,
                height,
                bgra,
                hash,
            }
        } else {
            IconUpdate::Keep
        }
    } else {
        IconUpdate::Keep
    };

    PROXY_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(st) = guard.as_mut() else {
            return;
        };
        apply_tray_packet(st, &pkt, icon_update);
        publish_if_changed(st);
    });
    true
}

fn handle_get_icon_rect(cds: &COPYDATASTRUCT) -> LRESULT {
    if cds.lpData.is_null() || cds.cbData == 0 {
        return LRESULT(0);
    }
    let slice = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
    let Some(req) = parse_icon_rect_request(slice) else {
        return LRESULT(0);
    };

    // Check that we actually know about this icon before answering with a rect.
    let known_icon = PROXY_STATE.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|st| st.icons.iter().any(|i| i.matches_rect_req(&req)))
    });
    if !known_icon {
        return LRESULT(0);
    }

    let rect = lookup_icon_rect(&req).unwrap_or_else(fallback_screen_rect);
    // Verified Win11 `shell32!Shell_NotifyIconGetRect` wire convention:
    //   dwMessage == 1 -> MAKELONG(left, top)
    //   dwMessage == 2 -> MAKELONG(width, height)
    match req.dw_message {
        1 => pack_xy_lresult(rect.left, rect.top),
        2 => pack_xy_lresult(rect.width().max(1), rect.height().max(1)),
        _ => LRESULT(0),
    }
}

fn lookup_icon_rect(req: &ParsedIconRectRequest) -> Option<PhysRect> {
    let reg = rect_registry().lock().ok()?;
    if let Some((_, rect)) = reg
        .bar_icon_rects
        .iter()
        .find(|(k, _)| k.matches_rect_req(req))
    {
        return Some(*rect);
    }
    if let Some((_, rect)) = reg
        .overflow_icon_rects
        .iter()
        .find(|(k, _)| k.matches_rect_req(req))
    {
        return Some(*rect);
    }
    reg.chevron_rect
}

fn fallback_screen_rect() -> PhysRect {
    let sx = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let sy = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    PhysRect {
        left: sx - 120,
        top: sy - 48,
        right: sx - 88,
        bottom: sy - 16,
    }
}

fn apply_tray_packet(st: &mut ProxyState, pkt: &ParsedTrayPacket, icon_update: IconUpdate) {
    if pkt.dw_message == NIM_DELETE {
        st.icons.retain(|icon| !icon.matches_packet(pkt));
        return;
    }

    if pkt.dw_message == NIM_SETFOCUS {
        return;
    }

    let existing_idx = st.icons.iter().position(|icon| icon.matches_packet(pkt));

    if pkt.dw_message == NIM_SETVERSION {
        if let (Some(idx), Some(ver)) = (existing_idx, pkt.explicit_version()) {
            st.icons[idx].version = ver;
        }
        return;
    }

    if pkt.dw_message != NIM_ADD && pkt.dw_message != NIM_MODIFY {
        return;
    }

    if let Some(idx) = existing_idx {
        let entry = &mut st.icons[idx];
        // Update live HWND/PID/UID if an app recreated its tray window under the same `NIF_GUID`.
        if pkt.hwnd_raw != 0 && pkt.hwnd_raw != entry.hwnd_raw {
            let new_hwnd = HWND(pkt.hwnd_raw as *mut _);
            if unsafe { IsWindow(Some(new_hwnd)) }.as_bool() {
                let mut new_pid = 0u32;
                unsafe {
                    GetWindowThreadProcessId(new_hwnd, Some(&mut new_pid));
                }
                if new_pid != 0 {
                    entry.hwnd_raw = pkt.hwnd_raw;
                    entry.pid = new_pid;
                    entry.uid = pkt.uid;
                    if let Some(path) = query_exe_path(new_pid) {
                        entry.exe_path = Some(path);
                    }
                    entry.hidden = false;
                }
            }
        }
        if (pkt.flags & NIF_MESSAGE) != 0 {
            entry.callback_message = pkt.callback_message;
        }
        if (pkt.flags & NIF_GUID) != 0 && pkt.guid.is_some() {
            entry.guid = pkt.guid;
        }
        if entry.version == 0 {
            let inferred = pkt.inferred_version();
            if inferred != 0 {
                entry.version = inferred;
            }
        }
        if (pkt.flags & NIF_TIP) != 0 {
            if let Some(ref tip) = pkt.tip {
                entry.tooltip = tip.clone();
            }
        }
        if let Some((state, mask)) = pkt.state {
            if (mask & NIS_HIDDEN) != 0 {
                entry.hidden = (state & NIS_HIDDEN) != 0;
            }
        }
        match icon_update {
            IconUpdate::Keep => {}
            IconUpdate::Clear => {
                // Explicit `NIF_ICON` + `hIcon == 0` (WeChat blink empty frame): clear rendered
                // bitmap while keeping `has_ever_had_icon` so the bar slot does not collapse.
                entry.icon = None;
                entry.icon_bitmap = None;
                entry.icon_hash = 0;
            }
            IconUpdate::Pixels {
                width,
                height,
                bgra,
                hash,
            } => {
                if hash != entry.icon_hash || entry.icon.is_none() {
                    let (image, bitmap) = build_icon_assets(width, height, bgra);
                    entry.icon = image;
                    entry.icon_bitmap = bitmap;
                    entry.icon_hash = hash;
                    entry.has_ever_had_icon = true;
                }
            }
        }
        return;
    }

    // New icon registration
    let hwnd = HWND(pkt.hwnd_raw as *mut _);
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return;
    }
    let exe_path = query_exe_path(pid);
    let hidden = pkt
        .state
        .is_some_and(|(state, mask)| (mask & NIS_HIDDEN) != 0 && (state & NIS_HIDDEN) != 0);

    let (icon, icon_bitmap, icon_hash, has_ever_had_icon) = match icon_update {
        IconUpdate::Pixels {
            width,
            height,
            bgra,
            hash,
        } => {
            let (img, bmp) = build_icon_assets(width, height, bgra);
            let ok = img.is_some();
            (img, bmp, hash, ok)
        }
        IconUpdate::Clear | IconUpdate::Keep => {
            let allow_exe_fallback = (pkt.flags & NIF_ICON) != 0
                && pkt.hicon_raw != 0
                && exe_path
                    .as_deref()
                    .is_some_and(|p| !p.to_ascii_lowercase().contains(r"\windowsapps\"));
            if allow_exe_fallback {
                if let Some(img) = exe_path.as_deref().and_then(extract_file_icon) {
                    let bmp = crate::taskbar::popup::icon_from_render_image(&img);
                    (Some(img), bmp, 1, true)
                } else {
                    (None, None, 0, false)
                }
            } else {
                (None, None, 0, false)
            }
        }
    };

    let version = pkt.inferred_version();
    let seq = st.next_seq;
    st.next_seq = st.next_seq.saturating_add(1);
    log::info!(
        "[tray-host] captured icon hwnd={:#x} uid={} ver={version} guid={:?} exe={:?} tip={:?}",
        pkt.hwnd_raw,
        pkt.uid,
        pkt.guid.map(WireGuid::to_braced_upper),
        exe_path,
        pkt.tip
    );

    st.icons.push(CapturedTrayIcon {
        first_seen_seq: seq,
        hwnd_raw: pkt.hwnd_raw,
        pid,
        uid: pkt.uid,
        guid: pkt.guid,
        callback_message: if (pkt.flags & NIF_MESSAGE) != 0 {
            pkt.callback_message
        } else {
            0
        },
        version,
        tooltip: pkt.tip.clone().unwrap_or_default(),
        exe_path,
        hidden,
        has_ever_had_icon,
        icon_hash,
        icon,
        icon_bitmap,
    });
}

fn run_maintenance_tick(proxy_hwnd: HWND) {
    // Re-assert Z-order and keep mirrored shell properties fresh *before* borrowing `PROXY_STATE`
    // because `SetWindowPos` synchronously re-enters `proxy_wnd_proc`.
    ensure_proxy_above_explorer(proxy_hwnd);
    mirror_explorer_shell_props(proxy_hwnd);

    PROXY_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(st) = guard.as_mut() else {
            return;
        };

        st.icons.retain(|icon| {
            let hwnd = HWND(icon.hwnd_raw as *mut _);
            !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)) }.as_bool()
        });

        publish_if_changed(st);
    });
}

fn ensure_proxy_above_explorer(proxy_hwnd: HWND) {
    unsafe {
        let top = FindWindowW(w!("Shell_TrayWnd"), None).ok();
        if top != Some(proxy_hwnd) {
            let _ = SetWindowPos(
                proxy_hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

fn publish_if_changed(st: &mut ProxyState) {
    let mut visible_indices = Vec::new();
    let mut candidates = Vec::new();

    for (idx, icon) in st.icons.iter().enumerate() {
        if icon.hidden || icon.is_suppressed_system_icon() {
            continue;
        }
        if icon.icon.is_none() && !icon.has_ever_had_icon {
            continue;
        }
        visible_indices.push(idx);
        // ShanGui's own tray icon always stays in overflow (never claims a promoted slot).
        if icon.pid == st.self_pid {
            candidates.push(TrayMatchCandidate {
                guid_upper: None,
                exe_norm: None,
                uid: 0,
            });
        } else {
            candidates.push(TrayMatchCandidate::new(
                icon.guid,
                icon.exe_path.as_deref(),
                icon.uid,
            ));
        }
    }

    let matched_rules = match_promoted_indices(&candidates, &st.pinned_rules);

    let mut promoted_items: Vec<(usize, u64, TrayIconEntry, (isize, u32, String, u64))> =
        Vec::new();
    let mut overflow_items: Vec<(bool, String, u32, u64, TrayIconEntry, (isize, u32, String, u64))> =
        Vec::new();

    for (pos, &icon_idx) in visible_indices.iter().enumerate() {
        let icon = &st.icons[icon_idx];
        let is_self = icon.pid == st.self_pid;
        let exe_name = icon.exe_name();
        let entry = TrayIconEntry {
            key: icon.key(),
            tooltip: icon.tooltip.clone(),
            exe_name: exe_name.clone(),
            exe_path: icon.exe_path.clone(),
            icon: icon.icon.clone(),
            icon_bitmap: icon.icon_bitmap.clone(),
            callback_message: icon.callback_message,
            version: icon.version,
            is_self,
        };
        let sig_row = (icon.hwnd_raw, icon.uid, icon.tooltip.clone(), icon.icon_hash);

        if let Some(rule_idx) = matched_rules[pos] {
            promoted_items.push((rule_idx, icon.first_seen_seq, entry, sig_row));
        } else {
            overflow_items.push((
                is_self,
                exe_name.to_ascii_lowercase(),
                icon.uid,
                icon.first_seen_seq,
                entry,
                sig_row,
            ));
        }
    }

    // Promoted icons strictly follow `config.toml`'s `pinned_tray_icons` array order.
    promoted_items.sort_by_key(|(rule_idx, seq, _, _)| (*rule_idx, *seq));
    // Overflow icons stay in deterministic order (third-party sorted by exe/uid, ShanGui last).
    overflow_items.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });

    let mut promoted = Vec::with_capacity(promoted_items.len());
    let mut promoted_sig = Vec::with_capacity(promoted_items.len());
    for (_, _, entry, sig_row) in promoted_items {
        promoted.push(entry);
        promoted_sig.push(sig_row);
    }

    let mut overflow = Vec::with_capacity(overflow_items.len());
    let mut overflow_sig = Vec::with_capacity(overflow_items.len());
    for (_, _, _, _, entry, sig_row) in overflow_items {
        overflow.push(entry);
        overflow_sig.push(sig_row);
    }

    if promoted_sig == st.last_promoted_sig && overflow_sig == st.last_overflow_sig {
        return;
    }
    st.last_promoted_sig = promoted_sig;
    st.last_overflow_sig = overflow_sig;

    let next_gen = {
        let mut guard = published_snapshot()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.generation = guard.generation.wrapping_add(1).max(1);
        guard.promoted = promoted;
        guard.overflow = overflow;
        guard.generation
    };
    TRAY_GEN.store(next_gen, Ordering::Release);
}

fn build_icon_assets(
    width: u32,
    height: u32,
    bgra: Vec<u8>,
) -> (Option<Arc<RenderImage>>, Option<IconBitmap>) {
    let bitmap = IconBitmap {
        width,
        height,
        bgra: Arc::new(bgra.clone()),
    };
    let image = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width, height, bgra)
        .map(|buf| Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(buf), 1))));
    (image, Some(bitmap))
}

fn hash_bgra_pixels(width: u32, height: u32, bgra: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in width.to_le_bytes().into_iter().chain(height.to_le_bytes()) {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    for &b in bgra {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h.max(1)
}

fn query_exe_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut buf = vec![0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(handle);
            if ok && len > 0 {
                return Some(String::from_utf16_lossy(&buf[..len as usize]));
            }
        }
    }
    // Elevated / protected processes (such as Taskmgr.exe) deny `OpenProcess` from medium
    // integrity; Toolhelp snapshot always resolves their executable filename cleanly.
    query_exe_name_via_toolhelp(pid)
}

fn query_exe_name_via_toolhelp(pid: u32) -> Option<String> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = None;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                if entry.th32ProcessID == pid {
                    let end = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                    if !name.is_empty() {
                        found = Some(name);
                    }
                    break;
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        found
    }
}
