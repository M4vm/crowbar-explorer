//! Listing benchmark.
//!
//! Usage:
//!   crowbar-bench <folder> [--runs N]           compare every backend on <folder>
//!   crowbar-bench --make-fixture <folder> <N>   create N empty files to test with
//!
//! Reports time to first batch (what the user feels) and total time, per backend.
//! Run each folder twice: the first pass is "cold-ish", later ones hit the OS cache.

use crowbar_fs_engine::{listers, Lister};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("--make-fixture") => make_fixture(&args[1..]),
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
    "usage:\n  crowbar-bench <folder> [--runs N]\n  crowbar-bench --make-fixture <folder> <count>"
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
