//! Extracting from archives, off the UI thread: to open files that are in
//! one, to copy them out (by the clipboard), and "Extract all". Each job
//! runs on its own thread ("crowbar-extract") and tells its progress; the
//! app acts on each finished job (opens, puts on the clipboard, goes to the
//! new folder).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::search::Scope;
use crate::selection::Stamp;
use crossbeam_channel::{Receiver, Sender};
use crowbar_fs_engine::archive::{self, Extracted, LeftOut};
use crowbar_fs_engine::ControlFlow;

/// How long closing the app waits for the jobs to delete what is half
/// written: a stopped job ends within a chunk.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// What the extracted items are for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Open,
    Copy,
    /// The whole archive into a new folder beside it.
    All,
    /// The whole archive into the folder it is in ("Extract here").
    Here,
    /// The items into a new ZIP: `archive` is the folder it goes in.
    Compress,
}

/// A finished job.
#[derive(Debug)]
pub struct Finished {
    pub purpose: Purpose,
    /// What was made (for `All`: the new folder), or why not.
    pub result: Result<Vec<PathBuf>, String>,
    /// What is to be told besides: parts that were not extracted.
    pub note: Option<String>,
    /// As given to [`Extractions::start`].
    pub starter: Starter,
}

/// Whom a job is for, as it was when the job started.
#[derive(Debug, Clone, Default)]
pub struct Starter {
    pub pane: u64,
    /// The folder that pane was in, and the search it showed there.
    pub place: (PathBuf, Option<(String, Scope)>),
    /// Its selection.
    pub selection: Stamp,
}

struct Job {
    what: String,
    /// Packing, not unpacking (for the status line).
    compress: bool,
    done: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

pub struct Extractions {
    jobs: Vec<(u64, Job)>,
    next: u64,
    tx: Sender<(u64, Finished)>,
    rx: Receiver<(u64, Finished)>,
    repaint: egui::Context,
}

impl Extractions {
    pub fn new(ctx: &egui::Context) -> Extractions {
        let (tx, rx) = crossbeam_channel::unbounded();
        Extractions {
            jobs: Vec::new(),
            next: 0,
            tx,
            rx,
            repaint: ctx.clone(),
        }
    }

