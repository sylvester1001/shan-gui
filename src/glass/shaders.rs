//! Precompiled DXBC shader bytecode and on-demand dynamic `D3DCompile` fallback.
//!
//! All built-in HLSL shaders are compiled to `-O3` DXBC at build time by `build.rs`
//! and embedded via `include_bytes!`. In normal execution `d3dcompiler_47.dll` is
//! never loaded and zero FXC compiler heap is allocated at startup.
//!
//! When a developer edits a `shaders/*.hlsl` file on disk (at startup or via live
//! hot-reload), `compile_hlsl_dynamic` lazily loads `d3dcompiler_47.dll` on demand.

use std::ffi::{CString, c_void};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11PixelShader, ID3D11VertexShader,
};

pub const GLASS_VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/glass_vs.dxbc"));
pub const GLASS_PS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/glass_ps.dxbc"));
pub const BLUR_VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/blur_vs.dxbc"));
pub const BLUR_PS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/blur_ps.dxbc"));
pub const PLATE_OVERLAY_VS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/plate_overlay_vs.dxbc"));
pub const PLATE_OVERLAY_PS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/plate_overlay_ps.dxbc"));
pub const FX_GLASS_WAVE_VS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/fx_glass_wave_vs.dxbc"));
pub const FX_GLASS_WAVE_PS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/fx_glass_wave_ps.dxbc"));
pub const FX_FLOCK_VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fx_flock_vs.dxbc"));
pub const FX_FLOCK_PS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fx_flock_ps.dxbc"));
pub const GLASS_CONTROLS_VS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/glass_controls_vs.dxbc"));
pub const GLASS_CONTROLS_PS_DXBC: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/glass_controls_ps.dxbc"));
pub const UI_BLIT_VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ui_blit_vs.dxbc"));
pub const UI_BLIT_PS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ui_blit_ps.dxbc"));

const D3DCOMPILE_OPTIMIZATION_LEVEL3: u32 = 1 << 15;

#[repr(C)]
struct RawD3DBlobVtbl {
    _query_interface: *const c_void,
    _add_ref: *const c_void,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_buffer_pointer: unsafe extern "system" fn(*mut c_void) -> *const c_void,
    get_buffer_size: unsafe extern "system" fn(*mut c_void) -> usize,
}

#[repr(C)]
struct RawD3DBlob {
    vtbl: *const RawD3DBlobVtbl,
}

type D3DCompileFn = unsafe extern "system" fn(
    src_data: *const c_void,
    src_data_size: usize,
    source_name: *const i8,
    defines: *const c_void,
    include: *const c_void,
    entrypoint: *const i8,
    target: *const i8,
    flags1: u32,
    flags2: u32,
    code: *mut *mut RawD3DBlob,
    error_msgs: *mut *mut RawD3DBlob,
) -> i32;

unsafe extern "system" {
    fn LoadLibraryA(lp_lib_file_name: *const i8) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const i8) -> *const c_void;
}

unsafe fn blob_to_vec(blob: *mut RawD3DBlob) -> Vec<u8> {
    if blob.is_null() {
        return Vec::new();
    }
    unsafe {
        let vtbl = &*(*blob).vtbl;
        let ptr = (vtbl.get_buffer_pointer)(blob as *mut c_void) as *const u8;
        let len = (vtbl.get_buffer_size)(blob as *mut c_void);
        let out = if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr, len).to_vec()
        };
        (vtbl.release)(blob as *mut c_void);
        out
    }
}

fn load_d3d_compile() -> Result<D3DCompileFn> {
    static FN: OnceLock<Option<D3DCompileFn>> = OnceLock::new();
    let func = *FN.get_or_init(|| unsafe {
        let dll = LoadLibraryA(c"d3dcompiler_47.dll".as_ptr());
        if dll.is_null() {
            return None;
        }
        let sym = GetProcAddress(dll, c"D3DCompile".as_ptr());
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*const c_void, D3DCompileFn>(sym))
    });
    func.ok_or_else(|| anyhow!("failed to load D3DCompile from d3dcompiler_47.dll"))
}

