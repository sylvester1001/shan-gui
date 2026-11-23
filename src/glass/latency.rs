//! Env-gated timing for `LIQUID_BAR_LATENCY=<phase>`.
//!
//! Off unless that variable is set. It does not change the render waits. The
//! glass thread records WGC `SystemRelativeTime` through Present, plus the
//! waits in the loop, and logs one summary line about every two seconds.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use windows::{
    Win32::{
        Foundation::{FILETIME, HWND},
        Graphics::{
            Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo},
            Dxgi::{DXGI_FRAME_STATISTICS, IDXGISwapChain1},
        },
        System::{
            Performance::{
                PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
                PdhAddEnglishCounterW, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
                PdhOpenQueryW,
            },
            ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{GetCurrentProcess, GetCurrentProcessId, GetProcessTimes},
        },
    },
    core::{BOOL, PCWSTR, w},
};

struct Probe {
    phase: String,
    freq: i64,
    clock_hundred_ns: Option<bool>,
    started: Instant,
    last_log: Instant,
    cpu_at_log: u64,
    cpu_at_start: u64,
    gpu: Option<Gpu>,
    present_ms: Vec<f64>,
    poll_ms: Vec<f64>,
    wait_ms: Vec<f64>,
    present_call_us: Vec<f64>,
    flush_us: Vec<f64>,
    compose_ms: Vec<f64>,
    sync_ms: Vec<f64>,
    idle_sleep_ms: u64,
    idle_sleep_n: u64,
    idle_waits_ms: Vec<f64>,
    idle_wake_message: u64,
    idle_wake_timeout: u64,
    unavailable_sleep_n: u64,
    wait_timeouts: u64,
    wait_ready: u64,
    hwnd: isize,
    armed_stamp: Option<i64>,
    observed_stamp: Option<i64>,
    observed_qpc: i64,
    aborted: bool,
}

struct Gpu {
    query: isize,
    counter: isize,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static PROBE: Mutex<Option<Probe>> = Mutex::new(None);

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn probe_slot() -> std::sync::MutexGuard<'static, Option<Probe>> {
    PROBE.lock().unwrap_or_else(|err| err.into_inner())
}

pub fn install() {
    let Ok(phase) = std::env::var("LIQUID_BAR_LATENCY") else {
        return;
    };
    if phase.is_empty() {
        return;
    }
    let mut slot = probe_slot();
    if slot.is_some() {
        return;
    }
    let mut freq = 0i64;
    unsafe { QueryPerformanceFrequency(&mut freq) };
    let gpu = open_gpu();
    let now = Instant::now();
    let cpu = process_cpu_100ns();
    log::info!(
        "LATENCY_START phase={phase} qpc_freq={freq} gpu={}",
        if gpu.is_some() { "pdh" } else { "unavailable" }
    );
    ENABLED.store(true, Ordering::Relaxed);
    *slot = Some(Probe {
        phase,
        freq: freq.max(1),
        clock_hundred_ns: None,
        started: now,
        last_log: now,
        cpu_at_log: cpu,
        cpu_at_start: cpu,
        gpu,
        present_ms: Vec::new(),
        poll_ms: Vec::new(),
        wait_ms: Vec::new(),
        present_call_us: Vec::new(),
        flush_us: Vec::new(),
        compose_ms: Vec::new(),
        sync_ms: Vec::new(),
        idle_sleep_ms: 0,
        idle_sleep_n: 0,
        idle_waits_ms: Vec::new(),
        idle_wake_message: 0,
        idle_wake_timeout: 0,
        unavailable_sleep_n: 0,
        wait_timeouts: 0,
        wait_ready: 0,
        hwnd: 0,
        armed_stamp: None,
        observed_stamp: None,
        observed_qpc: 0,
        aborted: false,
    });
}

pub fn set_hwnd(hwnd: HWND) {
    if !enabled() {
        return;
    }
    let mut slot = probe_slot();
    if let Some(probe) = slot.as_mut() {
        probe.hwnd = hwnd.0 as isize;
    }
}

pub fn record_idle_wait(waited: std::time::Duration, wake: u32) {
    if !enabled() {
        return;
    }
    let mut slot = probe_slot();
    if let Some(probe) = slot.as_mut() {
        let ms = waited.as_millis() as u64;
        probe.idle_sleep_ms += ms.max(1);
        probe.idle_sleep_n += 1;
        probe.idle_waits_ms.push(waited.as_secs_f64() * 1000.0);
        if wake == 258 {
            probe.idle_wake_timeout += 1;
        } else {
            probe.idle_wake_message += 1;
        }
    }
}

