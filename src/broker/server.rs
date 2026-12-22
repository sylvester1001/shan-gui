//! Named-pipe server for the elevated helper.
//!
//! One connection, one request, one response. The read is synchronous and has no
//! timeout: a same-user client can occupy a worker until it disconnects. The
//! accept loop caps that at 16 workers. The pipe ACL already limits clients to
//! the current user, so this is an accepted limitation.
//!
//! `SetForegroundWindow` from this process still loses to the foreground lock.
//! The UI must call `AllowSetForegroundWindow(ASFW_ANY)` before sending a request.
//! This process also cannot drive SYSTEM windows such as `consent.exe`; the UI
//! keeps the existing UIA path for UAC and must not send those here.

use std::io::{self, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_PIPE_CONNECTED, ERROR_PRIVILEGE_NOT_HELD,
            GetLastError, HANDLE, HWND,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, PIPE_ACCESS_DUPLEX, WriteFile,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeClientProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
            Threading::GetCurrentProcessId,
        },
        UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow, WM_USER},
    },
    core::HSTRING,
};

use super::identity::is_trusted_peer;
use super::pipe_security::PipeSecurity;
use super::protocol::{self, ErrCode, ReadLineError, Request, TrayClickRequest};
use crate::taskbar::tasks::{
    DirectController, WindowAction, WindowController, is_valid_task_window,
};

const MAX_INFLIGHT: usize = 16;

pub trait BrokerBackend: Send + Sync {
    fn is_valid_target(&self, hwnd_raw: isize) -> bool;
    fn perform(&self, hwnd_raw: isize, action: WindowAction) -> bool;
    fn is_valid_tray_target(&self, hwnd_raw: isize) -> bool;
    fn perform_tray_click(&self, req: TrayClickRequest) -> bool;
}

struct Win32Backend;

impl BrokerBackend for Win32Backend {
    fn is_valid_target(&self, hwnd_raw: isize) -> bool {
        if hwnd_raw == 0 {
            return false;
        }
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return false;
            }
            is_valid_task_window(hwnd, GetCurrentProcessId())
        }
    }

    fn perform(&self, hwnd_raw: isize, action: WindowAction) -> bool {
        DirectController.perform(hwnd_raw, action)
    }

    fn is_valid_tray_target(&self, hwnd_raw: isize) -> bool {
        if hwnd_raw == 0 {
            return false;
        }
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return false;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            pid != 0 && pid != GetCurrentProcessId()
        }
    }

    fn perform_tray_click(&self, req: TrayClickRequest) -> bool {
        if !(WM_USER..=0xFFFF).contains(&req.callback_message) {
            return false;
        }
        crate::taskbar::shell::tray_host::dispatch_tray_click_raw(
            req.hwnd_raw,
            req.uid,
            req.callback_message,
            req.version,
            req.click,
            req.cursor_x,
            req.cursor_y,
        )
        .is_ok()
    }
}

pub fn run_broker_process() -> io::Result<()> {
    let name = super::identity::pipe_name()?;
    log::info!("[broker] listening on {name}");
    let stop = Arc::new(AtomicBool::new(false));
    serve(&name, Arc::new(Win32Backend), is_trusted_peer, stop)
}

