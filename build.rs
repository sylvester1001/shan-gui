fn main() {
    emit_version();

    #[cfg(target_os = "windows")]
    {
        println!("cargo:rerun-if-changed=assets/shan-gui.rc");
        println!("cargo:rerun-if-changed=assets/shan-gui.ico");
        let _ = embed_resource::compile("assets/shan-gui.rc", embed_resource::NONE);
        win_shaders::precompile_all();
    }
}

fn emit_version() {
    for path in [".git/refs/tags", ".git/packed-refs"] {
        if std::path::Path::new(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let tag = std::process::Command::new("git")
        .args(["describe", "--tags", "--abbrev=0"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let version = match tag {
        Some(t) if t.starts_with('v') => t,
        Some(t) => format!("v{t}"),
        None => format!("v{}", env!("CARGO_PKG_VERSION")),
    };
    println!("cargo:rustc-env=SHANGUI_VERSION={version}");
}

#[cfg(target_os = "windows")]
mod win_shaders {
    use std::ffi::{CString, c_void};
    use std::path::PathBuf;

    const D3DCOMPILE_OPTIMIZATION_LEVEL3: u32 = 1 << 15;

    #[repr(C)]
    struct ID3DBlobVtbl {
        _query_interface: *const c_void,
        _add_ref: *const c_void,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_buffer_pointer: unsafe extern "system" fn(*mut c_void) -> *const c_void,
        get_buffer_size: unsafe extern "system" fn(*mut c_void) -> usize,
    }

    #[repr(C)]
    struct ID3DBlob {
        vtbl: *const ID3DBlobVtbl,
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
        code: *mut *mut ID3DBlob,
        error_msgs: *mut *mut ID3DBlob,
    ) -> i32;

    unsafe extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const i8) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const i8) -> *const c_void;
    }

    unsafe fn blob_to_vec(blob: *mut ID3DBlob) -> Vec<u8> {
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

    pub fn precompile_all() {
        let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR missing"));
        let compile_fn: D3DCompileFn = unsafe {
            let dll = LoadLibraryA(c"d3dcompiler_47.dll".as_ptr());
            assert!(
                !dll.is_null(),
                "Failed to load d3dcompiler_47.dll during build to precompile HLSL shaders"
            );
            let sym = GetProcAddress(dll, c"D3DCompile".as_ptr());
            assert!(
                !sym.is_null(),
                "Failed to resolve D3DCompile from d3dcompiler_47.dll"
            );
            std::mem::transmute(sym)
        };

        let shaders: &[(&str, &str, &str, &str)] = &[
            ("shaders/glass.hlsl", "vs_main", "vs_5_0", "glass_vs.dxbc"),
            ("shaders/glass.hlsl", "ps_main", "ps_5_0", "glass_ps.dxbc"),
            ("shaders/blur.hlsl", "vs_main", "vs_5_0", "blur_vs.dxbc"),
            (
                "shaders/blur.hlsl",
                "ps_gaussian",
                "ps_5_0",
                "blur_ps.dxbc",
            ),
            (
                "shaders/plate_overlay.hlsl",
                "vs_overlay",
                "vs_5_0",
                "plate_overlay_vs.dxbc",
            ),
            (
                "shaders/plate_overlay.hlsl",
                "ps_overlay",
                "ps_5_0",
                "plate_overlay_ps.dxbc",
            ),
            (
                "shaders/fx_glass_wave.hlsl",
                "vs_main",
                "vs_5_0",
                "fx_glass_wave_vs.dxbc",
            ),
            (
                "shaders/fx_glass_wave.hlsl",
                "ps_main",
                "ps_5_0",
                "fx_glass_wave_ps.dxbc",
            ),
            (
                "shaders/fx_flock.hlsl",
                "vs_main",
                "vs_5_0",
                "fx_flock_vs.dxbc",
            ),
            (
                "shaders/fx_flock.hlsl",
                "ps_main",
                "ps_5_0",
                "fx_flock_ps.dxbc",
            ),
            (
                "shaders/glass_controls.hlsl",
                "VSMain",
                "vs_5_0",
                "glass_controls_vs.dxbc",
            ),
            (
                "shaders/glass_controls.hlsl",
                "PSMain",
                "ps_5_0",
                "glass_controls_ps.dxbc",
            ),
            (
                "shaders/glass_controls.hlsl",
                "VSBlit",
                "vs_5_0",
                "ui_blit_vs.dxbc",
            ),
            (
                "shaders/glass_controls.hlsl",
                "PSBlit",
                "ps_5_0",
                "ui_blit_ps.dxbc",
            ),
        ];

        let mut registered = std::collections::HashSet::new();
        for &(src_path, entry, target, out_name) in shaders {
            if registered.insert(src_path) {
                println!("cargo:rerun-if-changed={src_path}");
            }
            let src = std::fs::read(src_path)
                .unwrap_or_else(|e| panic!("Failed to read {src_path}: {e}"));
            let c_name = CString::new(src_path).unwrap();
            let c_entry = CString::new(entry).unwrap();
            let c_target = CString::new(target).unwrap();

            let mut code: *mut ID3DBlob = std::ptr::null_mut();
            let mut errs: *mut ID3DBlob = std::ptr::null_mut();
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
                panic!(
                    "HLSL precompile failed for {src_path} ({entry} / {target}, hr=0x{:08x}): {msg}",
                    hr as u32
                );
            }
            std::fs::write(out_dir.join(out_name), &code_bytes)
                .unwrap_or_else(|e| panic!("Failed to write {out_name}: {e}"));
        }
    }
}
