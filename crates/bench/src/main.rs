//! Listing and folder-size benchmarks.
//!
//! Usage:
//!   crowbar-bench <folder> [--runs N]           compare every backend on <folder>
//!   crowbar-bench --walk <folder> [--runs N]    folder_size on 1, 2, 4, 8, all threads
//!   crowbar-bench --watch <folder> [--runs N]   time from a new file to the watcher's
//!                                               event and to a re-list that shows it
//!   crowbar-bench --index [drive] [--runs N]    read a drive's MFT into the index (admin);
//!   crowbar-bench --sizes [drive] [--runs N]    fill in every file's size and folder total (admin);
//!                                               every fixed NTFS drive without one
//!   crowbar-bench --journal <folder> [--runs N] time from create/rename/delete in <folder>
//!                                               to the change being in the index (admin)
//!   crowbar-bench --save <folder> [--runs N]    save and load the drive's index in <folder>,
//!                                               then load + catch up after 1,000 new files (admin)
//!   crowbar-bench --search <folder> [--runs N]  search the folder's drive, everywhere and
//!                                               below <folder> (admin)
//!   crowbar-bench --local-index <work folder> [--runs N]  build, save, load and search the
//!                                               index of this computer's disks (Linux)
//!   crowbar-bench --thumbs <folder> [--runs N] decode, downscale and BC7-encode the
//!                                               images in <folder> every way (Windows)
//!   crowbar-bench --thumbs-cold <folder> [--runs N]  the thumbnail pool on <folder>'s images
//!                                               read from the disk, not the file cache (Windows)
//!   crowbar-bench --thumbs-sources <folder>     time each thumbnail source (pictures, video,
//!                                               shell) on the files in <folder> (Windows)
//!   crowbar-bench --rename <folder> [--apply] [--runs N]  batch rename preview of every
//!                                               item in <folder>; with --apply, renames them
//!                                               all and back (use a fixture)
//!   crowbar-bench --archive <file> [--runs N]   read an archive's index and list its top
//!   crowbar-bench --archive <file> --extract <folder>   unpack it all into a new folder there
//!   crowbar-bench --make-fixture-zip <file> <N> a ZIP of N small files in 100 folders
//!   crowbar-bench --make-fixture <folder> <N>   create N empty files to test with
//!   crowbar-bench --make-fixture-photos <folder> <N>  create N 12 MP test photos (Windows)
//!
//! Reports time to first batch (what the user feels) and total time, per backend.
//! Run each folder twice: the first pass is "cold-ish", later ones hit the OS cache.

