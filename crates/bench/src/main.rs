//! Listing and folder-size benchmarks.
//!
//! Usage:
//!   crowbar-bench <folder> [--runs N]           compare every backend on <folder>
//!   crowbar-bench --walk <folder> [--runs N]    folder_size on 1, 2, 4, 8, all threads
//!   crowbar-bench --make-fixture <folder> <N>   create N empty files to test with
//!
//! Reports time to first batch (what the user feels) and total time, per backend.
//! Run each folder twice: the first pass is "cold-ish", later ones hit the OS cache.

use crowbar_fs_engine::{default_lister, folder_size, listers, ControlFlow, Lister};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("--make-fixture") => make_fixture(&args[1..]),
        Some("--walk") => match args.get(1) {
            Some(folder) => walk(Path::new(folder), parse_runs(&args[2..]).unwrap_or(3)),
            None => Err(usage()),
        },
        Some(folder) if !folder.starts_with("--") => {
            let runs = parse_runs(&args[1..]).unwrap_or(5);
            run(Path::new(folder), runs)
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
     crowbar-bench --make-fixture <folder> <count>"
        .into()
}

fn parse_runs(rest: &[String]) -> Option<usize> {
    let i = rest.iter().position(|a| a == "--runs")?;
    rest.get(i + 1)?.parse().ok()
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

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

fn run(dir: &Path, runs: usize) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("not a folder: {}", dir.display()));
    }
    let runs = runs.max(1);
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

/// Times `folder_size` on thread pools of growing size. One untimed warm-up walk
/// first, so every pool sees the same (warm) cache.
fn walk(dir: &Path, runs: usize) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("not a folder: {}", dir.display()));
    }
    let runs = runs.max(1);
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
                .install(|| folder_size(lister.as_ref(), dir, &never))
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
