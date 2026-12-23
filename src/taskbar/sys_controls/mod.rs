//! Right-side system controls (CoreAudio volume, battery, IME中/英, Win+N / Win+A flyouts).

mod audio;
mod ime;
mod network;

use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, AtomicIsize, Ordering},
};
use std::time::Duration;

use windows::Win32::{
    System::{
        Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
        SystemInformation::GetLocalTime,
    },
    UI::Input::KeyboardAndMouse::{VIRTUAL_KEY, VK_A, VK_LWIN, VK_N},
};

pub use audio::{adjust_volume_steps, toggle_mute};
pub use network::{ConnectedNetwork, NetworkState};

use crate::taskbar::{
    pinned::send_key_chord,
    shell::{
        flyout::{self, FLYOUT_NONE, current_foreground_flyout, take_flyout_at_press},
        shell_bar::{is_takeover_active, target_workarea_bottom},
    },
};

// Share flyout category with win32 for click-to-toggle light-dismiss detection.
pub const FLYOUT_SHELL_PANEL: u8 = crate::taskbar::shell::flyout::FLYOUT_SHELL_PANEL;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemStatus {
    pub time_text: String,
    pub date_text: String,
    pub volume_pct: u8,
    pub muted: bool,
    pub audio_device_name: Option<String>,
    pub network: NetworkState,
    pub connected_networks: Vec<ConnectedNetwork>,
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
            audio_device_name: None,
            network: NetworkState::Ethernet,
            connected_networks: Vec::new(),
            battery_pct: None,
            charging: false,
            ime_label: "英",
            takeover_active: is_takeover_active(),
        }
    }
}

static SAMPLER_STARTED: AtomicBool = AtomicBool::new(false);
static OWN_UI_HWND: AtomicIsize = AtomicIsize::new(0);

fn shared_status() -> &'static Mutex<SystemStatus> {
    static STATUS: OnceLock<Mutex<SystemStatus>> = OnceLock::new();
    STATUS.get_or_init(|| Mutex::new(SystemStatus::default()))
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
            let _com = crate::win32::com::ComGuard::mta();
            let mut audio_poller = audio::AudioPoller::default();
            let mut ticks: u32 = 0;
            let mut seen_seq: u64 = 0;
            let mut cached_net = NetworkState::Ethernet;
            let mut cached_networks: Vec<ConnectedNetwork> = Vec::new();
            let mut cached_audio_name: Option<String> = None;
            loop {
                audio_poller.apply_pending_audio_actions();
                if crate::glass::control::is_desktop_paused()
                    || crate::taskbar::fullscreen::is_fullscreen_hidden()
                {
                    audio::wait_for_tick_or_action(&mut seen_seq, Duration::from_millis(500));
                    continue;
                }

                if ticks % 4 == 0 {
                    audio_poller.refresh_default_endpoint();
                    cached_audio_name = audio_poller.cached_device_name();
                    let (net_state, nets) = network::read_network_snapshot();
                    cached_net = net_state;
                    cached_networks = nets;
                }

                let (vol_pct, muted) = audio_poller
                    .read_audio_status()
                    .unwrap_or_else(audio::cached_audio_status);
                audio::store_audio_status(vol_pct, muted);

                let (battery_pct, charging) = read_battery_status();
                let ime_label = ime::read_ime_label(ui_hwnd_raw);
                let (time_text, date_text) = current_local_clock_and_date();
                let takeover_active = is_takeover_active();

                if let Ok(mut guard) = shared_status().lock() {
                    guard.time_text = time_text;
                    guard.date_text = date_text;
                    guard.volume_pct = vol_pct;
                    guard.muted = muted;
                    guard.audio_device_name = cached_audio_name.clone();
                    guard.network = cached_net;
                    guard.connected_networks = cached_networks.clone();
                    guard.battery_pct = battery_pct;
                    guard.charging = charging;
                    guard.ime_label = ime_label;
                    guard.takeover_active = takeover_active;
                }

                ticks = ticks.wrapping_add(1);
                audio::wait_for_tick_or_action(&mut seen_seq, Duration::from_millis(250));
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
    let (vol_pct, muted) = audio::cached_audio_status();
    snap.volume_pct = vol_pct;
    snap.muted = muted;
    snap.takeover_active = is_takeover_active();
    snap
}

pub fn toggle_quick_settings() {
    toggle_shell_panel("quick-settings", &[VK_LWIN, VK_A]);
}

pub fn toggle_notification_center() {
    toggle_shell_panel("notif-center", &[VK_LWIN, VK_N]);
}

fn toggle_shell_panel(tag: &'static str, chord: &[VIRTUAL_KEY]) {
    let at_press = take_flyout_at_press(600);
    let now = current_foreground_flyout();
    if at_press == FLYOUT_SHELL_PANEL && now != FLYOUT_SHELL_PANEL {
        // Light-dismiss on mouse-down already closed the panel.
        return;
    }
    let _ = now != FLYOUT_NONE;
    crate::taskbar::shell::shell_bar::notify_flyout_activity();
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
    ime::toggle_ime_for_hwnd(OWN_UI_HWND.load(Ordering::Relaxed));
}

