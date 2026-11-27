//! Windows Graphics Capture backend for the glass loop.
//!
//! The pool is `CreateFreeThreaded` so a new frame can signal an event while the
//! render thread is blocked. `Create` (STA) delivers that callback on the render
//! thread itself, which cannot wake its own wait. Double-buffered (`2` buffers):
//! the capture loop holds the newest frame for zero-copy static menu crops while
//! the second buffer stays free for DWM, with `MinUpdateInterval` of 1 ms so DWM
//! never skips a vblank on jitter, dirty region report-only, cursor capture off,
//! border not required. The session excludes every registered bar window.

#![allow(non_snake_case)]

use std::cell::Cell;

use anyhow::{Context, Result, bail};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Graphics::Capture::{
        Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureDirtyRegionMode,
        GraphicsCaptureItem, GraphicsCaptureSession,
    },
    UI::WindowId,
    Win32::{
        Foundation::{CloseHandle, HANDLE, POINT},
        Graphics::{
            Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D},
            Dxgi::IDXGIDevice,
            Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint},
        },
        System::{
            Threading::{CreateEventW, SetEvent},
            WinRT::{
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                Graphics::Capture::IGraphicsCaptureItemInterop,
                RO_INIT_SINGLETHREADED, RoInitialize,
            },
        },
        UI::WindowsAndMessaging::{
            MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, QS_ALLINPUT,
        },
    },
    core::{Interface, factory},
};
use windows_collections::IIterable;

use crate::{layout::PhysRect, win32};

use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
};

/// A drained WGC frame. Dropping it closes the frame so the pool can reuse the buffer.
pub struct LatestFrame {
    texture: ID3D11Texture2D,
    frame: Direct3D11CaptureFrame,
}

impl LatestFrame {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn system_relative_ticks(&self) -> Option<i64> {
        self.frame
            .SystemRelativeTime()
            .ok()
            .map(|stamp| stamp.Duration)
    }

    pub fn desc(&self) -> D3D11_TEXTURE2D_DESC {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { self.texture.GetDesc(&mut desc) };
        desc
    }
}

impl Drop for LatestFrame {
    fn drop(&mut self) {
        let _ = self.frame.Close();
    }
}

pub struct WgcSession {
    pool: Option<Direct3D11CaptureFramePool>,
    session: Option<GraphicsCaptureSession>,
    frame_token: Option<i64>,
    frame_event: Option<isize>,
    /// The OS may retain this iterable for the life of the session.
    _exclusion: Option<IIterable<WindowId>>,
}

impl WgcSession {
    pub fn start(device: &ID3D11Device, mon_rect: PhysRect) -> Result<Self> {
        ensure_sta_dispatcher()?;
        if !GraphicsCaptureSession::IsSupported().context("GraphicsCaptureSession::IsSupported")? {
            bail!("Windows.Graphics.Capture is not supported");
        }

        let monitor = unsafe {
            MonitorFromPoint(
                POINT {
                    x: mon_rect.left.saturating_add(1),
                    y: mon_rect.top.saturating_add(1),
                },
                MONITOR_DEFAULTTONEAREST,
            )
        };
        if monitor.is_invalid() {
            bail!("MonitorFromPoint returned no monitor for the glass output");
        }

        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("GraphicsCaptureItem interop")?;
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForMonitor(monitor) }.context("CreateForMonitor")?;
        let size = item.Size().context("GraphicsCaptureItem::Size")?;
        if size.Width <= 0 || size.Height <= 0 {
            bail!("capture item size {}x{}", size.Width, size.Height);
        }

        let dxgi: IDXGIDevice = device.cast().context("IDXGIDevice")?;
        let winrt_device = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .context("CreateDirect3D11DeviceFromDXGIDevice")?;
        let d3d: IDirect3DDevice = winrt_device.cast().context("IDirect3DDevice")?;

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?;
        // STA `Create` delivers FrameArrived on this thread, which cannot wake a wait on
        // this same thread. The free-threaded pool signals an event from the thread pool.
        let frame_event =
            unsafe { CreateEventW(None, false, false, None) }.context("CreateEventW")?;
        let event_raw = frame_event.0 as isize;
        let frame_token = pool
            .FrameArrived(&TypedEventHandler::new(move |_, _| {
                unsafe {
                    SetEvent(HANDLE(event_raw as *mut core::ffi::c_void))?;
                }
                Ok(())
            }))
            .context("FrameArrived")?;
        let session = pool
            .CreateCaptureSession(&item)
            .context("CreateCaptureSession")?;

