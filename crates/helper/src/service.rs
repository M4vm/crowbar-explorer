//! Running under the Windows service manager: report the states it expects,
//! stop on its Stop and Shutdown requests, log to a file (there is no console).

use crate::install::{data_dir, index_dir, SERVICE_NAME};
use crate::run::{run, stop, RunOptions, Where};
use anyhow::{bail, Context, Result};
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, NO_ERROR};
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
    SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};

/// The status handle from RegisterServiceCtrlHandlerExW, as an address.
static STATUS: AtomicUsize = AtomicUsize::new(0);
/// Windows asked for the stop: an error on the way out is then no failure
/// that it should answer with a restart (an update may be replacing the exe).
static ASKED_TO_STOP: AtomicBool = AtomicBool::new(false);
static CHECKPOINT: AtomicU32 = AtomicU32::new(0);
/// Win32 code for "the service failed with its own error code".
const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Hands this process to the service manager; returns when the service stops.
pub fn dispatch() -> Result<()> {
    let mut name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table is terminated by an empty entry and outlives the call,
    // which blocks until the service has stopped.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .context("not started by the service manager (to run by hand: crowbar-helper run)")
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name = wide(SERVICE_NAME);
    // SAFETY: the name is NUL-terminated; `on_control` lives as long as the
    // process; no context pointer.
    let Ok(handle) =
        (unsafe { RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(on_control), None) })
    else {
        return;
    };
    STATUS.store(handle.0 as usize, Ordering::SeqCst);
    report(SERVICE_START_PENDING, 0, 30_000);
    let log = Log::open();
    let logf = |line: &str| log.line(line);
    let code = match options().and_then(|o| run(&o, &logf, || report(SERVICE_RUNNING, 0, 0))) {
        Ok(()) => 0,
        Err(e) => {
            log.line(&format!("error: {e:#}"));
            u32::from(!ASKED_TO_STOP.load(Ordering::SeqCst))
        }
    };
    report(SERVICE_STOPPED, code, 0);
}

/// The service's options: `--user SID` from its command line.
fn options() -> Result<RunOptions> {
    let args: Vec<String> = std::env::args().collect();
    let user = match args.iter().position(|a| a == "--user") {
        Some(i) if i + 1 < args.len() => args[i + 1].clone(),
        _ => bail!("the service has no --user"),
    };
    if !crowbar_index::pipe::is_sid(&user) {
        bail!("not a SID: {user}");
    }
    Ok(RunOptions {
        user,
        index: Where::Dir(index_dir()?),
        drives: None,
    })
}

unsafe extern "system" fn on_control(
    control: u32,
    _event: u32,
    _data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            ASKED_TO_STOP.store(true, Ordering::SeqCst);
            report(SERVICE_STOP_PENDING, 0, 30_000);
            stop();
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

/// Tells the service manager the state. `exit` is our own error code (0 = ok).
fn report(state: SERVICE_STATUS_CURRENT_STATE, exit: u32, wait_ms: u32) {
    let handle = STATUS.load(Ordering::SeqCst);
    if handle == 0 {
        return;
    }
    let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: if exit == 0 {
            0
        } else {
            ERROR_SERVICE_SPECIFIC_ERROR
        },
        dwServiceSpecificExitCode: exit,
        dwCheckPoint: if pending {
            CHECKPOINT.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            0
        },
        dwWaitHint: wait_ms,
    };
    // SAFETY: the handle came from RegisterServiceCtrlHandlerExW and needs no
    // closing; `status` lives across the call.
    let _ = unsafe { SetServiceStatus(SERVICE_STATUS_HANDLE(handle as *mut c_void), &status) };
}

/// `helper.log` in the data folder, started afresh once it passes 1 MB.
struct Log {
    file: Mutex<Option<File>>,
    started: Instant,
}

impl Log {
    fn open() -> Self {
        let file = data_dir().ok().and_then(|dir| {
            let path = dir.join("helper.log");
            let fresh = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20);
            OpenOptions::new()
                .create(true)
                .append(!fresh)
                .write(true)
                .truncate(fresh)
                .open(path)
                .ok()
        });
        Self {
            file: Mutex::new(file),
            started: Instant::now(),
        }
    }

    fn line(&self, line: &str) {
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = file.as_mut() {
            let _ = writeln!(f, "[{:7.1} s] {line}", self.started.elapsed().as_secs_f64());
        }
    }
}