pub fn record_unavailable_sleep() {
    if !enabled() {
        return;
    }
    let mut slot = probe_slot();
    if let Some(probe) = slot.as_mut() {
        probe.unavailable_sleep_n += 1;
    }
}

/// `SystemRelativeTime` of the WGC frame just copied, against QPC at that moment.
pub fn observe_frame(stamp: i64) {
    if !enabled() {
        return;
    }
    let mut slot = probe_slot();
    let Some(probe) = slot.as_mut() else {
        return;
    };
    if probe.aborted {
        return;
    }
    probe.observed_stamp = Some(stamp);
    probe.observed_qpc = qpc();
    if probe.clock_hundred_ns.is_none() {
        let (hundred, qpc_ms) = latency_pair(probe.freq, stamp, probe.observed_qpc);
        let hundred_ok = (0.0..300.0).contains(&hundred);
        let qpc_ok = (0.0..300.0).contains(&qpc_ms);
        let hundred_ns = hundred_ok || !qpc_ok;
        probe.clock_hundred_ns = Some(hundred_ns);
        log::info!(
            "LATENCY_CLOCK phase={} mode={} qpc_freq={} first_100ns_ms={hundred:.2} first_qpc_ms={qpc_ms:.2}",
            probe.phase,
            if hundred_ns { "100ns" } else { "qpc" },
            probe.freq
        );
    }
    if let Some(ms) = probe.ms_since(stamp, probe.observed_qpc) {
        if (-30.0..200.0).contains(&ms) {
            probe.poll_ms.push(ms);
        }
    }
}

pub fn record_present_wait(waited: std::time::Duration, ready: bool) {
    if !enabled() {
        return;
    }
    let mut slot = probe_slot();
    let Some(probe) = slot.as_mut() else {
        return;
    };
    if ready {
        probe.wait_ready += 1;
        probe.wait_ms.push(waited.as_secs_f64() * 1000.0);
    } else {
        probe.wait_timeouts += 1;
    }
}

pub fn arm_present() {
    if !enabled() {
        return;
    }
    let mut slot = probe_slot();
    if let Some(probe) = slot.as_mut() {
        probe.armed_stamp = probe.observed_stamp;
    }
}

pub fn finish_present(
    swap_chain: &IDXGISwapChain1,
    present_call: std::time::Duration,
    flush: std::time::Duration,
) {
    if !enabled() {
        return;
    }
    let presented_qpc = qpc();
    let mut slot = probe_slot();
    let Some(probe) = slot.as_mut() else {
        return;
    };
    let Some(stamp) = probe.armed_stamp.take() else {
        return;
    };
    if probe.aborted {
        return;
    }
    probe
        .present_call_us
        .push(present_call.as_secs_f64() * 1_000_000.0);
    probe.flush_us.push(flush.as_secs_f64() * 1_000_000.0);
    if let Some(ms) = probe.ms_since(stamp, presented_qpc) {
        if (-30.0..200.0).contains(&ms) {
            probe.present_ms.push(ms);
        }
    }
    if let Some(sync) = frame_sync_qpc(swap_chain) {
        if let Some(ms) = probe.ms_since(stamp, sync) {
            if (0.0..200.0).contains(&ms) {
                probe.sync_ms.push(ms);
            }
        }
    }
    if let Some(compose) = compose_qpc(probe.hwnd) {
        if let Some(ms) = probe.ms_since(stamp, compose) {
            if (0.0..200.0).contains(&ms) {
                probe.compose_ms.push(ms);
            }
        }
    }
    let due = probe.last_log.elapsed() >= std::time::Duration::from_secs(2);
    if due {
        log_summary(probe);
    }
}

pub fn maybe_log() {
    if !enabled() {
        return;
    }
    let mut slot = probe_slot();
    let Some(probe) = slot.as_mut() else {
        return;
    };
    if probe.aborted {
        return;
    }
    if desktop_locked() {
        probe.aborted = true;
        log::error!(
            "LATENCY_ABORT phase={} reason=locked_or_secure_desktop",
            probe.phase
        );
        return;
    }
    if probe.last_log.elapsed() >= std::time::Duration::from_secs(2) {
        log_summary(probe);
    }
}