use crowbar_fs_engine::{
    default_lister, folder_size, folder_size_here, listers, watch_folder, ControlFlow, Lister,
    WatchEvent,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

#[cfg(windows)]
mod copy;
#[cfg(windows)]
mod fuzzy;
#[cfg(target_os = "linux")]
mod local;
#[cfg(windows)]
mod thumbs;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("--make-fixture") => make_fixture(&args[1..]),
        Some("--make-fixture-photos") => make_photos(&args[1..]),
        Some("--thumbs-sources") => match args.get(1) {
            Some(folder) => thumbs_sources(Path::new(folder)),
            None => Err(usage()),
        },
        Some("--thumbs-cold") => match args.get(1) {
            Some(folder) => {
                parse_runs(&args[2..], 3).and_then(|runs| thumbs_cold(Path::new(folder), runs))
            }
            None => Err(usage()),
        },
        Some("--thumbs") => match args.get(1) {
            Some(folder) => {
                parse_runs(&args[2..], 3).and_then(|runs| thumbs(Path::new(folder), runs))
            }
            None => Err(usage()),
        },
        Some("--walk") => match args.get(1) {
            Some(folder) => {
                parse_runs(&args[2..], 3).and_then(|runs| walk(Path::new(folder), runs))
            }
            None => Err(usage()),
        },
        Some("--index") => match args.get(1).filter(|a| !a.starts_with("--")) {
            Some(drive) => {
                parse_runs(&args[2..], 3).and_then(|runs| index(std::slice::from_ref(drive), runs))
            }
            None => parse_runs(&args[1..], 3)
                .and_then(|runs| index(&crowbar_index::fixed_ntfs_volumes(), runs)),
        },
        Some("--sizes") => match args.get(1).filter(|a| !a.starts_with("--")) {
            Some(drive) => {
                parse_runs(&args[2..], 3).and_then(|runs| sizes(std::slice::from_ref(drive), runs))
            }
            None => parse_runs(&args[1..], 3)
                .and_then(|runs| sizes(&crowbar_index::fixed_ntfs_volumes(), runs)),
        },
        Some("--journal") => match args.get(1) {
            Some(folder) => {
                parse_runs(&args[2..], 21).and_then(|runs| journal(Path::new(folder), runs))
            }
            None => Err(usage()),
        },
        Some("--save") => match args.get(1) {
            Some(folder) => {
                parse_runs(&args[2..], 3).and_then(|runs| save_load(Path::new(folder), runs))
            }
            None => Err(usage()),
        },
        Some("--search") => match args.get(1) {
            Some(folder) => {
                parse_runs(&args[2..], 5).and_then(|runs| search(Path::new(folder), runs))
            }
            None => Err(usage()),
        },
        #[cfg(target_os = "linux")]
        Some("--local-index") => match args.get(1) {
            Some(work) => {
                parse_runs(&args[2..], 2).and_then(|runs| local::run(Path::new(work), runs))
            }
            None => Err(usage()),
        },
        Some("--locks") => {
            let paths: Vec<PathBuf> = args[1..]
                .iter()
                .take_while(|a| !a.starts_with("--"))
                .map(PathBuf::from)
                .collect();
            let rest = &args[1 + paths.len()..];
            if paths.is_empty() {
                Err(usage())
            } else {
                parse_runs(rest, 5).and_then(|runs| locks(&paths, runs))
            }
        }
        Some("--archive") => match args.get(1) {
            Some(file) => match (args.get(2).map(String::as_str), args.get(3)) {
                (Some("--extract"), Some(dest)) => extract(Path::new(file), Path::new(dest)),
                _ => parse_runs(&args[2..], 5).and_then(|runs| archive(Path::new(file), runs)),
            },
            None => Err(usage()),
        },
        Some("--make-fixture-zip") => match (args.get(1), args.get(2).and_then(|n| n.parse().ok()))
        {
            (Some(file), Some(n)) => make_zip(Path::new(file), n),
            _ => Err(usage()),
        },
        Some("--rename") => match args.get(1) {
            Some(folder) => {
                let apply = args.get(2).is_some_and(|a| a == "--apply");
                let rest = &args[if apply { 3 } else { 2 }..];
                parse_runs(rest, 5).and_then(|runs| rename(Path::new(folder), apply, runs))
            }
            None => Err(usage()),
        },
        #[cfg(windows)]
        Some("--copy") => {
            let paths: Vec<&String> = args[1..]
                .iter()
                .take_while(|a| !a.starts_with("--"))
                .collect();
            let rest = &args[1 + paths.len()..];
            match paths.as_slice() {
                [work] => parse_runs(rest, 3)
                    .and_then(|runs| copy::run(Path::new(work.as_str()), None, runs)),
                [work, dest] => parse_runs(rest, 3).and_then(|runs| {
                    copy::run(
                        Path::new(work.as_str()),
                        Some(Path::new(dest.as_str())),
                        runs,
                    )
                }),
                _ => Err(usage()),
            }
        }
        #[cfg(windows)]
        Some("--fuzzy") => match args.get(1).filter(|a| !a.starts_with("--")) {
            Some(drive) => parse_runs(&args[2..], 5).and_then(|runs| fuzzy::run(drive, runs)),
            None => parse_runs(&args[1..], 5).and_then(|runs| fuzzy::run("C:\\", runs)),
        },
        Some("--watch") => match args.get(1) {
            Some(folder) => {
                parse_runs(&args[2..], 21).and_then(|runs| watch(Path::new(folder), runs))
            }
            None => Err(usage()),
        },
        Some(folder) if !folder.starts_with("--") => {
            parse_runs(&args[1..], 5).and_then(|runs| run(Path::new(folder), runs))
        }
        _ => Err(usage()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> String {
    "usage:\n  crowbar-bench <folder> [--runs N]\n  crowbar-bench --walk <folder> [--runs N]\n  \
     crowbar-bench --watch <folder> [--runs N]\n  crowbar-bench --index [drive] [--runs N]\n  \
     crowbar-bench --sizes [drive] [--runs N]\n  \
     crowbar-bench --journal <folder> [--runs N]\n  \
     crowbar-bench --save <folder> [--runs N]\n  \
     crowbar-bench --search <folder> [--runs N]\n  \
     crowbar-bench --local-index <work folder> [--runs N]\n  \
     crowbar-bench --fuzzy [drive] [--runs N]\n  \
     crowbar-bench --copy <work folder> [dest folder] [--runs N]\n  \
     crowbar-bench --locks <file or folder>... [--runs N]\n  \
     crowbar-bench --rename <folder> [--apply] [--runs N]\n  \
     crowbar-bench --archive <file> [--runs N]\n  \
     crowbar-bench --archive <file> --extract <folder>\n  \
     crowbar-bench --make-fixture-zip <file> <count>\n  \
     crowbar-bench --thumbs <folder> [--runs N]\n  \
     crowbar-bench --thumbs-cold <folder> [--runs N]\n  \
     crowbar-bench --thumbs-sources <folder>\n  \
     crowbar-bench --make-fixture <folder> <count>\n  \
     crowbar-bench --make-fixture-photos <folder> <count>"
        .into()
}

/// `--runs N` from the arguments after the folder, or `default` without it.
/// Anything else there is an error, not silently ignored.
/// "Who's using it?": time to find the programs holding each path (a
/// folder with what is inside it), median of `runs`.
fn locks(paths: &[PathBuf], runs: usize) -> Result<(), String> {
    println!(
        "{:<44} {:>9} {:>8} {:>8} {:>9}",
        "path", "checked", "skipped", "found", "median"
    );
    for path in paths {
        let mut times = Vec::new();
        let mut last = None;
        for _ in 0..runs {
            let t = Instant::now();
            let found = crowbar_fs_engine::locks::who_uses(std::slice::from_ref(path))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            times.push(t.elapsed());
            last = Some(found);
        }
        times.sort();
        let found = last.unwrap_or_default();
        println!(
            "{:<44} {:>8}{} {:>8} {:>8} {:>6.1} ms",
            path.display().to_string(),
            found.checked,
            if found.capped { "+" } else { " " },
            found.skipped,
            found.lockers.len(),
            times[times.len() / 2].as_secs_f64() * 1e3
        );
        for l in &found.lockers {
            println!("    {} (PID {}, {:?})", l.name, l.pid, l.kind);
        }
    }
    Ok(())
}

/// Batch rename: the preview of every item in `folder` under three rules
/// (listing the folder once, then as each keystroke costs), and with
/// `apply`, renaming them all and back. Medians of `runs`.
#[allow(clippy::disallowed_methods)] // A benchmark: it lists the folder itself.
fn rename(folder: &Path, apply: bool, runs: usize) -> Result<(), String> {
    use crowbar_fs_engine::rename::{self, Item, Rules, Taken};
    let mut items: Vec<Item> = std::fs::read_dir(folder)
        .map_err(|e| format!("{}: {e}", folder.display()))?
        .filter_map(Result::ok)
        .map(|e| Item {
            path: e.path(),
            is_dir: e.file_type().is_ok_and(|t| t.is_dir()),
        })
        .collect();
    items.sort_by(|a, b| a.path.cmp(&b.path));
    println!("{} items in {}", items.len(), folder.display());
    let plain = Rules {
        find: "file".into(),
        replace: "doc".into(),
        ..Rules::default()
    };
    let counter = Rules {
        replace: "Trip {n:7}".into(),
        ..Rules::default()
    };
    let regex = Rules {
        find: r"_(\d+)$".into(),
        replace: " ($1)".into(),
        regex: true,
        ..Rules::default()
    };
    let taken = Taken::default();
    let t = Instant::now();
    rename::preview(&items, &plain.compile()?, &|d, n| taken.has(d, n));
    println!(
        "{:<34} {:>8.1} ms",
        "first preview (lists the folder)",
        ms(t.elapsed())
    );
    for (what, rules) in [
        ("plain text", &plain),
        ("counter", &counter),
        ("regex", &regex),
    ] {
        let compiled = rules.compile()?;
        let mut times = Vec::new();
        let mut ok = 0;
        for _ in 0..runs {
            let t = Instant::now();
            let p = rename::preview(&items, &compiled, &|d, n| taken.has(d, n));
            times.push(t.elapsed());
            ok = p.iter().filter(|p| p.ok()).count();
        }
        println!(
            "{:<34} {:>8.1} ms  ({ok} would change)",
            format!("preview, {what}"),
            ms(median(times))
        );
    }
    if !apply {
        return Ok(());
    }
    let compiled = counter.compile()?;
    let preview = rename::preview(&items, &compiled, &|d, n| taken.has(d, n));
    let renames: Vec<_> = items
        .iter()
        .zip(&preview)
        .filter_map(|(item, p)| {
            let new = p.new.as_deref().filter(|_| p.ok())?;
            Some((item.path.clone(), item.path.with_file_name(new)))
        })
        .collect();
    let (mut there, mut back) = (Vec::new(), Vec::new());
    for _ in 0..runs {
        let t = Instant::now();
        let done: Vec<_> = rename::apply(&renames)
            .into_iter()
            .collect::<std::io::Result<_>>()
            .map_err(|e| format!("rename: {e}"))?;
        there.push(t.elapsed());
        let t = Instant::now();
        for r in rename::undo(&done) {
            r.map_err(|e| format!("undo: {e}"))?;
        }
        back.push(t.elapsed());
    }
    let n = renames.len().max(1) as f64;
    for (what, times) in [("rename", there), ("undo", back)] {
        let m = median(times);
        println!(
            "{:<34} {:>8.1} ms  ({:.0} items/s)",
            format!("{what} {} items", renames.len()),
            ms(m),
            n / m.as_secs_f64()
        );
    }
    Ok(())
}

/// An archive's index read from nothing (first open) and its top listed,
/// then listed again from the kept index (each later folder). Medians.
fn archive(file: &Path, runs: usize) -> Result<(), String> {
    use crowbar_fs_engine::archive;
    let (mut first, mut again) = (Vec::new(), Vec::new());
    let mut items = 0;
    let mut totals = (0, 0);
    for _ in 0..runs {
        archive::forget_all();
        let t = Instant::now();
        let index = archive::index(file)
            .map_err(|e| format!("{}: {e}", file.display()))?
            .ok_or("not an archive file")?;
        totals = index.totals();
        let top = archive::list(file)
            .ok_or("not an archive")?
            .map_err(|e| e.to_string())?;
        first.push(t.elapsed());
        items = top.len();
        let t = Instant::now();
        let _ = archive::list(file);
        again.push(t.elapsed());
    }
    println!(
        "{}: {} files, {:.1} MB unpacked; {items} items at the top",
        file.display(),
        totals.0,
        totals.1 as f64 / 1e6
    );
    println!(
        "{:<30} {:>8.1} ms",
        "index read + top listed",
        ms(median(first))
    );
    println!(
        "{:<30} {:>8.3} ms",
        "listed again (kept index)",
        ms(median(again))
    );
    Ok(())
}

/// Everything in `file` unpacked into a new folder in `dest`, timed once
/// (the disk cache makes a second run a different measurement).
fn extract(file: &Path, dest: &Path) -> Result<(), String> {
    use crowbar_fs_engine::archive;
    let t = Instant::now();
    let mut bytes = 0;
    let all = archive::extract_all(file, dest, &mut |done, _| {
        bytes = done;
        std::ops::ControlFlow::Continue(())
    })
    .map_err(|e| format!("{}: {e}", file.display()))?;
    let took = t.elapsed();
    println!(
        "{} -> {}: {:.1} MB in {:.0} ms ({:.0} MB/s)",
        file.display(),
        all.made.first().map_or(dest, |f| f).display(),
        bytes as f64 / 1e6,
        ms(took),
        bytes as f64 / 1e6 / took.as_secs_f64().max(1e-9)
    );
    Ok(())
}

/// A ZIP of `n` small files spread over 100 folders, deflated.
#[allow(clippy::disallowed_methods)] // Creates the fixture.
fn make_zip(file: &Path, n: usize) -> Result<(), String> {
    use std::io::Write;
    let out = std::fs::File::create(file).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(out));
    let opts = zip::write::SimpleFileOptions::default();
    for i in 0..n {
        zip.start_file(format!("folder_{:03}/file_{i:07}.txt", i % 100), opts)
            .map_err(|e| e.to_string())?;
        zip.write_all(format!("file {i}\n").as_bytes())
            .map_err(|e| e.to_string())?;
    }
    zip.finish().map_err(|e| e.to_string())?;
    println!("wrote {n} files into {}", file.display());
    Ok(())
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn parse_runs(rest: &[String], default: usize) -> Result<usize, String> {
    match rest {
        [] => Ok(default),
        [flag, n] if flag == "--runs" => match n.parse() {
            Ok(runs) if runs > 0 => Ok(runs),
            _ => Err(format!("--runs needs a number above 0, not {n:?}")),
        },
        _ => Err(format!("unexpected arguments {rest:?}\n{}", usage())),
    }
}

struct Sample {
    first_batch: Duration,
    total: Duration,
    entries: usize,
}

fn measure(lister: &dyn Lister, dir: &Path) -> Result<Sample, String> {
    let start = Instant::now();
    let mut first: Option<Duration> = None;
    let mut entries = 0usize;
    lister
        .list(dir, &mut |batch| {
            first.get_or_insert_with(|| start.elapsed());
            entries += batch.len();
            ControlFlow::Continue(())
        })
        .map_err(|e| format!("{}: {e}", lister.name()))?;
    let total = start.elapsed();
    Ok(Sample {
        first_batch: first.unwrap_or(total),
        total,
        entries,
    })
}

/// The middle value; zero for no values.
fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v.get(v.len() / 2).copied().unwrap_or_default()
}

fn run(dir: &Path, runs: usize) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("not a folder: {}", dir.display()));
    }
    println!("folder: {}   runs per backend: {runs}\n", dir.display());
    println!(
        "{:<28} {:>10} {:>14} {:>12} {:>14}",
        "backend", "entries", "first batch", "total", "entries/s"
    );
    for lister in listers() {
        let mut firsts = Vec::with_capacity(runs);
        let mut totals = Vec::with_capacity(runs);
        let mut entries = 0;
        for _ in 0..runs {
            let s = measure(lister.as_ref(), dir)?;
            firsts.push(s.first_batch);
            totals.push(s.total);
            entries = s.entries;
        }
        let total = median(totals);
        let per_sec = entries as f64 / total.as_secs_f64().max(1e-9);
        println!(
            "{:<28} {:>10} {:>11.2} ms {:>9.2} ms {:>14.0}",
            lister.name(),
            entries,
            median(firsts).as_secs_f64() * 1e3,
            total.as_secs_f64() * 1e3,
            per_sec
        );
    }
    println!("\n(medians; times include building Entry values)");
    Ok(())
}