        if let Err(err) = session.SetIsBorderRequired(false) {
            log::warn!("WGC IsBorderRequired=false failed: {err:?}");
        }
        if let Err(err) = session.SetIsCursorCaptureEnabled(false) {
            log::warn!("WGC cursor capture off failed: {err:?}");
        }
        if let Err(err) = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 }) {
            log::warn!("WGC MinUpdateInterval 1ms failed: {err:?}");
        }
        if let Err(err) = session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly) {
            log::warn!("WGC DirtyRegionMode report-only failed: {err:?}");
        }

        let display = session
            .cast::<IDisplayGraphicsCaptureSession>()
            .context("IDisplayGraphicsCaptureSession is missing")?;
        let exclusion = exclusion_list()?;
        let window_count = win32::bar_hwnds().len();
        display
            .SetWindowExclusionList(&exclusion)
            .context("SetWindowExclusionList failed")?;

        session.StartCapture().context("StartCapture")?;
        log::info!(
            "WGC session started pool=free-threaded buffers=2 interval=1ms dirty=report-only cursor=off excluded_windows={window_count}"
        );

        Ok(Self {
            pool: Some(pool),
            session: Some(session),
            frame_token: Some(frame_token),
            frame_event: Some(event_raw),
            _exclusion: Some(exclusion),
        })
    }

    pub fn is_running(&self) -> bool {
        self.session.is_some() && self.pool.is_some()
    }

    /// The exclusion list is snapshotted at start. A popup HWND registered
    /// later is invisible to capture only after this runs again.
    pub fn refresh_exclusion(&mut self) -> Result<()> {
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        let display = session
            .cast::<IDisplayGraphicsCaptureSession>()
            .context("IDisplayGraphicsCaptureSession is missing")?;
        let exclusion = exclusion_list()?;
        display
            .SetWindowExclusionList(&exclusion)
            .context("SetWindowExclusionList failed")?;
        self._exclusion = Some(exclusion);
        Ok(())
    }

    pub fn restart(&mut self, device: &ID3D11Device, mon_rect: PhysRect) -> Result<()> {
        if self.is_running() {
            return Ok(());
        }
        let fresh = Self::start(device, mon_rect)?;
        *self = fresh;
        Ok(())
    }

    /// Poll `TryGetNextFrame`, keep the newest frame, and close the ones before it.
    pub fn drain_latest(&mut self) -> Result<Option<LatestFrame>> {
        let Some(pool) = self.pool.clone() else {
            bail!("WGC frame pool is closed");
        };
        let mut newest: Option<Direct3D11CaptureFrame> = None;
        for _ in 0..8 {
            match pool.TryGetNextFrame() {
                Ok(frame) => {
                    if let Some(old) = newest.take() {
                        let _ = old.Close();
                    }
                    newest = Some(frame);
                }
                Err(err) if err.code().0 == 0 => break,
                Err(err) => return Err(err).context("TryGetNextFrame"),
            }
        }
        let Some(frame) = newest else {
            return Ok(None);
        };
        let texture = match frame_texture(&frame) {
            Ok(texture) => texture,
            Err(err) => {
                let _ = frame.Close();
                return Err(err);
            }
        };
        Ok(Some(LatestFrame { texture, frame }))
    }

    pub fn wait_frame(&self, timeout_ms: u32) -> u32 {
        let Some(event) = self.frame_event else {
            return 258;
        };
        let menu = super::bridge::menu_event_raw();
        // Use MsgWaitForMultipleObjectsEx so Win32 messages sent to `glass_hwnd` /
        // `plate_hwnd` and STA DispatcherQueue callbacks wake the loop immediately
        // instead of stalling behind the 200ms idle frame timeout.
        unsafe {
            if menu == 0 {
                let handles = [HANDLE(event as *mut core::ffi::c_void)];
                return MsgWaitForMultipleObjectsEx(
                    Some(&handles),
                    timeout_ms,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
                .0;
            }
            let handles = [
                HANDLE(event as *mut core::ffi::c_void),
                HANDLE(menu as *mut core::ffi::c_void),
            ];
            MsgWaitForMultipleObjectsEx(
                Some(&handles),
                timeout_ms,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
            .0
        }
    }

    pub fn pause(&mut self) {
        if let (Some(pool), Some(token)) = (self.pool.as_ref(), self.frame_token.take()) {
            let _ = pool.RemoveFrameArrived(token);
        }
        if let Some(session) = self.session.take() {
            let _ = session.Close();
        }
        if let Some(pool) = self.pool.take() {
            let _ = pool.Close();
        }
        if let Some(event) = self.frame_event.take() {
            unsafe {
                let _ = CloseHandle(HANDLE(event as *mut core::ffi::c_void));
            }
        }
        self._exclusion = None;
    }
}

impl Drop for WgcSession {
    fn drop(&mut self) {
        self.pause();
    }
}

fn frame_texture(frame: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
    let surface = frame.Surface().context("frame.Surface")?;
    let access: IDirect3DDxgiInterfaceAccess =
        surface.cast().context("IDirect3DDxgiInterfaceAccess")?;
    unsafe { access.GetInterface::<ID3D11Texture2D>() }.context("GetInterface ID3D11Texture2D")
}

fn exclusion_list() -> Result<IIterable<WindowId>> {
    let hwnds = win32::bar_hwnds();
    if hwnds.is_empty() {
        bail!("no bar windows registered for WGC exclusion");
    }
    let ids = hwnds
        .into_iter()
        .map(|hwnd| WindowId {
            Value: hwnd.0 as usize as u64,
        })
        .collect::<Vec<_>>();
    Ok(ids.into())
}

fn ensure_sta_dispatcher() -> Result<()> {
    thread_local! {
        static READY: Cell<bool> = const { Cell::new(false) };
    }
    if READY.get() {
        return Ok(());
    }
    let init = unsafe { RoInitialize(RO_INIT_SINGLETHREADED) };
    if let Err(err) = init {
        // Already initialized as STA is fine. A different apartment cannot host `Create`.
        if err.code().0 != 1 {
            return Err(err).context("RoInitialize STA");
        }
    }
    let options = DispatcherQueueOptions {
        dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
        threadType: DQTYPE_THREAD_CURRENT,
        apartmentType: DQTAT_COM_STA,
    };
    let controller = unsafe { CreateDispatcherQueueController(options) }
        .context("CreateDispatcherQueueController")?;
    // Dropping the controller on this thread can deadlock process exit.
    Box::leak(Box::new(controller));
    READY.set(true);
    Ok(())
}

windows::core::imp::define_interface!(
    IDisplayGraphicsCaptureSession,
    IDisplayGraphicsCaptureSession_Vtbl,
    0xbb91f61b_218a_587d_8580_2701a74c0525
);
windows::core::imp::interface_hierarchy!(
    IDisplayGraphicsCaptureSession,
    windows::core::IUnknown,
    windows::core::IInspectable
);

impl IDisplayGraphicsCaptureSession {
    pub fn SetWindowExclusionList(
        &self,
        excluded: &IIterable<WindowId>,
    ) -> windows::core::Result<u64> {
        let mut iteration = 0u64;
        unsafe {
            (Interface::vtable(self).SetWindowExclusionList)(
                Interface::as_raw(self),
                Interface::as_raw(excluded),
                &mut iteration,
            )
            .ok()?;
        }
        Ok(iteration)
    }
}

#[repr(C)]
pub struct IDisplayGraphicsCaptureSession_Vtbl {
    pub base__: windows::core::IInspectable_Vtbl,
    pub SetWindowExclusionList: unsafe extern "system" fn(
        this: *mut core::ffi::c_void,
        excluded_windows: *mut core::ffi::c_void,
        result: *mut u64,
    ) -> windows::core::HRESULT,
    pub GetWindowExclusionList: unsafe extern "system" fn(
        this: *mut core::ffi::c_void,
        result: *mut *mut core::ffi::c_void,
    ) -> windows::core::HRESULT,
}