fn log_summary(probe: &mut Probe) {
    let now_cpu = process_cpu_100ns();
    let wall = probe.last_log.elapsed().as_secs_f64().max(0.001);
    let cpu_one = (now_cpu.saturating_sub(probe.cpu_at_log) as f64) / (wall * 10_000_000.0) * 100.0;
    let total_wall = probe.started.elapsed().as_secs_f64().max(0.001);
    let cpu_total =
        (now_cpu.saturating_sub(probe.cpu_at_start) as f64) / (total_wall * 10_000_000.0) * 100.0;
    probe.cpu_at_log = now_cpu;
    probe.last_log = Instant::now();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
        .max(1.0);
    let gpu = probe
        .gpu
        .as_ref()
        .and_then(|gpu| read_gpu(gpu, unsafe { GetCurrentProcessId() }).ok());
    let mem_mb = working_set_mb();
    log::info!(
        "LATENCY phase={} n={} present_p50_ms={} present_p95_ms={} poll_p50_ms={} poll_p95_ms={} wait_p50_ms={} wait_p95_ms={} wait_ready={} wait_timeouts={} present_call_p50_us={} flush_p50_us={} compose_p50_ms={} compose_n={} sync_p50_ms={} sync_n={} idle_wait_n={} idle_wait_p50_ms={} idle_wait_p95_ms={} idle_msg={} idle_timeout={} unavailable_sleep_n={} cpu_one_core={cpu_one:.1}% cpu_machine={:.1}% cpu_total_one={cpu_total:.1}% gpu_3d={} mem_mb={mem_mb:.1}",
        probe.phase,
        probe.present_ms.len(),
        pct(&probe.present_ms, 0.50),
        pct(&probe.present_ms, 0.95),
        pct(&probe.poll_ms, 0.50),
        pct(&probe.poll_ms, 0.95),
        pct(&probe.wait_ms, 0.50),
        pct(&probe.wait_ms, 0.95),
        probe.wait_ready,
        probe.wait_timeouts,
        pct(&probe.present_call_us, 0.50),
        pct(&probe.flush_us, 0.50),
        pct(&probe.compose_ms, 0.50),
        probe.compose_ms.len(),
        pct(&probe.sync_ms, 0.50),
        probe.sync_ms.len(),
        probe.idle_sleep_n,
        pct(&probe.idle_waits_ms, 0.50),
        pct(&probe.idle_waits_ms, 0.95),
        probe.idle_wake_message,
        probe.idle_wake_timeout,
        probe.unavailable_sleep_n,
        cpu_one / cpus,
        gpu.map(|value| format!("{value:.1}%"))
            .unwrap_or_else(|| "n/a".into()),
    );
}

impl Probe {
    fn ms_since(&self, stamp: i64, now: i64) -> Option<f64> {
        let hundred_ns = self.clock_hundred_ns?;
        let (hundred, qpc_ms) = latency_pair(self.freq, stamp, now);
        Some(if hundred_ns { hundred } else { qpc_ms })
    }
}

fn pct(samples: &[f64], p: f64) -> String {
    if samples.is_empty() {
        return "n/a".into();
    }
    let mut values = samples.to_vec();
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = ((values.len() - 1) as f64 * p).round() as usize;
    format!("{:.2}", values[index])
}

fn latency_pair(freq: i64, stamp: i64, now: i64) -> (f64, f64) {
    let hundred = ((now as i128) * 10_000_000 / freq as i128 - stamp as i128) as f64 / 10_000.0;
    let qpc_ms = (now - stamp) as f64 * 1000.0 / freq as f64;
    (hundred, qpc_ms)
}

fn qpc() -> i64 {
    let mut value = 0i64;
    unsafe { QueryPerformanceCounter(&mut value) };
    value
}

fn frame_sync_qpc(swap_chain: &IDXGISwapChain1) -> Option<i64> {
    let mut stats = DXGI_FRAME_STATISTICS::default();
    unsafe { swap_chain.GetFrameStatistics(&mut stats) }
        .ok()
        .map(|_| stats.SyncQPCTime)
}

