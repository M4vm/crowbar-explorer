# Listing benchmarks (Phase 1c)

**Decision: `NtQueryDirectoryFile` with a 64 KB buffer is the default backend.**
`FindFirstFileExW` stays as the fallback; `std::fs::read_dir` stays as the portable
baseline. Both Windows backends are 1.2–1.8× faster than `std`; between the two the
margin is small (3–9%), but 64 KB won every round on every folder.

## Setup

| | |
|---|---|
| Date | 2026-12-11 |
| CPU | Intel Core i5-10400 (6 cores, 2.9 GHz) |
| RAM | 16 GB |
| OS | Windows 11, build 26200 |
| Disks | C: SSD (NTFS), E: HDD (NTFS, holds the fixture) |
| Build | `cargo build --release` (thin LTO, codegen-units 1), rustc 1.100.1 |
| Command | `crowbar-bench <folder> --runs 21`, repeated 3 times per folder |

Each cell is the median of the three rounds' medians (63 listings per cell); the range
is the lowest and highest round median. **First batch** is the time until the first
512 entries reach the caller, which is what the user sees. **Total** is the whole
listing, including building every `Entry`.

All runs are warm-cache: the OS already had the folder's metadata in memory, so these
numbers measure syscall and parsing cost, not the disk. Cold-cache runs need the
standby list flushed (admin, e.g. RAMMap) and are not measured yet.

## Results

### `fixtures\100k`: 100,000 empty files

Made with `crowbar-bench --make-fixture fixtures\100k 100000`.

| Backend | First batch | Total | Range (total) | vs std |
|---|---:|---:|---:|---:|
| `std::fs::read_dir` | 0.44 ms | 59.25 ms | 59.2–59.9 | 1.00× |
| `FindFirstFileExW` | 0.46 ms | 48.85 ms | 47.4–49.2 | 1.21× |
| **`NtQueryDirectoryFile` 64 KB** | **0.46 ms** | **44.56 ms** | 44.0–45.0 | **1.33×** |
| `NtQueryDirectoryFile` 256 KB | 1.07 ms | 43.15 ms | 41.9–48.0 | 1.37× |
| `NtQueryDirectoryFile` 1 MB | 3.33 ms | 42.69 ms | 41.9–43.2 | 1.39× |

### `C:\Windows\System32`: 5,140 entries, mixed files and folders

| Backend | First batch | Total | Range (total) | vs std |
|---|---:|---:|---:|---:|
| `std::fs::read_dir` | 0.46 ms | 4.31 ms | 3.9–4.4 | 1.00× |
| `FindFirstFileExW` | 0.33 ms | 2.58 ms | 2.6–3.3 | 1.67× |
| **`NtQueryDirectoryFile` 64 KB** | **0.30 ms** | **2.43 ms** | 2.2–2.4 | **1.77×** |
| `NtQueryDirectoryFile` 256 KB | 0.33 ms | 2.49 ms | 2.4–2.7 | 1.73× |
| `NtQueryDirectoryFile` 1 MB | 0.54 ms | 2.95 ms | 2.7–3.2 | 1.46× |

### `C:\Windows\WinSxS`: 29,419 folders with long names (extra)

| Backend | First batch | Total | Range (total) | vs std |
|---|---:|---:|---:|---:|
| `std::fs::read_dir` | 5.23 ms | 72.92 ms | 72.5–73.4 | 1.00× |
| `FindFirstFileExW` | 7.47 ms | 53.75 ms | 52.5–55.3 | 1.36× |
| **`NtQueryDirectoryFile` 64 KB** | 7.33 ms | **51.88 ms** | 51.4–54.7 | **1.41×** |
| `NtQueryDirectoryFile` 256 KB | 7.70 ms | 52.33 ms | 50.6–55.4 | 1.39× |
| `NtQueryDirectoryFile` 1 MB | 7.67 ms | 52.88 ms | 50.9–54.6 | 1.38× |

## Why 64 KB

- **Best total on System32 and WinSxS, within 4% of the best on 100k files.** It
  beats `FindFirstFileExW` in every round: by 9% on 100k files, 6% on System32 and
  3.5% on WinSxS (that last one is inside the noise). Its spread between rounds is
  the tightest of the Windows backends on 100k files and System32.
- **First rows arrive as early as with any backend** (0.3–0.5 ms). The kernel fills
  the whole buffer before the call returns, so bigger buffers delay the first batch:
  1 MB takes 3.3 ms on 100k files, 7× longer, to save 4% of the total. For a UI that
  streams rows in, that is the wrong trade.
- **Same behaviour on network shares.** SMB servers cap a directory query at 64 KB,
  so a larger buffer would not help there anyway.
- 256 KB is no better: its 100k total is close to 64 KB but its spread is the widest
  (41.9–48.0 ms), and its first batch is twice as slow.

Why keep `FindFirstFileExW`: it is the documented Win32 path and works on every
filesystem driver and redirector. `NtQueryDirectoryFile` is a native API; if a driver
ever rejects `FileDirectoryInformation`, listing should fall back to it. That fallback
is not implemented yet.

## Open questions

- **WinSxS first batch.** `std` delivers its first 512 entries about 2 ms earlier
  than every Windows backend (5.2 vs 7.3–7.7 ms), consistently. `std` does not ask
  for a large fetch, so its first syscall returns sooner. Worth a look in 1d: a small
  first query followed by large ones could give both early rows and a fast total.
- **Cold cache** and **network drives** are not measured yet.
- The fixture holds empty files with short names; real folders have longer names and
  fewer entries per buffer (see WinSxS).

## Reproduce

```powershell
cargo build --release -p crowbar-bench
cargo run --release -p crowbar-bench -- --make-fixture fixtures\100k 100000
cargo run --release -p crowbar-bench -- fixtures\100k --runs 21
cargo run --release -p crowbar-bench -- C:\Windows\System32 --runs 21
```
