//! `--local-index`: the Linux index of this computer's disks, built, saved,
//! loaded, looked over for changes and searched. Everything is written to the
//! work folder. The disk's cache cannot be emptied without root, so the first
//! build is as cold as it happens to be and the others are warm.

use crowbar_index::local::{LocalEngine, Miss, Options};
use crowbar_index::proto::VolumeState;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const QUERIES: [&str; 14] = [
    "e",
    "readme",
    "*.rs",
    "main py",
    "libc.so",
    "crwexp",
    "zzqxj",
    "report 2024 final",
    "size:>100mb",
    "type:image",
    "modified:<7d",
    "type:folder size:>1gb",
    "*.rs modified:<7d",
    "readme size:<10kb",
];
/// Searches of each query.
const SEARCHES: usize = 100;

pub fn run(work: &Path, runs: usize) -> Result<(), String> {
    let file = work.join("index.bench");
    let start = |what: &str| -> Result<LocalEngine, String> {
        let cpu = cpu_time();
        let t = Instant::now();
        let options = Options::everything(Some(file.clone()));
        let engine = LocalEngine::start(options, || {}).map_err(|e| e.to_string())?;
        let none = AtomicBool::new(false);
        let mut first = None;
        loop {
            if first.is_none()
                && engine.search(&crowbar_index::Query::parse("zzqxj"), None, 1, &none)
                    != Err(Miss::NotReady)
            {
                first = Some(t.elapsed());
            }
            let status = engine.status().remove(0);
            if status.state == VolumeState::Ready {
                println!(
                    "{what:<22} answers after {:>6.2} s, up to date after {:>6.2} s, \
                     {:.2} s of CPU, {} items, {:.0} MB of index, {} MB resident",
                    first.unwrap_or_default().as_secs_f64(),
                    t.elapsed().as_secs_f64(),
                    (cpu_time() - cpu).as_secs_f64(),
                    status.records,
                    status.memory as f64 / 1e6,
                    resident_mb(),
                );
                return Ok(engine);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    for run in 0..runs {
        crowbar_index::local::forget(&file).map_err(|e| e.to_string())?;
        drop(start(&format!("build {}", run + 1))?);
    }
    let size = std::fs::metadata(&file).map_err(|e| e.to_string())?.len();
    println!("{:<22} {:.1} MB", "saved file", size as f64 / 1e6);
    for run in 0..runs {
        drop(start(&format!("load and rescan {}", run + 1))?);
    }
    let engine = start("load, then search")?;
    println!(
        "\n{:<20} {:>9} {:>9} {:>9} {:>9}",
        "query", "matches", "p50 ms", "p99 ms", "worst ms"
    );
    let mut scopes = vec![(None, "")];
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    scopes.push((home.as_deref(), " (home)"));
    for (scope, place) in scopes {
        for query in QUERIES {
            let mut times = Vec::new();
            let mut total = 0;
            for _ in 0..SEARCHES {
                let t = Instant::now();
                let found = engine
                    .search(&crate::query(query), scope, 10_000, &AtomicBool::new(false))
                    .map_err(|e| format!("{e:?}"))?;
                times.push(t.elapsed());
                total = found.map_or(0, |(total, _)| total);
            }
            times.sort();
            let ms = |at: usize| times[at].as_secs_f64() * 1e3;
            println!(
                "{:<20} {total:>9} {:>9.1} {:>9.1} {:>9.1}",
                format!("{query}{place}"),
                ms(SEARCHES / 2),
                ms(SEARCHES * 99 / 100 - 1),
                ms(SEARCHES - 1),
            );
        }
    }
    let idle = |what: &str| {
        let (cpu, t) = (cpu_time(), Instant::now());
        std::thread::sleep(Duration::from_secs(10));
        println!(
            "{what}, 10 s: {:.0} ms of CPU",
            (cpu_time() - cpu).as_secs_f64() * 1e4 / t.elapsed().as_secs_f64()
        );
    };
    println!();
    idle("following");
    if let Some(home) = &home {
        let t = Instant::now();
        let sizes = engine.folder_sizes(home).map_err(|e| format!("{e:?}"))?;
        println!(
            "folder sizes of home: {:.2} ms, {} folders",
            t.elapsed().as_secs_f64() * 1e3,
            sizes.folders.len()
        );
        idle("following, home looked at once");
    }
    let t = Instant::now();
    drop(engine);
    println!("stopped in {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
    crowbar_index::local::forget(&file).map_err(|e| e.to_string())
}

/// CPU time of this process so far, every thread together.
fn cpu_time() -> Duration {
    // utime and stime, the 14th and 15th field, in 1/100 s. The second one,
    // the name in parentheses, may hold spaces.
    let text = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let ticks: u64 = text
        .rsplit_once(')')
        .map(|(_, rest)| rest.split_whitespace().skip(11).take(2))
        .into_iter()
        .flatten()
        .filter_map(|f| f.parse::<u64>().ok())
        .sum();
    Duration::from_millis(ticks * 10)
}

fn resident_mb() -> u64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    text.lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|l| l.trim().trim_end_matches(" kB").parse::<u64>().ok())
        .map_or(0, |kb| kb / 1000)
}