pub fn current_local_clock_and_date() -> (String, String) {
    let st = unsafe { GetLocalTime() };
    (
        format!("{:02}:{:02}", st.wHour, st.wMinute),
        format!("{}/{}", st.wMonth, st.wDay),
    )
}

/// Win11-style hover tooltip for the IME indicator button.
pub fn ime_tooltip(status: &SystemStatus) -> String {
    if status.ime_label == "中" {
        "中文(简体)".to_string()
    } else {
        "英语".to_string()
    }
}

/// Win11-style hover tooltip for the speaker icon showing default output device name and volume.
pub fn volume_tooltip(status: &SystemStatus) -> String {
    let device = status.audio_device_name.as_deref().unwrap_or("扬声器");
    if status.muted {
        format!("{device}: 已静音")
    } else {
        format!("{device}: {}%", status.volume_pct)
    }
}

/// Win11-style multiline hover tooltip listing every connected network and its connectivity.
pub fn network_tooltip(status: &SystemStatus) -> String {
    if !status.connected_networks.is_empty() {
        return status
            .connected_networks
            .iter()
            .map(|entry| format!("{}\n{}", entry.name, entry.status.label()))
            .collect::<Vec<_>>()
            .join("\n\n");
    }
    match status.network {
        NetworkState::Ethernet => "以太网\nInternet 访问".to_string(),
        NetworkState::Wifi => "Wi-Fi\nInternet 访问".to_string(),
        NetworkState::Limited => "网络\n无 Internet 访问".to_string(),
        NetworkState::Offline => "未连接\n无可用连接".to_string(),
    }
}

/// Win11-style hover tooltip for the battery icon (laptops only).
pub fn battery_tooltip(status: &SystemStatus) -> String {
    let Some(pct) = status.battery_pct else {
        return String::new();
    };
    if status.charging {
        format!("{pct}% 可用 (已接通电源)")
    } else {
        format!("{pct}% 可用")
    }
}

fn format_clock_tooltip(
    year: u16,
    month: u16,
    day: u16,
    day_of_week: u16,
    hour: u16,
    minute: u16,
) -> String {
    let weekday = match day_of_week {
        0 => "周日",
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        6 => "周六",
        _ => "",
    };
    if weekday.is_empty() {
        format!("{year}年{month}月{day}日\n\n{hour:02}:{minute:02} (本地时间)")
    } else {
        format!("{year}年{month}月{day}日\n\n{weekday} {hour:02}:{minute:02} (本地时间)")
    }
}

/// Win11-style two-section hover tooltip for the taskbar clock.
pub fn clock_tooltip() -> String {
    let st = unsafe { GetLocalTime() };
    format_clock_tooltip(
        st.wYear,
        st.wMonth,
        st.wDay,
        st.wDayOfWeek,
        st.wHour,
        st.wMinute,
    )
}

#[cfg(test)]
mod tests {
    use super::network::NetworkEntryStatus;
    use super::*;

    #[test]
    fn system_control_tooltips_match_native_win11_formats() {
        let mut st = SystemStatus::default();
        st.ime_label = "中";
        assert_eq!(ime_tooltip(&st), "中文(简体)");
        st.ime_label = "英";
        assert_eq!(ime_tooltip(&st), "英语");

        st.audio_device_name = Some("扬声器 (Realtek High Definition Audio)".to_string());
        st.volume_pct = 16;
        st.muted = false;
        assert_eq!(
            volume_tooltip(&st),
            "扬声器 (Realtek High Definition Audio): 16%"
        );
        st.muted = true;
        assert_eq!(
            volume_tooltip(&st),
            "扬声器 (Realtek High Definition Audio): 已静音"
        );

        st.connected_networks = vec![
            ConnectedNetwork {
                name: "Meta".to_string(),
                status: NetworkEntryStatus::Internet,
            },
            ConnectedNetwork {
                name: "网络".to_string(),
                status: NetworkEntryStatus::LocalConnected,
            },
            ConnectedNetwork {
                name: "Tailscale".to_string(),
                status: NetworkEntryStatus::NoInternet,
            },
        ];
        assert_eq!(
            network_tooltip(&st),
            "Meta\nInternet 访问\n\n网络\n已连接\n\nTailscale\n无法访问 Internet"
        );

        st.battery_pct = Some(82);
        st.charging = true;
        assert_eq!(battery_tooltip(&st), "82% 可用 (已接通电源)");

        assert_eq!(
            format_clock_tooltip(2026, 12, 14, 1, 12, 41),
            "2026年12月14日\n\n周一 12:41 (本地时间)"
        );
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
