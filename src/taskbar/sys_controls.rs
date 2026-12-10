//! Right-side system controls (CoreAudio volume, battery, IME中/英, Win+N / Win+A flyouts).

use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering},
};
use std::time::Duration;

use windows::Win32::{
    Foundation::{LPARAM, WPARAM},
    Media::Audio::{
        Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
    },
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
            IP_ADAPTER_ADDRESSES_LH,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::NetworkListManager::{
        INetworkListManager, NLM_CONNECTIVITY_DISCONNECTED, NLM_CONNECTIVITY_IPV4_INTERNET,
        NLM_CONNECTIVITY_IPV6_INTERNET, NetworkListManager,
    },
    System::{
        Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize},
        Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
        SystemInformation::GetLocalTime,
    },
    UI::{
        Input::{
            Ime::ImmGetDefaultIMEWnd,
            KeyboardAndMouse::{
                GetKeyboardLayout, GetKeyboardLayoutList, VK_A, VK_LWIN, VK_N, VK_SHIFT,
                VK_SPACE,
            },
        },
        WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId, PostMessageW, SMTO_ABORTIFHUNG,
            SendMessageTimeoutW,
        },
    },
};

use crate::taskbar::{
    flyout,
    pinned::send_key_chord,
    shell_bar::{is_takeover_active, target_workarea_bottom},
};
use crate::taskbar::flyout::{FLYOUT_NONE, current_foreground_flyout, take_flyout_at_press};

const WM_IME_CONTROL: u32 = 0x0283;
const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_SETCONVERSIONMODE: usize = 0x0002;
const IMC_GETOPENSTATUS: usize = 0x0005;
const IME_CMODE_NATIVE: usize = 0x0001;

// Share flyout category with win32 for click-to-toggle light-dismiss detection.
pub const FLYOUT_SHELL_PANEL: u8 = crate::taskbar::flyout::FLYOUT_SHELL_PANEL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkState {
    Offline,
    Limited,
    Wifi,
    Ethernet,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemStatus {
    pub time_text: String,
    pub date_text: String,
    pub volume_pct: u8,
    pub muted: bool,
    pub network: NetworkState,
    pub battery_pct: Option<u8>,
    pub charging: bool,
    pub ime_label: &'static str,
    pub takeover_active: bool,
}

impl Default for SystemStatus {
    fn default() -> Self {
        let (time_text, date_text) = current_local_clock_and_date();
        Self {
            time_text,
            date_text,
            volume_pct: 50,
            muted: false,
            network: NetworkState::Ethernet,
            battery_pct: None,
            charging: false,
            ime_label: "英",
            takeover_active: is_takeover_active(),
        }
    }
}

static VOL_PCT: AtomicU8 = AtomicU8::new(50);
static VOL_MUTED: AtomicBool = AtomicBool::new(false);
static PENDING_VOL_DELTA: AtomicI32 = AtomicI32::new(0);
static PENDING_MUTE_TOGGLE: AtomicBool = AtomicBool::new(false);
static SAMPLER_STARTED: AtomicBool = AtomicBool::new(false);
static OWN_UI_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn shared_status() -> &'static Mutex<SystemStatus> {
    static STATUS: OnceLock<Mutex<SystemStatus>> = OnceLock::new();
    STATUS.get_or_init(|| Mutex::new(SystemStatus::default()))
}

struct ComScope {
    should_uninit: bool,
}