/// Times `folder_size_here` on thread pools of growing size. One untimed warm-up walk
/// first, so every pool sees the same (warm) cache.
fn walk(dir: &Path, runs: usize) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("not a folder: {}", dir.display()));
    }
    let lister = default_lister();
    let never = AtomicBool::new(false);
    let all = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut counts: Vec<usize> = [1, 2, 4, 8, all]
        .into_iter()
        .filter(|&n| n <= all)
        .collect();
    counts.dedup();

    let warm = folder_size(lister.as_ref(), dir, &never).map_err(|e| e.to_string())?;
    println!(
        "folder: {}   lister: {}   runs per thread count: {runs}",
        dir.display(),
        lister.name()
    );
    println!(
        "tree: {} files, {} folders, {:.2} GB, {} folders unreadable\n",
        warm.files,
        warm.dirs,
        warm.bytes as f64 / 1e9,
        warm.errors
    );
    println!(
        "{:>8} {:>12} {:>14} {:>9}",
        "threads", "time", "files/s", "speed-up"
    );
    let mut base: Option<Duration> = None;
    for n in counts {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .build()
            .map_err(|e| e.to_string())?;
        let mut times = Vec::with_capacity(runs);
        let mut files = 0;
        for _ in 0..runs {
            let start = Instant::now();
            let size = pool
                .install(|| folder_size_here(lister.as_ref(), dir, &never))
                .map_err(|e| e.to_string())?;
            times.push(start.elapsed());
            files = size.files;
        }
        let t = median(times);
        let base = *base.get_or_insert(t);
        println!(
            "{:>8} {:>9.1} ms {:>14.0} {:>8.2}x",
            n,
            t.as_secs_f64() * 1e3,
            files as f64 / t.as_secs_f64().max(1e-9),
            base.as_secs_f64() / t.as_secs_f64().max(1e-9)
        );
    }
    println!("\n(medians; warm cache)");
    Ok(())
}

