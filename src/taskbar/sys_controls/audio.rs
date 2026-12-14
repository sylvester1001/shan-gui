//! CoreAudio default render endpoint volume/mute polling and optimistic UI controls.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};

use windows::{
    Win32::{
        Foundation::PROPERTYKEY,
        Media::Audio::{
            Endpoints::IAudioEndpointVolume, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
            eConsole, eRender,
        },
        System::Com::{CLSCTX_ALL, CoCreateInstance, STGM_READ},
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

fn default_render_device() -> Option<IMMDevice> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()
    }
}

fn endpoint_volume() -> Option<IAudioEndpointVolume> {
    let device = default_render_device()?;
    unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok() }
}

pub(super) fn read_audio_status() -> Option<(u8, bool)> {
    let ep = endpoint_volume()?;
    unsafe {
        let scalar = ep.GetMasterVolumeLevelScalar().ok()?;
        let muted = ep.GetMute().ok()?.as_bool();
        let pct = (scalar * 100.0).round().clamp(0.0, 100.0) as u8;
        Some((pct, muted))
    }
}

pub(super) fn read_default_device_name() -> Option<String> {
    let device = default_render_device()?;
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        crate::win32::com::read_prop_string(&store, &PKEY_DEVICE_FRIENDLY_NAME)
    }
}

pub(super) fn apply_pending_audio_actions() {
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
