//! The helper's work, the same in a console and as a service: index the
//! drives, serve the pipe until told to stop, save.

use anyhow::{Context, Result};
use crowbar_index::pipe::{pipe_name, Server};
use crowbar_index::proto::VolumeStatus;
use crowbar_index::{fixed_ntfs_volumes, new_fixed_ntfs_volumes, remote, Engine};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, OnceLock};

pub enum Where {
    Dir(PathBuf),
    Memory,
}

pub struct RunOptions {
    /// The one account allowed on the pipe.
    pub user: String,
    pub index: Where,
    /// `C:\`…; `None` for every fixed NTFS drive, also those that come later.
    pub drives: Option<Vec<String>>,
}

/// The running server, so Ctrl+C or the service manager can stop it.
static SERVER: OnceLock<Arc<Server>> = OnceLock::new();

/// Stops [`run`]: it saves and returns. False if it has not started serving.
pub fn stop() -> bool {
    SERVER.get().map(|s| s.stop()).is_some()
}

/// Runs until [`stop`]. `ready` is called once the pipe is up.
pub fn run(options: &RunOptions, log: &(dyn Fn(&str) + Sync), ready: impl FnOnce()) -> Result<()> {
    let roots = match &options.drives {
        Some(d) => d.clone(),
        None => fixed_ntfs_volumes(),
    };
    let dir = match &options.index {
        Where::Dir(d) => Some(d.as_path()),
        Where::Memory => None,
    };
    log(&format!(
        "crowbar-helper {}: drives {}, index in {}, for {}",
        env!("CARGO_PKG_VERSION"),
        roots.join(" "),
        dir.map_or("memory only".into(), |d| d.display().to_string()),
        options.user
    ));
    let (changed, changes) = mpsc::channel::<()>();
    let engine = Arc::new(Engine::start(dir, roots, move || {
        let _ = changed.send(());
    }));
    if options.drives.is_none() {
        engine.watch_drives(new_fixed_ntfs_volumes);
    }
    let server =
        Server::new(&pipe_name(&options.user), &options.user).context("opening the pipe")?;
    let server = Arc::new(server);
    if SERVER.set(Arc::clone(&server)).is_err() {
        anyhow::bail!("already running");
    }
    let watched = Arc::downgrade(&engine);
    std::thread::scope(|scope| {
        // Logs each drive's status when it changes, until the engine is gone.
        scope.spawn(move || {
            let mut last: Vec<VolumeStatus> = Vec::new();
            while changes.recv().is_ok() {
                while changes.try_recv().is_ok() {}
                let Some(engine) = watched.upgrade() else {
                    break;
                };
                let now = engine.status();
                for v in &now {
                    let before = last.iter().find(|l| l.root == v.root);
                    if before.is_none_or(|b| b.state != v.state || b.detail != v.detail) {
                        log(&format!(
                            "{} {:?}: {} items, {}",
                            v.root, v.state, v.records, v.detail
                        ));
                    }
                }
                for v in &last {
                    if !now.iter().any(|n| n.root == v.root) {
                        log(&format!("{} removed", v.root));
                    }
                }
                last = now;
            }
        });
        log(&format!("serving {}", pipe_name(&options.user)));
        ready();
        let served = remote::serve(Arc::clone(&engine), server);
        log("stopping: saving the indexes");
        engine.shutdown();
        drop(engine);
        log("stopped");
        served.context("serving the pipe")
    })
}

/// [`run`] in a console: Ctrl+C or closing the window stops it cleanly.
pub fn console(options: &RunOptions, log: &(dyn Fn(&str) + Sync)) -> Result<()> {
    use windows::core::BOOL;
    use windows::Win32::System::Console::SetConsoleCtrlHandler;

    unsafe extern "system" fn on_ctrl(_kind: u32) -> BOOL {
        // Not serving yet: let Windows end the process as usual.
        stop().into()
    }
    // SAFETY: `on_ctrl` is a plain function that stays valid for the
    // process's life and only touches a OnceLock and an event.
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), true) }.context("catching Ctrl+C")?;
    run(options, log, || log("ready; Ctrl+C stops"))
}