/// How long to wait for a watcher event before calling the run failed.
const WATCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Quiet time after deleting a probe: the deletion's own events must not be
/// taken for the next run's.
const WATCH_SETTLE: Duration = Duration::from_millis(200);

/// What the app does when a folder changes, timed: a file appears, the
/// watcher reports it, and a re-list (the default lister) shows it. The app
/// waits `DEBOUNCE` (150 ms) after the event before re-listing, so changes
/// that come in bursts cost one re-list; that wait is not included here.
fn watch(dir: &Path, runs: usize) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("not a folder: {}", dir.display()));
    }
    let lister = default_lister();
    let watcher = watch_folder(dir.to_path_buf(), || {}).map_err(|e| e.to_string())?;
    match watcher.events().recv_timeout(WATCH_TIMEOUT) {
        Ok(WatchEvent::Started) => {}
        Ok(WatchEvent::Stopped(e)) => return Err(format!("cannot watch: {e}")),
        Ok(other) => return Err(format!("unexpected first event {other:?}")),
        Err(_) => return Err("the watcher did not start".into()),
    }
    let entries = count(lister.as_ref(), dir, None)?.0;
    println!(
        "folder: {}   entries: {entries}   lister: {}   runs: {runs}\n",
        dir.display(),
        lister.name()
    );
    let (mut events, mut relists, mut totals) = (Vec::new(), Vec::new(), Vec::new());
    for run in 0..runs {
        let name = format!("crowbar-watch-probe-{}-{run}.tmp", std::process::id());
        let probe = dir.join(&name);
        let start = Instant::now();
        std::fs::write(&probe, b"").map_err(|e| format!("{}: {e}", probe.display()))?;
        let result = wait_and_relist(&watcher, lister.as_ref(), dir, &name, start);
        // Always clean up, then wait for the folder to be quiet again.
        let removed = std::fs::remove_file(&probe);
        settle(&watcher);
        let (event, listed) = result?;
        removed.map_err(|e| format!("{}: {e}", probe.display()))?;
        events.push(event);
        relists.push(listed - event);
        totals.push(listed);
    }
    println!("{:<34} {:>10} {:>10}", "", "median", "max");
    for (label, v) in [
        ("file created -> watcher event", events),
        ("event -> re-list done", relists),
        ("file created -> listed", totals),
    ] {
        let max = v.iter().max().copied().unwrap_or_default();
        println!(
            "{label:<34} {:>7.2} ms {:>7.2} ms",
            median(v).as_secs_f64() * 1e3,
            max.as_secs_f64() * 1e3
        );
    }
    println!("\n(the app adds its 150 ms debounce between the event and the re-list)");
    Ok(())
}