/// Blocks until `stop` is set. After setting the flag, open `pipe_name` once so
/// `ConnectNamedPipe` unblocks. The first instance uses `FILE_FLAG_FIRST_PIPE_INSTANCE`;
/// if that create fails, another helper already owns the pipe and this process exits.
pub fn serve(
    pipe_name: &str,
    backend: Arc<dyn BrokerBackend>,
    peer_ok: fn(u32) -> bool,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    let security = PipeSecurity::for_current_user()?;
    let mut security = Some(security);
    let inflight = Arc::new(AtomicUsize::new(0));
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    let mut first = true;

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        workers.retain(|worker| !worker.is_finished());

        let Some(current) = security.as_ref() else {
            return Err(io::Error::other("missing pipe security"));
        };
        let created = create_pipe(pipe_name, current, first);
        let handle = match created {
            Ok(handle) => handle,
            Err(err) if first && is_privilege_error(&err) => {
                log::warn!(
                    "[broker] labeled pipe was rejected ({err}); retrying with a DACL-only descriptor"
                );
                let sid = super::identity::current_user_sid_string()?;
                let fallback = PipeSecurity::from_sddl(&format!("D:P(A;;GRGW;;;{sid})"))?;
                let handle = create_pipe(pipe_name, &fallback, true)?;
                security = Some(fallback);
                handle
            }
            Err(err) if first => {
                log::error!(
                    "[broker] pipe create failed ({err}); another helper may already be running"
                );
                return Err(err);
            }
            Err(err) => {
                log::warn!("[broker] pipe instance create failed: {err}");
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
        };
        first = false;

        if let Err(err) = connect_pipe(handle) {
            log::warn!("[broker] connect failed: {err}");
            unsafe {
                let _ = CloseHandle(handle);
            }
            if stop.load(Ordering::SeqCst) {
                break;
            }
            continue;
        }

        if stop.load(Ordering::SeqCst) {
            let _ = unsafe { DisconnectNamedPipe(handle) };
            unsafe {
                let _ = CloseHandle(handle);
            }
            break;
        }

        let slot = inflight.fetch_add(1, Ordering::SeqCst);
        if slot >= MAX_INFLIGHT {
            inflight.fetch_sub(1, Ordering::SeqCst);
            log::warn!("[broker] busy");
            reject(handle, &protocol::encode_response(&Err(ErrCode::Busy)));
            continue;
        }

        let backend = Arc::clone(&backend);
        let worker_inflight = Arc::clone(&inflight);
        // HANDLE is not Send. Own it as a File before moving onto the worker.
        let file = unsafe { std::fs::File::from_raw_handle(handle.0 as *mut _) };
        match std::thread::Builder::new()
            .name("broker-conn".into())
            .spawn(move || {
                let _guard = InflightGuard(worker_inflight);
                handle_connection(file, backend, peer_ok);
            }) {
            Ok(worker) => workers.push(worker),
            Err(err) => {
                inflight.fetch_sub(1, Ordering::SeqCst);
                log::error!("[broker] failed to spawn worker: {err}");
            }
        }
    }

    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

struct InflightGuard(Arc<AtomicUsize>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn create_pipe(pipe_name: &str, security: &PipeSecurity, first: bool) -> io::Result<HANDLE> {
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let name = HSTRING::from(pipe_name);
    let sa = security.as_security_attributes();
    let handle = unsafe {
        CreateNamedPipeW(
            &name,
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            512,
            512,
            0,
            Some(&sa),
        )
    };
    if handle.is_invalid() {
        let err = unsafe { GetLastError() };
        return Err(io::Error::from_raw_os_error(err.0 as i32));
    }
    Ok(handle)
}

fn connect_pipe(handle: HANDLE) -> io::Result<()> {
    match unsafe { ConnectNamedPipe(handle, None) } {
        Ok(()) => Ok(()),
        Err(err) if win32_code(&err) == ERROR_PIPE_CONNECTED.0 => Ok(()),
        Err(err) => Err(io::Error::other(err.to_string())),
    }
}

fn is_privilege_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(code)
            if code == ERROR_ACCESS_DENIED.0 as i32 || code == ERROR_PRIVILEGE_NOT_HELD.0 as i32
    )
}

fn win32_code(err: &windows::core::Error) -> u32 {
    let hr = err.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        hr & 0xFFFF
    } else {
        hr
    }
}

fn reject(handle: HANDLE, response: &str) {
    unsafe {
        let mut written = 0u32;
        let _ = WriteFile(handle, Some(response.as_bytes()), Some(&mut written), None);
        let _ = FlushFileBuffers(handle);
        let _ = DisconnectNamedPipe(handle);
        let _ = CloseHandle(handle);
    }
}

fn handle_connection(
    mut file: std::fs::File,
    backend: Arc<dyn BrokerBackend>,
    peer_ok: fn(u32) -> bool,
) {
    let mut pid = 0u32;
    let trusted = unsafe {
        GetNamedPipeClientProcessId(HANDLE(file.as_raw_handle() as *mut _), &mut pid).is_ok()
    } && peer_ok(pid);

    let line = read_line(&mut file);
    if !trusted {
        log::warn!("[broker] forbidden pid={pid}");
        let _ = write_response(
            &mut file,
            &protocol::encode_response(&Err(ErrCode::Forbidden)),
        );
        disconnect(&file);
        return;
    }
    let response = match line {
        Err(code) => Err(code),
        Ok(line) => match protocol::parse_request(&line) {
            Err(code) => Err(code),
            Ok(Request::Window { action, hwnd_raw }) => {
                if !backend.is_valid_target(hwnd_raw) {
                    log::info!(
                        "[broker] invalid target hwnd={hwnd_raw} pid={pid} action={action:?}"
                    );
                    Err(ErrCode::InvalidTarget)
                } else if backend.perform(hwnd_raw, action) {
                    log::info!("[broker] ok {action:?} hwnd={hwnd_raw} pid={pid}");
                    Ok(())
                } else {
                    log::warn!("[broker] failed {action:?} hwnd={hwnd_raw} pid={pid}");
                    Err(ErrCode::Failed)
                }
            }
            Ok(Request::TrayClick(req)) => {
                if !backend.is_valid_tray_target(req.hwnd_raw) {
                    log::info!(
                        "[broker] invalid tray target hwnd={} uid={} pid={pid}",
                        req.hwnd_raw,
                        req.uid
                    );
                    Err(ErrCode::InvalidTarget)
                } else if backend.perform_tray_click(req) {
                    log::info!(
                        "[broker] ok tray-click {:?} hwnd={} uid={} cb={:#x} pid={pid}",
                        req.click,
                        req.hwnd_raw,
                        req.uid,
                        req.callback_message
                    );
                    Ok(())
                } else {
                    log::warn!(
                        "[broker] failed tray-click {:?} hwnd={} uid={} cb={:#x} pid={pid}",
                        req.click,
                        req.hwnd_raw,
                        req.uid,
                        req.callback_message
                    );
                    Err(ErrCode::Failed)
                }
            }
        },
    };
    let _ = write_response(&mut file, &protocol::encode_response(&response));
    disconnect(&file);
}