impl ComScope {
    fn init_mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

pub fn start_status_sampler(ui_hwnd_raw: isize) {
    OWN_UI_HWND.store(ui_hwnd_raw, Ordering::Relaxed);
    if SAMPLER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    std::thread::Builder::new()
        .name("sys-status-sampler".into())
        .spawn(move || {
            let _com = ComScope::init_mta();
            let mut ticks: u32 = 0;
            let mut cached_net = NetworkState::Ethernet;
            loop {
                apply_pending_audio_actions();
                if crate::taskbar::fullscreen::is_fullscreen_hidden() {
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }

                let (vol_pct, muted) = read_audio_status().unwrap_or((
                    VOL_PCT.load(Ordering::Relaxed),
                    VOL_MUTED.load(Ordering::Relaxed),
                ));
                VOL_PCT.store(vol_pct, Ordering::Relaxed);
                VOL_MUTED.store(muted, Ordering::Relaxed);

                if ticks % 4 == 0 {
                    cached_net = read_network_state();
                }
                let (battery_pct, charging) = read_battery_status();
                let ime_label = read_ime_label(ui_hwnd_raw);
                let (time_text, date_text) = current_local_clock_and_date();
                let takeover_active = is_takeover_active();

                if let Ok(mut guard) = shared_status().lock() {
                    guard.time_text = time_text;
                    guard.date_text = date_text;
                    guard.volume_pct = vol_pct;
                    guard.muted = muted;
                    guard.network = cached_net;
                    guard.battery_pct = battery_pct;
                    guard.charging = charging;
                    guard.ime_label = ime_label;
                    guard.takeover_active = takeover_active;
                }

                ticks = ticks.wrapping_add(1);
                std::thread::sleep(Duration::from_millis(250));
            }
        })
        .ok();
}

pub fn current_system_status() -> SystemStatus {
    let mut snap = shared_status()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    // Reflect instant optimistic feedback from scroll-wheel / mute clicks immediately.
    snap.volume_pct = VOL_PCT.load(Ordering::Relaxed);
    snap.muted = VOL_MUTED.load(Ordering::Relaxed);
    snap.takeover_active = is_takeover_active();
    snap
}

pub fn adjust_volume_steps(delta_steps: i32) {
    if delta_steps == 0 {
        return;
    }
    let delta_pct = delta_steps * 2;
    PENDING_VOL_DELTA.fetch_add(delta_pct, Ordering::Relaxed);
    let cur = VOL_PCT.load(Ordering::Relaxed) as i32;
    let next = (cur + delta_pct).clamp(0, 100) as u8;
    VOL_PCT.store(next, Ordering::Relaxed);
    if delta_steps > 0 && next > 0 {
        VOL_MUTED.store(false, Ordering::Relaxed);
    }
}

pub fn toggle_mute() {
    PENDING_MUTE_TOGGLE.store(true, Ordering::Release);
    let prev = VOL_MUTED.load(Ordering::Relaxed);
    VOL_MUTED.store(!prev, Ordering::Relaxed);
}

pub fn toggle_quick_settings() {
    toggle_shell_panel("quick-settings", &[VK_LWIN, VK_A]);
}

pub fn toggle_notification_center() {
    toggle_shell_panel("notif-center", &[VK_LWIN, VK_N]);
}

fn toggle_shell_panel(
    tag: &'static str,
    chord: &[windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY],
) {
    let at_press = take_flyout_at_press(600);
    let now = current_foreground_flyout();
    if at_press == FLYOUT_SHELL_PANEL && now != FLYOUT_SHELL_PANEL {
        // Light-dismiss on mouse-down already closed the panel.
        return;
    }
    let _ = now != FLYOUT_NONE;
    send_key_chord(chord);
    if now != FLYOUT_SHELL_PANEL {
        if let Some(bottom) = target_workarea_bottom() {
            std::thread::Builder::new()
                .name("align-shell-panel".into())
                .spawn(move || {
                    let mut logged = false;
                    // Poll rapidly (10ms) right after Win+A / Win+N so alignment snaps into
                    // place immediately as the flyout becomes visible.
                    for step in 0..32 {
                        std::thread::sleep(Duration::from_millis(10));
                        let found = flyout::align_and_log_active_panel(tag, bottom, !logged);
                        if found {
                            logged = true;
                        }
                        if step == 24 && !logged {
                            flyout::align_and_log_active_panel(tag, bottom, true);
                        }
                    }
                })
                .ok();
        }
    }
}

pub fn toggle_ime() {
    std::thread::Builder::new()
        .name("toggle-ime".into())
        .spawn(|| {
            let own_hwnd = OWN_UI_HWND.load(Ordering::Relaxed);
            let before = read_ime_label(own_hwnd);
            unsafe {
                let fg = GetForegroundWindow();
                let mut primary_lang = 0usize;
                let mut ime_wnd = windows::Win32::Foundation::HWND::default();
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
                                log::debug!("IME toggled via IMC_SETCONVERSIONMODE: {before} -> {after_imc}");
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

pub fn current_local_clock_and_date() -> (String, String) {
    let st = unsafe { GetLocalTime() };
    (
        format!("{:02}:{:02}", st.wHour, st.wMinute),
        format!("{}/{}", st.wMonth, st.wDay),
    )
}

fn endpoint_volume() -> Option<IAudioEndpointVolume> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .ok()?;
        device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()
    }
}

fn read_audio_status() -> Option<(u8, bool)> {
    let ep = endpoint_volume()?;
    unsafe {
        let scalar = ep.GetMasterVolumeLevelScalar().ok()?;
        let muted = ep.GetMute().ok()?.as_bool();
        let pct = (scalar * 100.0).round().clamp(0.0, 100.0) as u8;
        Some((pct, muted))
    }
}

fn apply_pending_audio_actions() {
    let delta = PENDING_VOL_DELTA.swap(0, Ordering::AcqRel);
    let mute_toggle = PENDING_MUTE_TOGGLE.swap(false, Ordering::AcqRel);
    if delta == 0 && !mute_toggle {
        return;
    }
    let Some(ep) = endpoint_volume() else {
        return;
    };
    unsafe {
        if mute_toggle {
            if let Ok(cur_mute) = ep.GetMute() {
                let _ = ep.SetMute(!cur_mute.as_bool(), std::ptr::null());
            }
        }
        if delta != 0 {
            if let Ok(cur) = ep.GetMasterVolumeLevelScalar() {
                let next = (cur + delta as f32 / 100.0).clamp(0.0, 1.0);
                let _ = ep.SetMasterVolumeLevelScalar(next, std::ptr::null());
                if delta > 0 && next > 0.0 {
                    let _ = ep.SetMute(false, std::ptr::null());
                }
            }
        }
    }
}

fn read_battery_status() -> (Option<u8>, bool) {
    let mut sps = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut sps) }.is_err() {
        return (None, false);
    }
    // BatteryFlag bit 128 = no system battery (desktop PC).
    if (sps.BatteryFlag & 128) != 0 || sps.BatteryLifePercent > 100 {
        return (None, false);
    }
    let charging = sps.ACLineStatus == 1 || (sps.BatteryFlag & 8) != 0;
    (Some(sps.BatteryLifePercent), charging)
}

fn read_network_state() -> NetworkState {
    let internet_bits = NLM_CONNECTIVITY_IPV4_INTERNET.0 | NLM_CONNECTIVITY_IPV6_INTERNET.0;
    let conn = unsafe {
        CoCreateInstance::<_, INetworkListManager>(&NetworkListManager, None, CLSCTX_ALL)
            .ok()
            .and_then(|mgr| mgr.GetConnectivity().ok())
    };
    let Some(conn) = conn else {
        return NetworkState::Offline;
    };
    if conn == NLM_CONNECTIVITY_DISCONNECTED {
        return NetworkState::Offline;
    }
    if (conn.0 & internet_bits) == 0 {
        return NetworkState::Limited;
    }

    // Online: check whether an active 802.11 Wi-Fi adapter is up without wired Ethernet.
    let (has_wired, has_wifi) = active_adapter_kinds();
    if has_wifi && !has_wired {
        NetworkState::Wifi
    } else {
        NetworkState::Ethernet
    }
}

fn active_adapter_kinds() -> (bool, bool) {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buf = vec![0u8; size as usize];

    for _ in 0..2 {
        let rc = unsafe {
            GetAdaptersAddresses(
                0,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            )
        };
        if rc == 0 {
            let mut has_wired = false;
            let mut has_wifi = false;
            let mut ptr = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
            while !ptr.is_null() {
                let adapter = unsafe { &*ptr };
                if adapter.OperStatus == IfOperStatusUp {
                    if adapter.IfType == IF_TYPE_ETHERNET_CSMACD {
                        has_wired = true;
                    } else if adapter.IfType == IF_TYPE_IEEE80211 {
                        has_wifi = true;
                    }
                }
                ptr = adapter.Next;
            }
            return (has_wired, has_wifi);
        }
        // ERROR_BUFFER_OVERFLOW = 111
        if rc != 111 || size == 0 {
            break;
        }
        buf.resize(size as usize, 0);
    }
    (false, false)
}

fn read_ime_label(own_ui_hwnd: isize) -> &'static str {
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