/// Waits for the change event, then re-lists and checks `name` is there.
/// Returns the times from `start` to the event and to the end of the re-list.
fn wait_and_relist(
    watcher: &crowbar_fs_engine::Watcher,
    lister: &dyn Lister,
    dir: &Path,
    name: &str,
    start: Instant,
) -> Result<(Duration, Duration), String> {
    match watcher.events().recv_timeout(WATCH_TIMEOUT) {
        Ok(WatchEvent::Changed(_)) => {}
        Ok(WatchEvent::Stopped(e)) => return Err(format!("watching stopped: {e}")),
        Ok(other) => return Err(format!("unexpected event {other:?}")),
        Err(_) => return Err(format!("no event within {WATCH_TIMEOUT:?}")),
    }
    let event = start.elapsed();
    let (_, found) = count(lister, dir, Some(name))?;
    let listed = start.elapsed();
    if !found {
        return Err(format!("the re-list did not show {name}"));
    }
    Ok((event, listed))
}

/// Drains events until none has come for `WATCH_SETTLE`.
fn settle(watcher: &crowbar_fs_engine::Watcher) {
    loop {
        watcher.rearm();
        if watcher.events().recv_timeout(WATCH_SETTLE).is_err() {
            return;
        }
    }
}

/// Lists `dir`: how many entries, and whether one is called `name`.
fn count(lister: &dyn Lister, dir: &Path, name: Option<&str>) -> Result<(usize, bool), String> {
    let mut entries = 0;
    let mut found = false;
    lister
        .list(dir, &mut |batch| {
            entries += batch.len();
            if let Some(name) = name {
                found |= batch.iter().any(|e| e.name == *name);
            }
            ControlFlow::Continue(())
        })
        .map_err(|e| format!("{}: {e}", lister.name()))?;
    Ok((entries, found))
}

/// Buffer sizes `--index` compares for `FSCTL_ENUM_USN_DATA`.
const INDEX_BUFFERS: [usize; 3] = [64 << 10, 256 << 10, 1 << 20];

/// Reads each drive's MFT with each buffer size (`runs` times, median), then
/// reports what the index holds, its memory, how long building every path
/// takes, and whether a sample of paths exists on disk.
fn index(drives: &[String], runs: usize) -> Result<(), String> {
    if drives.is_empty() {
        return Err("no fixed NTFS drives found".into());
    }
    for drive in drives {
        let root = if drive.ends_with('\\') {
            drive.clone()
        } else {
            format!("{drive}\\")
        };
        println!("drive: {root}   runs per buffer: {runs}\n");
        println!("{:>8} {:>11}", "buffer", "read time");
        let mut last = None;
        for buffer in INDEX_BUFFERS {
            let mut times = Vec::with_capacity(runs);
            for _ in 0..runs {
                let start = Instant::now();
                let ix = crowbar_index::read_volume(&root, buffer).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        format!("{root}: {e}\nReading the MFT needs an administrator terminal.")
                    } else {
                        format!("{root}: {e}")
                    }
                })?;
                times.push(start.elapsed());
                last = Some(ix);
            }
            println!(
                "{:>5} KB {:>8.0} ms",
                buffer >> 10,
                median(times).as_secs_f64() * 1e3
            );
        }
        let Some(ix) = last else { continue };
        index_report(&ix);
    }
    Ok(())
}

/// Reads each drive's index, then times filling in every file's size and
/// folder total (`runs` times, median), and reports the root's total and the
/// biggest folders in the root.
fn sizes(drives: &[String], runs: usize) -> Result<(), String> {
    if drives.is_empty() {
        return Err("no fixed NTFS drives found".into());
    }
    for drive in drives {
        let root = if drive.ends_with('\\') {
            drive.clone()
        } else {
            format!("{drive}\\")
        };
        let mut ix = crowbar_index::read_volume(&root, crowbar_index::DEFAULT_BUFFER)
            .map_err(|e| format!("{root}: {e}"))?;
        let mut times = Vec::with_capacity(runs);
        let mut found = 0;
        for _ in 0..runs {
            let start = Instant::now();
            found = crowbar_index::fill_sizes(&mut ix).map_err(|e| format!("{root}: {e}"))?;
            times.push(start.elapsed());
        }
        let files = ix.file_references().len();
        let total = ix.size(ix.root_slot()).unwrap_or(0);
        println!(
            "{root}  {:>6.0} ms (median of {runs})  {found} of {files} files sized, {:.1} GB in all",
            median(times).as_secs_f64() * 1e3,
            total as f64 / 1e9,
        );
        let start = Instant::now();
        let mut top: Vec<_> = ix
            .child_folders(ix.root_slot())
            .into_iter()
            .map(|s| (ix.size(s).unwrap_or(0), s))
            .collect();
        let took = start.elapsed();
        top.sort_unstable_by(|a, b| b.cmp(a));
        println!(
            "  root's folders found in {:.1} ms; the biggest:",
            took.as_secs_f64() * 1e3
        );
        for (size, slot) in top.iter().take(5) {
            let name = String::from_utf8_lossy(ix.name(*slot).unwrap_or_default()).into_owned();
            println!("  {:>8.1} GB  {name}", *size as f64 / 1e9);
        }
        // One sizes answer = child_folders + the project badge pass.
        let (mut plain, mut marked) = (Vec::new(), Vec::new());
        let mut badges = 0;
        for _ in 0..9 {
            let t = Instant::now();
            let children = ix.child_folders(ix.root_slot());
            plain.push(t.elapsed());
            let t = Instant::now();
            badges = ix.marks_in(&children, crowbar_index::Badge::of_name).len();
            marked.push(t.elapsed());
        }
        println!(
            "  a sizes answer: subfolders {:.1} ms + project badges {:.1} ms ({badges} badged; median of 9)",
            median(plain).as_secs_f64() * 1e3,
            median(marked).as_secs_f64() * 1e3,
        );
    }
    Ok(())
}