fn read_line(file: &mut std::fs::File) -> Result<String, ErrCode> {
    protocol::read_line(file, true).map_err(|err| match err {
        ReadLineError::BadRequest | ReadLineError::Io(_) => ErrCode::BadRequest,
    })
}

fn write_response(file: &mut std::fs::File, response: &str) -> io::Result<()> {
    file.write_all(response.as_bytes())?;
    file.flush()
}

fn disconnect(file: &std::fs::File) {
    let handle = HANDLE(file.as_raw_handle() as *mut _);
    unsafe {
        let _ = FlushFileBuffers(handle);
        let _ = DisconnectNamedPipe(handle);
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use windows::{
        Win32::{
            Foundation::{ERROR_SEM_TIMEOUT, GetLastError},
            System::Pipes::WaitNamedPipeW,
        },
        core::HSTRING,
    };

    use super::{BrokerBackend, TrayClickRequest, protocol, serve};
    use crate::taskbar::shell::tray_host::TrayClickKind;
    use crate::taskbar::tasks::WindowAction;

    struct Mock {
        valid: bool,
        perform_ok: bool,
        block: bool,
        calls: Mutex<Vec<(WindowAction, isize)>>,
        tray_calls: Mutex<Vec<TrayClickRequest>>,
        release: Mutex<bool>,
        cv: Condvar,
    }

    impl BrokerBackend for Mock {
        fn is_valid_target(&self, hwnd_raw: isize) -> bool {
            self.valid && hwnd_raw != 0
        }

        fn perform(&self, hwnd_raw: isize, action: WindowAction) -> bool {
            self.calls.lock().unwrap().push((action, hwnd_raw));
            if self.block {
                let mut released = self.release.lock().unwrap();
                while !*released {
                    released = self.cv.wait(released).unwrap();
                }
            }
            self.perform_ok
        }

        fn is_valid_tray_target(&self, hwnd_raw: isize) -> bool {
            self.valid && hwnd_raw != 0
        }

        fn perform_tray_click(&self, req: TrayClickRequest) -> bool {
            self.tray_calls.lock().unwrap().push(req);
            self.perform_ok
        }
    }

    struct Running {
        name: String,
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = OpenOptions::new().read(true).write(true).open(&self.name);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn allow_all(_: u32) -> bool {
        true
    }

    fn deny_all(_: u32) -> bool {
        false
    }

    static NEXT_PIPE: AtomicU32 = AtomicU32::new(0);

    fn start(mock: Arc<Mock>, peer_ok: fn(u32) -> bool) -> Running {
        let name = format!(
            r"\\.\pipe\shan-gui-broker-test-{}-{}",
            std::process::id(),
            NEXT_PIPE.fetch_add(1, Ordering::SeqCst)
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let pipe_name = name.clone();
        let join = std::thread::spawn(move || serve(&pipe_name, mock, peer_ok, stop_thread));
        assert!(
            wait_ready(&name),
            "server did not start listening on {name}"
        );
        Running {
            name,
            stop,
            join: Some(join),
        }
    }

    fn wait_ready(name: &str) -> bool {
        let wide = HSTRING::from(name);
        for _ in 0..50 {
            let ready = unsafe { WaitNamedPipeW(&wide, 100) };
            if ready.as_bool() {
                return true;
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_SEM_TIMEOUT {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn exchange(name: &str, payload: &[u8]) -> String {
        for _ in 0..30 {
            if let Ok(mut file) = OpenOptions::new().read(true).write(true).open(name) {
                file.write_all(payload).expect("write request");
                file.flush().expect("flush request");
                let mut out = Vec::new();
                let mut byte = [0u8; 1];
                loop {
                    let n = file.read(&mut byte).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    out.push(byte[0]);
                    if byte[0] == b'\n' || out.len() > 80 {
                        break;
                    }
                }
                return String::from_utf8_lossy(&out).into_owned();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        String::new()
    }

    fn plain_mock(valid: bool, perform_ok: bool) -> Arc<Mock> {
        Arc::new(Mock {
            valid,
            perform_ok,
            block: false,
            calls: Mutex::new(Vec::new()),
            tray_calls: Mutex::new(Vec::new()),
            release: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    #[test]
    fn accepted_request_is_ok_and_recorded() {
        let mock = plain_mock(true, true);
        let running = start(Arc::clone(&mock), allow_all);
        assert_eq!(exchange(&running.name, b"TBB1 CLOSE 42\n"), "OK\n");
        assert_eq!(
            mock.calls.lock().unwrap().as_slice(),
            &[(WindowAction::Close, 42)]
        );
    }

    #[test]
    fn malformed_and_overlong_lines_are_bad_request() {
        let mock = plain_mock(true, true);
        let running = start(Arc::clone(&mock), allow_all);
        assert_eq!(exchange(&running.name, b"nope\n"), "ERR BAD_REQUEST\n");
        assert_eq!(
            exchange(&running.name, b"TBB1 ACTIVATE\n"),
            "ERR BAD_REQUEST\n"
        );
        assert_eq!(
            exchange(&running.name, &vec![b'A'; protocol::MAX_LINE + 16]),
            "ERR BAD_REQUEST\n"
        );
        assert!(mock.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn tray_click_request_is_validated_and_dispatched() {
        let mock = plain_mock(true, true);
        let running = start(Arc::clone(&mock), allow_all);
        assert_eq!(
            exchange(&running.name, b"TBB1 TRAY_CLICK 4096 2 32769 4 RIGHT -10 1050\n"),
            "OK\n"
        );
        assert_eq!(
            mock.tray_calls.lock().unwrap().as_slice(),
            &[TrayClickRequest {
                hwnd_raw: 4096,
                uid: 2,
                callback_message: 32769,
                version: 4,
                click: TrayClickKind::Right,
                cursor_x: -10,
                cursor_y: 1050,
            }]
        );
        // System message (< WM_USER) must be rejected before reaching backend.
        assert_eq!(
            exchange(&running.name, b"TBB1 TRAY_CLICK 4096 2 16 4 LEFT 0 0\n"),
            "ERR BAD_REQUEST\n"
        );
        assert_eq!(mock.tray_calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn invalid_target_and_failed_perform_are_reported() {
        let invalid = plain_mock(false, true);
        let running = start(Arc::clone(&invalid), allow_all);
        assert_eq!(
            exchange(&running.name, b"TBB1 ACTIVATE 5\n"),
            "ERR INVALID_TARGET\n"
        );
        drop(running);

        let failing = plain_mock(true, false);
        let running = start(Arc::clone(&failing), allow_all);
        assert_eq!(
            exchange(&running.name, b"TBB1 MINIMIZE 7\n"),
            "ERR FAILED\n"
        );
        assert_eq!(failing.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn untrusted_peer_is_forbidden() {
        let mock = plain_mock(true, true);
        let running = start(mock, deny_all);
        assert_eq!(
            exchange(&running.name, b"TBB1 ACTIVATE 9\n"),
            "ERR FORBIDDEN\n"
        );
    }

    #[test]
    fn second_server_refuses_the_same_pipe() {
        let mock = plain_mock(true, true);
        let running = start(Arc::clone(&mock), allow_all);
        let name = running.name.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let stop = Arc::new(AtomicBool::new(false));
            let _ = tx.send(serve(&name, mock, allow_all, stop));
        });
        let err = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("second server did not exit")
            .expect_err("second server should refuse the pipe");
        assert!(err.raw_os_error().is_some(), "{err}");
    }

    #[test]
    fn seventeenth_client_is_busy() {
        let mock = Arc::new(Mock {
            valid: true,
            perform_ok: true,
            block: true,
            calls: Mutex::new(Vec::new()),
            tray_calls: Mutex::new(Vec::new()),
            release: Mutex::new(false),
            cv: Condvar::new(),
        });
        let running = start(Arc::clone(&mock), allow_all);
        let mut clients = Vec::new();
        for id in 1..=16 {
            let name = running.name.clone();
            clients.push(std::thread::spawn(move || {
                exchange(&name, format!("TBB1 MINIMIZE {id}\n").as_bytes())
            }));
        }
        let started = Instant::now();
        while mock.calls.lock().unwrap().len() < 16 {
            assert!(
                started.elapsed() < Duration::from_secs(8),
                "timed out with {} in-flight calls",
                mock.calls.lock().unwrap().len()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let name = running.name.clone();
        let busy = std::thread::spawn(move || exchange(&name, b"TBB1 ACTIVATE 99\n"));
        let busy = busy.join().expect("busy client");
        // The 16 holders are still inside perform, so this must not have waited on them.
        assert_eq!(busy, "ERR BUSY\n");

        *mock.release.lock().unwrap() = true;
        mock.cv.notify_all();
        for client in clients {
            assert_eq!(client.join().unwrap(), "OK\n");
        }
    }
}