    /// Starts extracting `items` (paths inside `archive`; ignored for
    /// `All`). `what` names the job while it runs; `starter` comes back
    /// with what was made.
    pub fn start(
        &mut self,
        purpose: Purpose,
        archive: PathBuf,
        items: Vec<PathBuf>,
        what: String,
        starter: Starter,
    ) {
        let job = Job {
            what,
            compress: purpose == Purpose::Compress,
            done: Arc::default(),
            total: Arc::default(),
            stop: Arc::default(),
        };
        let id = self.next;
        self.next += 1;
        let (done, total, stop) = (job.done.clone(), job.total.clone(), job.stop.clone());
        let (tx, repaint) = (self.tx.clone(), self.repaint.clone());
        let failed = starter.clone();
        let started = thread::Builder::new()
            .name("crowbar-extract".into())
            .spawn(move || {
                let mut progress = |d: u64, t: u64| {
                    done.store(d, Ordering::Relaxed);
                    total.store(t, Ordering::Relaxed);
                    // Once a tick however often this runs, and once more
                    // after the last: egui keeps the earliest frame due.
                    repaint.request_repaint_after(crate::ui::TICK);
                    if stop.load(Ordering::Relaxed) {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                };
                // Jobs that write beside the user's files run one at a
                // time: each picks free names ("photos (2)") before
                // writing, so two at once could pick the same one.
                let _turn = writes_in_place(purpose)
                    .then(|| IN_PLACE.lock().unwrap_or_else(|e| e.into_inner()));
                let result = if stop.load(Ordering::Relaxed) {
                    Err("stopped".to_owned())
                } else {
                    run(purpose, &archive, &items, &mut progress)
                };
                let note = result.as_ref().ok().and_then(|r| note(&r.left_out));
                let finished = Finished {
                    purpose,
                    result: result.map(|r| r.made),
                    note,
                    starter,
                };
                let _ = tx.send((id, finished));
                repaint.request_repaint();
            });
        match started {
            Ok(_) => self.jobs.push((id, job)),
            Err(e) => {
                let _ = self.tx.send((
                    id,
                    Finished {
                        purpose,
                        result: Err(format!("Cannot extract: {e}")),
                        note: None,
                        starter: failed,
                    },
                ));
            }
        }
    }

    /// The jobs that finished since the last call.
    pub fn poll(&mut self) -> Vec<Finished> {
        let mut out = Vec::new();
        while let Ok((id, finished)) = self.rx.try_recv() {
            self.jobs.retain(|(j, _)| *j != id);
            out.push(finished);
        }
        out
    }

    /// "Extracting photos.zip… 45%" while a job runs.
    pub fn busy(&self) -> Option<String> {
        let (_, job) = self.jobs.first()?;
        let verb = if job.compress {
            "Compressing"
        } else {
            "Extracting"
        };
        let (done, total) = (
            job.done.load(Ordering::Relaxed),
            job.total.load(Ordering::Relaxed),
        );
        let more = match self.jobs.len() {
            1 => String::new(),
            n => format!(" (+{} more)", n - 1),
        };
        let what = crate::format::short_name(&job.what);
        Some(match done.saturating_mul(100).checked_div(total) {
            Some(pct) if total > 0 => format!("{verb} {what}\u{2026} {pct}%{more}"),
            _ => format!("{verb} {what}\u{2026}{more}"),
        })
    }

    #[cfg(all(test, windows))]
    pub fn is_busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Stops every job (each leaves no half-written file).
    pub fn stop(&self) {
        for (_, job) in &self.jobs {
            job.stop.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for Extractions {
    /// Stops the jobs and waits (not for long) until each has deleted the
    /// file it was writing: the process may end right after this.
    fn drop(&mut self) {
        self.stop();
        let until = Instant::now() + CLOSE_WAIT;
        while !self.jobs.is_empty() {
            let Ok((id, _)) = self.rx.recv_deadline(until) else {
                break;
            };
            self.jobs.retain(|(j, _)| *j != id);
        }
    }
}

/// Held by the job writing into a folder of the user's.
static IN_PLACE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The job writes into a folder of the user's, not a temporary one.
fn writes_in_place(purpose: Purpose) -> bool {
    matches!(purpose, Purpose::All | Purpose::Here | Purpose::Compress)
}

fn run(
    purpose: Purpose,
    archive: &Path,
    items: &[PathBuf],
    progress: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
) -> Result<Extracted, String> {
    let done = match purpose {
        Purpose::All => {
            let parent = archive.parent().unwrap_or(Path::new(""));
            archive::extract_all(archive, parent, progress)
        }
        Purpose::Here => {
            let parent = archive.parent().unwrap_or(Path::new(""));
            archive::extract_here(archive, parent, progress)
        }
        Purpose::Compress => {
            let zip = archive::zip_name(items, archive);
            archive::compress_zip(items, &zip, progress).map(|()| Extracted {
                made: vec![zip],
                ..Extracted::default()
            })
        }
        Purpose::Open | Purpose::Copy => archive::temp_folder()
            .and_then(|dest| archive::extract(archive, items, &dest, progress))
            .map(|done| match purpose {
                Purpose::Open => without_loose_links(done),
                _ => done,
            }),
    };
    done.map_err(|e| e.to_string())
}

/// A link is extracted without what it leads to, unless that was asked for
/// too: then there is nothing to open.
#[allow(clippy::disallowed_methods)] // Off the UI thread (see `start`).
fn without_loose_links(mut done: Extracted) -> Extracted {
    let left_out = &mut done.left_out;
    done.made.retain(|path| {
        let Ok(target) = std::fs::read_link(path) else {
            return true;
        };
        let there = path.exists();
        if !there {
            left_out.push(LeftOut {
                path: path.file_name().map(PathBuf::from).unwrap_or_default(),
                why: format!("it is a link to {}", target.display()),
            });
        }
        there
    });
    done
}

/// What to say of the parts that were not extracted.
fn note(left_out: &[LeftOut]) -> Option<String> {
    let first = left_out.first()?;
    let (path, why) = (first.path.display(), &first.why);
    Some(match left_out.len() {
        1 => format!("Not extracted: {path} ({why})"),
        n => {
            let n = crate::format::thousands(n as u64);
            format!("{n} items not extracted, such as {path} ({why})")
        }
    })
}

#[cfg(test)]
mod pace {
    use super::*;
    use std::time::{Duration, Instant};

    /// Progress draws once a tick, however often it comes; the end at once.
    #[test]
    #[allow(clippy::disallowed_methods)] // Test setup.
    fn progress_waits_for_a_tick_and_the_end_does_not() {
        let dir = std::env::temp_dir().join(format!("crowbar-pace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let items: Vec<PathBuf> = (0..50).map(|i| dir.join(format!("{i}.txt"))).collect();
        for item in &items {
            std::fs::write(item, vec![b'x'; 100_000]).unwrap();
        }
        let ctx = egui::Context::default();
        let (send, asked) = crossbeam_channel::unbounded();
        ctx.set_request_repaint_callback(move |info| {
            let _ = send.send(info.delay);
        });
        let mut jobs = Extractions::new(&ctx);
        jobs.start(
            Purpose::Compress,
            dir.clone(),
            items,
            "50 files".into(),
            Starter::default(),
        );
        // No frame is drawn here, so egui passes on each earlier time once.
        let wait = Duration::from_secs(20);
        assert_eq!(asked.recv_timeout(wait), Ok(crate::ui::TICK));
        assert_eq!(asked.recv_timeout(wait), Ok(Duration::ZERO));
        let t = Instant::now();
        while jobs.poll().is_empty() {
            assert!(t.elapsed() < wait, "asked for a frame before the end");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::disallowed_methods)] // Test setup and checks.
mod links {
    use super::*;

    #[test]
    fn what_is_not_extracted_is_told() {
        let left = |path: &str| LeftOut {
            path: path.into(),
            why: "it is a link".into(),
        };
        assert_eq!(note(&[]), None);
        let one = note(&[left("a/b")]).unwrap();
        assert_eq!(one, "Not extracted: a/b (it is a link)");
        let two = note(&[left("a/b"), left("c")]).unwrap();
        assert_eq!(two, "2 items not extracted, such as a/b (it is a link)");
    }

    #[test]
    fn a_link_opens_only_with_what_it_leads_to() {
        let dir = std::env::temp_dir().join(format!("crowbar-loose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let [file, good, loose] = ["file", "good", "loose"].map(|n| dir.join(n));
        std::fs::write(&file, "x").unwrap();
        std::os::unix::fs::symlink("file", &good).unwrap();
        std::os::unix::fs::symlink("gone", &loose).unwrap();
        let done = without_loose_links(Extracted {
            made: vec![file.clone(), good.clone(), loose],
            left_out: Vec::new(),
        });
        assert_eq!(done.made, [file, good]);
        assert_eq!(done.left_out[0].path, Path::new("loose"));
        assert_eq!(done.left_out[0].why, "it is a link to gone");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// The archive paths here are Windows paths (`a\readme.txt`).
#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[allow(clippy::disallowed_methods)] // Test setup.
    fn make_zip(path: &Path) {
        use std::io::Write;
        let mut zip = zip_writer(path);
        zip.start_file("a/readme.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"hello").unwrap();
        zip.finish().unwrap();
    }

    #[allow(clippy::disallowed_methods)] // Test setup.
    fn zip_writer(path: &Path) -> zip::ZipWriter<std::fs::File> {
        zip::ZipWriter::new(std::fs::File::create(path).unwrap())
    }

    fn wait(x: &mut Extractions) -> Vec<Finished> {
        let start = Instant::now();
        let mut all = Vec::new();
        while x.is_busy() || all.is_empty() {
            all.extend(x.poll());
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        all
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // Test setup and checks.
    fn extracts_to_open_and_all_into_a_new_folder() {
        let dir = std::env::temp_dir().join(format!("crowbar-extract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip = dir.join("box.zip");
        make_zip(&zip);
        let mut x = Extractions::new(&egui::Context::default());

        x.start(
            Purpose::Open,
            zip.clone(),
            vec![PathBuf::from(r"a\readme.txt")],
            "readme.txt".into(),
            Starter::default(),
        );
        assert!(x
            .busy()
            .is_some_and(|s| s.starts_with("Extracting readme.txt")));
        let done = wait(&mut x);
        assert_eq!(done[0].purpose, Purpose::Open);
        let made = done[0].result.as_ref().unwrap();
        assert_eq!(std::fs::read_to_string(&made[0]).unwrap(), "hello");
        assert!(made[0].starts_with(std::env::temp_dir()));

        x.start(
            Purpose::All,
            zip.clone(),
            Vec::new(),
            "box.zip".into(),
            Starter::default(),
        );
        let done = wait(&mut x);
        assert_eq!(done[0].result.as_ref().unwrap(), &[dir.join("box")]);
        assert!(dir.join("box").join("a").join("readme.txt").is_file());

        // A path that is not in the archive is an error to show.
        x.start(
            Purpose::Copy,
            zip,
            vec![PathBuf::from("nope")],
            "nope".into(),
            Starter::default(),
        );
        assert!(wait(&mut x)[0].result.is_err());
        assert!(x.busy().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
