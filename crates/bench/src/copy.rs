//! `crowbar-bench --copy <work folder> [dest folder] [--runs N]`: copying a
//! tree of small files and two large files, four ways:
//!
//! - the copy queue (`CopyQueue`), without and with checking the copies;
//! - Windows' own copy (`IFileOperation`, as Explorer and the app's old
//!   paste), with its dialogs off;
//! - `std::fs::copy`, one file after another (a floor to compare with).
//!
//! The sources are made once in `<work>\copy-source` (5,000 files of 1–64
//! KB in 50 folders; two of 512 MB). Each run copies into
//! `<dest>\copy-out` (default: the work folder), which is deleted after
//! each run, outside the timing. One untimed copy warms the cache for the
//! sources; then the methods take turns, a different one first each run, so
//! none always meets the disk still writing out the last copy. The median
//! is reported.

#![allow(clippy::disallowed_methods)] // A benchmark: it is the disk work.

use crowbar_fs_engine::{CopyKind, CopyPhase, CopyQueue, FileOps, Op, OpEvent, OpsOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SMALL_FILES: usize = 5_000;
const SMALL_FOLDERS: usize = 50;
const LARGE_FILES: usize = 2;
const LARGE_SIZE: usize = 512 << 20;

pub fn run(work: &Path, dest: Option<&Path>, runs: usize) -> Result<(), String> {
    let source = work.join("copy-source");
    let small = source.join("small");
    let large = source.join("large");
    make(&small, &large)?;
    let out = dest.unwrap_or(work).join("copy-out");
    let size = |dir: &Path| tally(dir).map(|s| s.bytes);
    let (small_bytes, large_bytes) = (
        size(&small).map_err(|e| e.to_string())?,
        size(&large).map_err(|e| e.to_string())?,
    );
    println!(
        "from {} to {}; runs: {runs}, median\n",
        source.display(),
        out.display()
    );
    println!(
        "{:<26} {:>22} {:>22}",
        "",
        format!("{SMALL_FILES} small, {} MB", small_bytes / 1_000_000),
        format!("{LARGE_FILES} large, {} MB", large_bytes / 1_000_000),
    );
    let methods: [(&str, Method); 4] = [
        ("copy queue", Method::Queue(false)),
        ("copy queue, verified", Method::Queue(true)),
        ("Windows (IFileOperation)", Method::Shell),
        ("std::fs::copy", Method::Std),
    ];
    // Methods take turns, a different one first each run, so none always
    // meets the disk still writing out the last one's copy; one copy before
    // the timed runs warms the cache for the sources.
    let sets = [
        (&small, small_bytes, SMALL_FILES),
        (&large, large_bytes, LARGE_FILES),
    ];
    let mut times = vec![[Vec::new(), Vec::new()]; methods.len()];
    for (s, (set, _, _)) in sets.iter().enumerate() {
        remove(&out)?;
        std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
        Method::Std.copy(set, &out)?;
        for run in 0..runs {
            for k in 0..methods.len() {
                let m = (run + k) % methods.len();
                remove(&out)?;
                std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
                let t = Instant::now();
                methods[m].1.copy(set, &out)?;
                times[m][s].push(t.elapsed());
                check(set, &out.join(set.file_name().unwrap_or_default()))?;
            }
        }
    }
    remove(&out)?;
    for ((name, _), mut per_set) in methods.iter().zip(times) {
        let cells: Vec<String> = sets
            .iter()
            .zip(per_set.iter_mut())
            .map(|(&(_, bytes, files), t)| {
                t.sort();
                let t = t[t.len() / 2].as_secs_f64();
                format!(
                    "{:>6.2} s {:>5.0} MB/s {:>5.0}/s",
                    t,
                    bytes as f64 / 1e6 / t,
                    files as f64 / t
                )
            })
            .collect();
        println!("{name:<26} {:>22} {:>22}", cells[0], cells[1]);
    }
    println!("\n(MB/s and files a second; methods take turns, sources warm in the cache)");
    Ok(())
}

#[derive(Clone, Copy)]
enum Method {
    Queue(bool),
    Shell,
    Std,
}

impl Method {
    fn copy(self, source: &Path, dest: &Path) -> Result<(), String> {
        match self {
            Method::Queue(verify) => {
                let q = CopyQueue::start(|| {}).map_err(|e| e.to_string())?;
                q.set_verify(verify);
                let id = q.add(
                    CopyKind::Copy,
                    vec![source.to_path_buf()],
                    dest.to_path_buf(),
                );
                loop {
                    let job = q.jobs().into_iter().find(|j| j.id == id).ok_or("no job")?;
                    if job.phase.ended() {
                        if job.phase != CopyPhase::Done || job.problem_count > 0 {
                            return Err(format!("queue: {:?} {:?}", job.phase, job.problems));
                        }
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            Method::Shell => {
                let options = OpsOptions {
                    owner: 0,
                    quiet: true,
                };
                let mut ops = FileOps::spawn(options, || {}).map_err(|e| e.to_string())?;
                let id = ops.submit(Op::Copy {
                    sources: vec![source.to_path_buf()],
                    dest: dest.to_path_buf(),
                });
                for event in ops.events().iter() {
                    if let OpEvent::Finished { id: done, result } = event {
                        if done == id {
                            return result.map_err(|e| format!("shell: {e}"));
                        }
                    }
                }
                Err("shell: no answer".into())
            }
            Method::Std => copy_tree(source, &dest.join(source.file_name().unwrap_or_default()))
                .map_err(|e| format!("std: {e}")),
        }
    }
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (f, t) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type()?.is_dir() {
            copy_tree(&f, &t)?;
        } else {
            std::fs::copy(&f, &t)?;
        }
    }
    Ok(())
}

/// The copy has as many files and bytes as the source.
fn check(source: &Path, copy: &Path) -> Result<(), String> {
    let a = tally(source).map_err(|e| e.to_string())?;
    let b = tally(copy).map_err(|e| format!("{}: {e}", copy.display()))?;
    if (a.files, a.bytes) != (b.files, b.bytes) {
        return Err(format!(
            "{}: {} files, {} bytes; the source has {} and {}",
            copy.display(),
            b.files,
            b.bytes,
            a.files,
            a.bytes
        ));
    }
    Ok(())
}

/// Files and bytes below `dir`.
fn tally(dir: &Path) -> std::io::Result<crowbar_fs_engine::FolderSize> {
    let lister = crowbar_fs_engine::default_lister();
    let never = std::sync::atomic::AtomicBool::new(false);
    crowbar_fs_engine::folder_size(lister.as_ref(), dir, &never)
}

fn remove(dir: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

/// Makes the sources once: small files of varied sizes, large ones of
/// bytes that do not compress.
fn make(small: &Path, large: &Path) -> Result<(), String> {
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    if !small.is_dir() {
        let t = Instant::now();
        for i in 0..SMALL_FILES {
            let dir = small.join(format!("folder_{:02}", i % SMALL_FOLDERS));
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let len = 1024 + (next() % (63 * 1024)) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            std::fs::write(dir.join(format!("file_{i:05}.bin")), bytes)
                .map_err(|e| e.to_string())?;
        }
        println!(
            "made {SMALL_FILES} small files in {:.1} s",
            t.elapsed().as_secs_f64()
        );
    }
    if !large.is_dir() {
        let t = Instant::now();
        std::fs::create_dir_all(large).map_err(|e| e.to_string())?;
        for i in 0..LARGE_FILES {
            let path: PathBuf = large.join(format!("large_{i}.bin"));
            let mut f =
                std::io::BufWriter::new(std::fs::File::create(&path).map_err(|e| e.to_string())?);
            let mut block = vec![0u8; 1 << 20];
            for _ in 0..LARGE_SIZE >> 20 {
                for chunk in block.chunks_mut(8) {
                    chunk.copy_from_slice(&next().to_le_bytes()[..chunk.len()]);
                }
                f.write_all(&block).map_err(|e| e.to_string())?;
            }
            f.flush().map_err(|e| e.to_string())?;
        }
        println!(
            "made {LARGE_FILES} large files in {:.1} s",
            t.elapsed().as_secs_f64()
        );
    }
    Ok(())
}
