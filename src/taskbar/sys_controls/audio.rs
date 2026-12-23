//! CoreAudio default render endpoint volume/mute polling and optimistic UI controls.

use std::sync::{
    Condvar, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering},
};
use std::time::Duration;

use windows::{
    Win32::{
        Foundation::PROPERTYKEY,
        Media::Audio::{
            Endpoints::IAudioEndpointVolume, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
            eConsole, eRender,
        },
        System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ},
    },
    core::GUID,
};

/// `PKEY_Device_FriendlyName` = `{A45C254E-DF1C-4EFD-8020-67D146A850E0}, 14`
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xA45C254E_DF1C_4EFD_8020_67D146A850E0),
    pid: 14,
};

static VOL_PCT: AtomicU8 = AtomicU8::new(50);
static VOL_MUTED: AtomicBool = AtomicBool::new(false);
static PENDING_VOL_DELTA: AtomicI32 = AtomicI32::new(0);
static PENDING_MUTE_TOGGLE: AtomicBool = AtomicBool::new(false);

pub(super) fn cached_audio_status() -> (u8, bool) {
    (
        VOL_PCT.load(Ordering::Relaxed),
        VOL_MUTED.load(Ordering::Relaxed),
    )
}

pub(super) fn store_audio_status(vol_pct: u8, muted: bool) {
    VOL_PCT.store(vol_pct, Ordering::Relaxed);
    VOL_MUTED.store(muted, Ordering::Relaxed);
}

fn audio_wake_signal() -> &'static (Mutex<u64>, Condvar) {
    static WAKE: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();
    WAKE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

fn wake_audio_sampler() {
    let (lock, cv) = audio_wake_signal();
    let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    cv.notify_one();
}

pub(super) fn wait_for_tick_or_action(seen_seq: &mut u64, timeout: Duration) {
    let (lock, cv) = audio_wake_signal();
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard == *seen_seq {
        let (after, _) = cv
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        *seen_seq = *after;
    } else {
        *seen_seq = *guard;
    }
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
    wake_audio_sampler();
}

pub fn toggle_mute() {
    PENDING_MUTE_TOGGLE.store(true, Ordering::Release);
    let prev = VOL_MUTED.load(Ordering::Relaxed);
    VOL_MUTED.store(!prev, Ordering::Relaxed);
    wake_audio_sampler();
}

/// Reuses a single `IMMDeviceEnumerator` and activated `IAudioEndpointVolume` on the
/// `sys-status-sampler` MTA thread instead of running `CoCreateInstance` + `Activate`
/// COM RPC activation 4 times per second.
#[derive(Default)]
pub(super) struct AudioPoller {
    enumerator: Option<IMMDeviceEnumerator>,
    device_id: Option<String>,
    endpoint: Option<IAudioEndpointVolume>,
    friendly_name: Option<String>,
}

fn read_device_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let pwstr = device.GetId().ok()?;
        let id = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const _));
        id
    }
}

fn read_friendly_name(device: &IMMDevice) -> Option<String> {
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        crate::win32::com::read_prop_string(&store, &PKEY_DEVICE_FRIENDLY_NAME)
    }
}

impl AudioPoller {
    fn ensure_enumerator(&mut self) -> Option<&IMMDeviceEnumerator> {
        if self.enumerator.is_none() {
            self.enumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok() };
        }
        self.enumerator.as_ref()
    }

    /// Re-queries the default audio render endpoint and only re-activates `IAudioEndpointVolume`
    /// and reads `PKEY_Device_FriendlyName` when the default device ID actually changes.
    pub(super) fn refresh_default_endpoint(&mut self) {
        let Some(enumerator) = self.ensure_enumerator() else {
            self.clear_endpoint();
            return;
        };
        let Ok(device) = (unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }) else {
            self.clear_endpoint();
            return;
        };
        let next_id = read_device_id(&device);
        if self.endpoint.is_some() && next_id.is_some() && next_id == self.device_id {
            return;
        }
        self.device_id = next_id;
        self.friendly_name = read_friendly_name(&device);
        self.endpoint = unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok() };
    }

    fn clear_endpoint(&mut self) {
        self.device_id = None;
        self.endpoint = None;
        self.friendly_name = None;
    }

    pub(super) fn cached_device_name(&self) -> Option<String> {
        self.friendly_name.clone()
    }

    pub(super) fn read_audio_status(&mut self) -> Option<(u8, bool)> {
        if self.endpoint.is_none() {
            self.refresh_default_endpoint();
        }
        if let Some(res) = self.try_read_from_cached() {
            return Some(res);
        }
        // Endpoint may have been invalidated by device unplug/switch; refresh once and retry.
        self.clear_endpoint();
        self.refresh_default_endpoint();
        self.try_read_from_cached()
    }

    fn try_read_from_cached(&self) -> Option<(u8, bool)> {
        let ep = self.endpoint.as_ref()?;
        unsafe {
            let scalar = ep.GetMasterVolumeLevelScalar().ok()?;
            let muted = ep.GetMute().ok()?.as_bool();
            let pct = (scalar * 100.0).round().clamp(0.0, 100.0) as u8;
            Some((pct, muted))
        }
    }

    pub(super) fn apply_pending_audio_actions(&mut self) {
        let delta = PENDING_VOL_DELTA.swap(0, Ordering::AcqRel);
        let mute_toggle = PENDING_MUTE_TOGGLE.swap(false, Ordering::AcqRel);
        if delta == 0 && !mute_toggle {
            return;
        }
        self.refresh_default_endpoint();
        let Some(ep) = self.endpoint.as_ref() else {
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
}