fn compose_qpc(hwnd: isize) -> Option<i64> {
    if hwnd == 0 {
        return None;
    }
    let mut info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND(hwnd as *mut core::ffi::c_void), &mut info) }
        .ok()
        .map(|_| info.qpcCompose as i64)
}

fn process_cpu_100ns() -> u64 {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    }
    .is_err()
    {
        return 0;
    }
    filetime_100ns(kernel) + filetime_100ns(user)
}

fn filetime_100ns(value: FILETIME) -> u64 {
    ((value.dwHighDateTime as u64) << 32) | value.dwLowDateTime as u64
}

fn working_set_mb() -> f64 {
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    };
    if ok.is_err() {
        return -1.0;
    }
    counters.WorkingSetSize as f64 / (1024.0 * 1024.0)
}

fn open_gpu() -> Option<Gpu> {
    let mut query = PDH_HQUERY::default();
    let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
    if status != 0 {
        log::warn!("LATENCY pdh open 0x{status:08X}");
        return None;
    }
    let mut counter = PDH_HCOUNTER::default();
    let status = unsafe {
        PdhAddEnglishCounterW(
            query,
            w!("\\GPU Engine(*)\\Utilization Percentage"),
            0,
            &mut counter,
        )
    };
    if status != 0 {
        log::warn!("LATENCY pdh counter 0x{status:08X}");
        return None;
    }
    let _ = unsafe { PdhCollectQueryData(query) };
    Some(Gpu {
        query: query.0 as isize,
        counter: counter.0 as isize,
    })
}

fn read_gpu(probe: &Gpu, pid: u32) -> Result<f64, u32> {
    let query = PDH_HQUERY(probe.query as *mut core::ffi::c_void);
    let counter = PDH_HCOUNTER(probe.counter as *mut core::ffi::c_void);
    let status = unsafe { PdhCollectQueryData(query) };
    if status != 0 {
        return Err(status);
    }
    let mut bytes = 0u32;
    let mut count = 0u32;
    let status = unsafe {
        PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, None)
    };
    if status != 0 && status != 0x8000_07D2 {
        return Err(status);
    }
    if bytes == 0 || count == 0 {
        return Ok(0.0);
    }
    let mut buffer = vec![0u8; bytes as usize];
    let status = unsafe {
        PdhGetFormattedCounterArrayW(
            counter,
            PDH_FMT_DOUBLE,
            &mut bytes,
            &mut count,
            Some(buffer.as_mut_ptr().cast()),
        )
    };
    if status != 0 {
        return Err(status);
    }
    let items = unsafe {
        std::slice::from_raw_parts(
            buffer.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W,
            count as usize,
        )
    };
    let needle = format!("pid_{pid}_");
    let mut sum = 0.0f64;
    for item in items {
        if item.FmtValue.CStatus != 0 || item.szName.0.is_null() {
            continue;
        }
        let name = unsafe { item.szName.to_string() }.unwrap_or_default();
        if !name.contains(&needle) || !name.contains("engtype_3D") {
            continue;
        }
        let value = unsafe { item.FmtValue.Anonymous.doubleValue };
        if value.is_finite() && value >= 0.0 {
            sum += value;
        }
    }
    Ok(sum)
}

fn desktop_locked() -> bool {
    unsafe {
        let desktop = OpenInputDesktop(0, BOOL(0), 0x0001);
        if desktop.0.is_null() {
            return true;
        }
        let mut name = [0u16; 128];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            desktop,
            2,
            name.as_mut_ptr().cast(),
            (name.len() * 2) as u32,
            &mut needed,
        );
        let _ = CloseDesktop(desktop);
        if !ok.as_bool() {
            return true;
        }
        let len = name
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(name.len());
        let desktop_name = String::from_utf16_lossy(&name[..len]);
        !desktop_name.eq_ignore_ascii_case("Default")
    }
}

unsafe extern "system" {
    fn QueryPerformanceCounter(lpPerformanceCount: *mut i64) -> i32;
    fn QueryPerformanceFrequency(lpFrequency: *mut i64) -> i32;
    fn OpenInputDesktop(flags: u32, inherit: BOOL, desired: u32) -> HWND;
    fn CloseDesktop(desktop: HWND) -> BOOL;
    fn GetUserObjectInformationW(
        object: HWND,
        index: i32,
        info: *mut core::ffi::c_void,
        length: u32,
        needed: *mut u32,
    ) -> BOOL;
}