fn index_report(ix: &crowbar_index::VolumeIndex) {
    let records = ix.len();
    let folders = ix.slots().filter(|&s| ix.is_dir(s)).count();
    let start = Instant::now();
    let mut orphans = 0;
    let mut path_bytes = 0;
    for slot in ix.slots() {
        match ix.path_wtf8(slot) {
            Some(p) => path_bytes += p.len(),
            None => orphans += 1,
        }
    }
    let all_paths = start.elapsed();
    let memory = ix.memory_bytes();
    println!(
        "\nrecords: {records} ({folders} folders, {} files), {orphans} without a path",
        records - folders
    );
    println!(
        "memory: {:.1} MB, {:.1} bytes per record",
        memory as f64 / 1e6,
        memory as f64 / records.max(1) as f64
    );
    for (part, bytes) in ix.memory() {
        println!(
            "  {part:<13} {:>7.1} MB {:>6.1} bytes per record",
            bytes as f64 / 1e6,
            bytes as f64 / records.max(1) as f64
        );
    }
    println!(
        "every path built once: {:.0} ms ({:.0} ns each, {:.1} MB of paths)",
        all_paths.as_secs_f64() * 1e3,
        all_paths.as_secs_f64() * 1e9 / records.max(1) as f64,
        path_bytes as f64 / 1e6
    );
    let step = (records / 1000).max(1);
    let (mut sampled, mut found) = (0, 0);
    for slot in ix.slots().step_by(step).take(1000) {
        if let Some(path) = ix.path(slot) {
            sampled += 1;
            // Metadata only: never opens the file, so cloud files stay online-only.
            found += usize::from(std::fs::symlink_metadata(&path).is_ok());
        }
    }
    let journal = ix.journal();
    println!("sample: {found} of {sampled} paths exist on disk");
    println!(
        "journal: id {:#x}, next USN {}\n",
        journal.id, journal.next_usn
    );
}