/// Compiles HLSL source dynamically via lazily loaded `d3dcompiler_47.dll`.
/// Used only when a local `shaders/*.hlsl` override differs from the embedded source
/// (or during live hot-reload).
pub fn compile_hlsl_dynamic(
    source_name: &str,
    src: &str,
    entry: &str,
    target: &str,
) -> Result<Vec<u8>> {
    let compile_fn = load_d3d_compile()?;
    let c_name = CString::new(source_name).context("invalid shader source name")?;
    let c_entry = CString::new(entry).context("invalid shader entry point")?;
    let c_target = CString::new(target).context("invalid shader target")?;

    let mut code: *mut RawD3DBlob = std::ptr::null_mut();
    let mut errs: *mut RawD3DBlob = std::ptr::null_mut();
    let hr = unsafe {
        compile_fn(
            src.as_ptr() as *const c_void,
            src.len(),
            c_name.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            c_entry.as_ptr(),
            c_target.as_ptr(),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            &mut errs,
        )
    };
    let err_bytes = unsafe { blob_to_vec(errs) };
    let code_bytes = unsafe { blob_to_vec(code) };
    if hr < 0 || code_bytes.is_empty() {
        let msg = String::from_utf8_lossy(&err_bytes);
        return Err(anyhow!(
            "HLSL compile error ({source_name}:{entry}, hr=0x{:08x}): {msg}",
            hr as u32
        ));
    }
    Ok(code_bytes)
}

pub fn create_vs_ps_from_dxbc(
    device: &ID3D11Device,
    vs_bytes: &[u8],
    ps_bytes: &[u8],
    label: &str,
) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
    unsafe {
        let mut vs = None;
        device
            .CreateVertexShader(vs_bytes, None, Some(&mut vs))
            .with_context(|| format!("CreateVertexShader {label}"))?;
        let mut ps = None;
        device
            .CreatePixelShader(ps_bytes, None, Some(&mut ps))
            .with_context(|| format!("CreatePixelShader {label}"))?;
        Ok((
            vs.with_context(|| format!("{label} VS is null"))?,
            ps.with_context(|| format!("{label} PS is null"))?,
        ))
    }
}

/// Compiles a `(VS, PS)` pair from HLSL source dynamically (for hot-reload / disk overrides).
pub fn compile_vs_ps_dynamic(
    device: &ID3D11Device,
    source_name: &str,
    src: &str,
    vs_entry: &str,
    ps_entry: &str,
    label: &str,
) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
    let vs_bytes = compile_hlsl_dynamic(source_name, src, vs_entry, "vs_5_0")?;
    let ps_bytes = compile_hlsl_dynamic(source_name, src, ps_entry, "ps_5_0")?;
    create_vs_ps_from_dxbc(device, &vs_bytes, &ps_bytes, label)
}

/// Loads precompiled DXBC when no modified disk override exists; falls back to dynamic
/// `D3DCompile` only if `disk_path` exists on disk with contents differing from `bundled_hlsl`.
#[allow(clippy::too_many_arguments)]
pub fn load_or_compile_vs_ps(
    device: &ID3D11Device,
    disk_path: &str,
    bundled_hlsl: &str,
    precompiled_vs: &[u8],
    precompiled_ps: &[u8],
    vs_entry: &str,
    ps_entry: &str,
    label: &str,
) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
    if let Ok(disk_src) = std::fs::read_to_string(disk_path) {
        if disk_src != bundled_hlsl {
            return compile_vs_ps_dynamic(device, disk_path, &disk_src, vs_entry, ps_entry, label);
        }
    }
    create_vs_ps_from_dxbc(device, precompiled_vs, precompiled_ps, label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_precompiled_dxbc_blobs_have_valid_dxbc_magic() {
        let blobs: &[(&str, &[u8])] = &[
            ("glass_vs", GLASS_VS_DXBC),
            ("glass_ps", GLASS_PS_DXBC),
            ("blur_vs", BLUR_VS_DXBC),
            ("blur_ps", BLUR_PS_DXBC),
            ("plate_overlay_vs", PLATE_OVERLAY_VS_DXBC),
            ("plate_overlay_ps", PLATE_OVERLAY_PS_DXBC),
            ("fx_glass_wave_vs", FX_GLASS_WAVE_VS_DXBC),
            ("fx_glass_wave_ps", FX_GLASS_WAVE_PS_DXBC),
            ("fx_flock_vs", FX_FLOCK_VS_DXBC),
            ("fx_flock_ps", FX_FLOCK_PS_DXBC),
            ("glass_controls_vs", GLASS_CONTROLS_VS_DXBC),
            ("glass_controls_ps", GLASS_CONTROLS_PS_DXBC),
            ("ui_blit_vs", UI_BLIT_VS_DXBC),
            ("ui_blit_ps", UI_BLIT_PS_DXBC),
        ];
        for &(name, bytes) in blobs {
            assert!(
                bytes.len() >= 32 && &bytes[..4] == b"DXBC",
                "precompiled shader {name} missing DXBC header (len={})",
                bytes.len()
            );
        }
    }
}
