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
pub use network::NetworkState;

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
            let mut ticks: u32 = 0;
            let mut cached_net = NetworkState::Ethernet;
            loop {
                audio::apply_pending_audio_actions();
                if crate::taskbar::fullscreen::is_fullscreen_hidden() {
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }

                let (vol_pct, muted) =
                    audio::read_audio_status().unwrap_or_else(audio::cached_audio_status);
                audio::store_audio_status(vol_pct, muted);

                if ticks % 4 == 0 {
                    cached_net = network::read_network_state();
                }
                let (battery_pct, charging) = read_battery_status();
                let ime_label = ime::read_ime_label(ui_hwnd_raw);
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