/// Reads the drive holding `dir`, follows its journal, then times a probe
/// file's create, rename and delete in `dir` until the index shows each one.
fn journal(dir: &Path, runs: usize) -> Result<(), String> {
    use crowbar_index::{file_reference, follow, FollowEvent};
    if !dir.is_dir() {
        return Err(format!("not a folder: {}", dir.display()));
    }
    let (abs, root) = drive_of(dir)?;
    let start = Instant::now();
    let ix = crowbar_index::read_volume_sized(&root).map_err(|e| format!("{root}: {e}"))?;
    if !ix.has_sizes() {
        return Err(format!("{root}: no sizes"));
    }
    println!(
        "folder: {}   drive {root}: {} records and sizes read in {:.1} s   runs: {runs}\n",
        abs.display(),
        ix.len(),
        start.elapsed().as_secs_f64()
    );
    let follower = follow(ix, || {}).map_err(|e| e.to_string())?;
    let read = || follower.read();
    // Waits until `done` holds, checking after every batch the follower applies.
    let wait = |since: Instant, done: &dyn Fn() -> bool| -> Result<Duration, String> {
        let deadline = since + WATCH_TIMEOUT;
        loop {
            if done() {
                return Ok(since.elapsed());
            }
            match follower.events().recv_deadline(deadline) {
                Ok(FollowEvent::Stopped(e)) => return Err(format!("following stopped: {e}")),
                Ok(_) => {}
                Err(_) => return Err(format!("not in the index within {WATCH_TIMEOUT:?}")),
            }
        }
    };
    let (mut creates, mut renames, mut deletes) = (Vec::new(), Vec::new(), Vec::new());
    let mut writes = Vec::new();
    const WRITTEN: usize = 1 << 20;
    for run in 0..runs {
        let name = format!("crowbar-journal-probe-{}-{run}.tmp", std::process::id());
        let renamed = format!(
            "crowbar-journal-probe-{}-{run}-renamed.tmp",
            std::process::id()
        );
        let (probe, moved) = (abs.join(&name), abs.join(&renamed));
        let t = Instant::now();
        std::fs::write(&probe, b"").map_err(|e| format!("{}: {e}", probe.display()))?;
        let frn = file_reference(&probe).map_err(|e| e.to_string())?;
        let result = (|| {
            creates.push(wait(t, &|| read().slot_of(frn).is_some())?);
            // The journal says the data changed; the follower asks for the size.
            let t = Instant::now();
            std::fs::write(&probe, vec![7u8; WRITTEN]).map_err(|e| e.to_string())?;
            writes.push(wait(t, &|| {
                let ix = read();
                ix.slot_of(frn).and_then(|s| ix.size(s)) == Some(WRITTEN as u64)
            })?);
            let t = Instant::now();
            std::fs::rename(&probe, &moved).map_err(|e| e.to_string())?;
            renames.push(wait(t, &|| {
                let ix = read();
                ix.slot_of(frn)
                    .and_then(|s| ix.name(s))
                    .is_some_and(|n| n == renamed.as_bytes())
            })?);
            let t = Instant::now();
            std::fs::remove_file(&moved).map_err(|e| e.to_string())?;
            deletes.push(wait(t, &|| read().slot_of(frn).is_none())?);
            Ok::<(), String>(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&probe);
            let _ = std::fs::remove_file(&moved);
        }
        result?;
    }
    // The first create also waits for the changes made while the drive was read.
    let first = creates.remove(0);
    println!(
        "first create, after catching up on changes made during the read: {:.2} ms\n",
        first.as_secs_f64() * 1e3
    );
    println!("{:<30} {:>10} {:>10}", "", "median", "max");
    for (label, v) in [
        ("create -> in the index (rest)", creates),
        ("write 1 MB -> size in index", writes),
        ("rename -> new name in index", renames),
        ("delete -> gone from index", deletes),
    ] {
        let max = v.iter().max().copied().unwrap_or_default();
        println!(
            "{label:<30} {:>7.2} ms {:>7.2} ms",
            median(v).as_secs_f64() * 1e3,
            max.as_secs_f64() * 1e3
        );
    }
    let ix = read();
    println!(
        "\nafterwards: {} records, {:.1} KB of old names waiting for compaction",
        ix.len(),
        ix.garbage_bytes() as f64 / 1e3
    );
    Ok(())
}

/// `dir` made absolute, and the root of the drive it is on (`C:\`).
fn drive_of(dir: &Path) -> Result<(PathBuf, String), String> {
    let abs = std::path::absolute(dir).map_err(|e| e.to_string())?;
    match abs.to_str().map(str::as_bytes) {
        Some([l, b':', ..]) if l.is_ascii_alphabetic() => {
            let root = format!("{}:\\", *l as char);
            Ok((abs, root))
        }
        _ => Err(format!("not on a drive letter: {}", abs.display())),
    }
}

/// What `--search` types: growing prefixes, a whole word, a pattern, two words.
const SEARCHES: [&str; 12] = [
    "e",
    "ex",
    "exp",
    "explorer",
    "notepad",
    "*.dll",
    "win 32",
    "zzqx",
    "size:>1gb",
    "type:image",
    "modified:<7d",
    "*.dll size:>10mb",
];
/// `text` as the app searches for it, filters taken out (days in UTC).
fn query(text: &str) -> crowbar_index::Query {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let clock = crowbar_index::filter::Clock {
        now,
        offset: &|_| 0,
    };
    let parsed = crowbar_index::filter::parse(text, &clock);
    crowbar_index::Query::parse(&parsed.words).with_filter(parsed.filter)
}

/// Results kept per search, as the app will ask for.
const SEARCH_LIMIT: usize = 10_000;

/// Reads the drive holding `dir`, then times each of `SEARCHES` over the whole
/// drive and below `dir`.
fn search(dir: &Path, runs: usize) -> Result<(), String> {
    use crowbar_index::{file_reference, search, Query};
    use std::sync::atomic::AtomicBool;
    if !dir.is_dir() {
        return Err(format!("not a folder: {}", dir.display()));
    }
    let (abs, root) = drive_of(dir)?;
    let ix = crowbar_index::read_volume_sized(&root).map_err(|e| format!("{root}: {e}"))?;
    let scope = file_reference(&abs)
        .ok()
        .and_then(|frn| ix.slot_of(frn))
        .ok_or_else(|| format!("{} is not in the index", abs.display()))?;
    let threads = rayon::current_num_threads();
    println!(
        "drive {root}: {} records   scope: {}   threads: {threads}   runs: {runs}, limit {SEARCH_LIMIT}\n",
        ix.len(),
        abs.display()
    );
    println!(
        "{:<16} {:>14} {:>10}   {:>14} {:>10}",
        "query", "drive matches", "time", "below matches", "time"
    );
    let never = AtomicBool::new(false);
    let time = |scope: &dyn Fn() -> Option<usize>| -> Result<(usize, f64), String> {
        let mut times = Vec::with_capacity(runs);
        let mut total = 0;
        for _ in 0..runs {
            let t = Instant::now();
            total = scope().ok_or("cancelled")?;
            times.push(t.elapsed());
        }
        Ok((total, median(times).as_secs_f64() * 1e3))
    };
    for text in SEARCHES {
        let q = query(text);
        let (ix, q, never) = (&ix, &q, &never);
        let run = |scope| move || search(ix, q, scope, SEARCH_LIMIT, never).map(|h| h.total);
        let (all, all_ms) = time(&run(None))?;
        let (below, below_ms) = time(&run(Some(scope)))?;
        println!("{text:<16} {all:>14} {all_ms:>7.1} ms   {below:>14} {below_ms:>7.1} ms");
    }
    println!("\n(left: whole drive; right: below the scope folder; medians)");
    let q = Query::parse("explorer");
    if let Some(hits) = search(&ix, &q, None, 5, &never) {
        println!("\ntop 5 for \"explorer\":");
        for hit in hits.hits {
            if let Some(path) = ix.path(hit.slot) {
                println!("  {}", path.display());
            }
        }
    }
    Ok(())
}

/// Files `--save` creates after saving, to time a restart's catch-up.
const CATCH_UP_FILES: usize = 1000;

/// Saves the index of the drive holding `dir` into `dir` and loads it back
/// (`runs` times each), checks the loaded index matches, then times what a
/// restart costs: load, plus catching up on files created since the save.
fn save_load(dir: &Path, runs: usize) -> Result<(), String> {
    use crowbar_index::{file_reference, follow, index_file, load, save, FollowEvent};
    if !dir.is_dir() {
        return Err(format!("not a folder: {}", dir.display()));
    }
    let (abs, root) = drive_of(dir)?;
    let start = Instant::now();
    let ix = crowbar_index::read_volume(&root, crowbar_index::DEFAULT_BUFFER)
        .map_err(|e| format!("{root}: {e}"))?;
    println!(
        "drive {root}: {} records read in {:.1} s, {:.1} MB in memory   runs: {runs}\n",
        ix.len(),
        start.elapsed().as_secs_f64(),
        ix.memory_bytes() as f64 / 1e6
    );
    let file = index_file(&abs, &root);
    let result = (|| {
        let (mut saves, mut loads, mut size) = (Vec::new(), Vec::new(), 0);
        let mut loaded = None;
        for _ in 0..runs {
            let t = Instant::now();
            size = save(&ix, &file).map_err(|e| e.to_string())?;
            saves.push(t.elapsed());
            let t = Instant::now();
            loaded = Some(load(&file).map_err(|e| e.to_string())?);
            loads.push(t.elapsed());
        }
        let loaded = loaded.ok_or("no runs")?;
        println!(
            "save: {:.0} ms, file {:.1} MB ({:.1} bytes per record)",
            median(saves).as_secs_f64() * 1e3,
            size as f64 / 1e6,
            size as f64 / ix.len().max(1) as f64
        );
        println!(
            "load: {:.0} ms, {:.1} MB in memory",
            median(loads).as_secs_f64() * 1e3,
            loaded.memory_bytes() as f64 / 1e6
        );
        // Saving compacts, but a fresh read has nothing to drop: same slots.
        let step = (ix.len() / 1000).max(1);
        let (mut sampled, mut same) = (0, 0);
        for (a, b) in ix.slots().zip(loaded.slots()).step_by(step).take(1000) {
            sampled += 1;
            same += usize::from(ix.path_wtf8(a) == loaded.path_wtf8(b));
        }
        let identical = loaded.len() == ix.len() && loaded.journal() == ix.journal();
        println!(
            "loaded index: same size and journal position: {identical}, \
             {same} of {sampled} sampled paths identical"
        );
        drop(loaded);

        // A restart: files appear after the save, then load and catch up.
        let probes = abs.join(format!("crowbar-catch-up-{}", std::process::id()));
        std::fs::create_dir_all(&probes).map_err(|e| e.to_string())?;
        let made = (|| {
            let mut frns = Vec::with_capacity(CATCH_UP_FILES);
            for i in 0..CATCH_UP_FILES {
                let path = probes.join(format!("new-{i:04}.tmp"));
                std::fs::write(&path, b"").map_err(|e| e.to_string())?;
                frns.push(file_reference(&path).map_err(|e| e.to_string())?);
            }
            let t = Instant::now();
            let loaded = load(&file).map_err(|e| e.to_string())?;
            let load_time = t.elapsed();
            let follower = follow(loaded, || {}).map_err(|e| e.to_string())?;
            let (changes, took) = loop {
                match follower.events().recv_timeout(Duration::from_secs(60)) {
                    Ok(FollowEvent::CaughtUp { changes, took }) => break (changes, took),
                    Ok(FollowEvent::Stopped(e)) => return Err(format!("following stopped: {e}")),
                    Ok(FollowEvent::Rebuilding(why)) => return Err(format!("rebuilt: {why}")),
                    Ok(_) => {}
                    Err(_) => return Err("did not catch up within 60 s".into()),
                }
            };
            let total = t.elapsed();
            let ix = follower.read();
            let found = frns.iter().filter(|&&f| ix.slot_of(f).is_some()).count();
            println!(
                "\nrestart after {CATCH_UP_FILES} new files: {:.0} ms in all = load {:.0} ms \
                 + catch-up {:.0} ms ({changes} records changed the index)",
                total.as_secs_f64() * 1e3,
                load_time.as_secs_f64() * 1e3,
                took.as_secs_f64() * 1e3
            );
            println!("new files in the index: {found} of {CATCH_UP_FILES}");
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&probes);
        made
    })();
    let _ = std::fs::remove_file(&file);
    result
}

/// At most this many images from the folder are measured.
#[cfg(windows)]
const THUMB_IMAGES: usize = 200;

#[cfg(windows)]
fn thumbs(folder: &Path, runs: usize) -> Result<(), String> {
    thumbs::run(folder, runs, THUMB_IMAGES)
}

#[cfg(windows)]
fn thumbs_cold(folder: &Path, runs: usize) -> Result<(), String> {
    thumbs::cold(folder, runs, THUMB_IMAGES)
}

#[cfg(not(windows))]
fn thumbs_cold(_folder: &Path, _runs: usize) -> Result<(), String> {
    Err("--thumbs-cold needs Windows (WIC)".into())
}

#[cfg(windows)]
fn thumbs_sources(folder: &Path) -> Result<(), String> {
    thumbs::sources(folder, 256)
}

#[cfg(not(windows))]
fn thumbs_sources(_folder: &Path) -> Result<(), String> {
    Err("--thumbs-sources needs Windows".into())
}

#[cfg(not(windows))]
fn thumbs(_folder: &Path, _runs: usize) -> Result<(), String> {
    Err("--thumbs needs Windows (WIC)".into())
}

#[cfg(windows)]
fn make_photos(rest: &[String]) -> Result<(), String> {
    let folder = rest.first().map(PathBuf::from).ok_or_else(usage)?;
    let count: usize = rest.get(1).and_then(|c| c.parse().ok()).ok_or_else(usage)?;
    thumbs::make_photos(&folder, count)
}

#[cfg(not(windows))]
fn make_photos(_rest: &[String]) -> Result<(), String> {
    Err("--make-fixture-photos needs Windows (WIC)".into())
}

fn make_fixture(rest: &[String]) -> Result<(), String> {
    let folder = rest.first().map(PathBuf::from).ok_or_else(usage)?;
    let count: usize = rest.get(1).and_then(|c| c.parse().ok()).ok_or_else(usage)?;
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    for i in 0..count {
        let name = folder.join(format!("file_{i:07}.dat"));
        std::fs::write(&name, b"").map_err(|e| format!("{}: {e}", name.display()))?;
    }
    println!("created {count} files in {}", folder.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn runs_are_checked() {
        assert_eq!(parse_runs(&args(&[]), 5), Ok(5));
        assert_eq!(parse_runs(&args(&["--runs", "21"]), 5), Ok(21));
        assert!(parse_runs(&args(&["--runs", "abc"]), 5).is_err());
        assert!(parse_runs(&args(&["--runs", "0"]), 5).is_err());
        assert!(parse_runs(&args(&["--runs"]), 5).is_err());
        assert!(parse_runs(&args(&["--rusn", "3"]), 5).is_err());
    }

    #[test]
    fn count_finds_a_listed_name() {
        let dir = std::env::temp_dir().join(format!("crowbar-bench-count-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("probe.tmp"), b"").expect("probe");
        std::fs::write(dir.join("other.tmp"), b"").expect("other");
        let lister = default_lister();
        let found = count(lister.as_ref(), &dir, Some("probe.tmp"));
        let missing = count(lister.as_ref(), &dir, Some("gone.tmp"));
        std::fs::remove_dir_all(&dir).expect("clean up");
        assert_eq!(found, Ok((2, true)));
        assert_eq!(missing, Ok((2, false)));
    }
}
