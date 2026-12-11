# Benchmarks

**Decision (1c, unchanged after the 1d re-run): `NtQueryDirectoryFile` with a 64 KB
buffer is the default lister.** `FindFirstFileExW` stays as the documented Win32
fallback and `std::fs::read_dir` as the portable baseline.

> **Correction (1d).** The 1c tables overstated how slow `std` is. The old
> `StdLister` called `DirEntry::file_name()` twice per entry, which allocates and
> converts the name twice. With that fixed, `std` ties the native backends on the
> 100k-empty-file fixture and is 1.1–1.35× slower on real Windows folders, not the
> 1.3–1.8× reported in 1c. The tables below are the corrected numbers; the 1c
> numbers are in git history (commit `6d36ed5`).

## Setup

| | |
|---|---|
| Date | 2026-12-11 |
| CPU | Intel Core i5-10400 (6 cores / 12 threads, 2.9 GHz) |
| RAM | 16 GB |
| OS | Windows 11, build 26200 |
| Disks | C: SSD (NTFS), E: HDD (NTFS, holds the fixture) |
| GPU | NVIDIA GeForce GTX 1660 SUPER, DirectX 12 (wgpu) |
| Display | 1920×1080 at 143 Hz, 132% scaling |
| Build | `cargo build --release` (thin LTO, codegen-units 1), rustc 1.100.1 |

All runs are warm-cache: the OS already had the folder metadata in memory, so these
numbers measure syscall and parsing cost, not the disk. Cold-cache runs need the
standby list flushed (admin, e.g. RAMMap) and are not measured yet.

## Listing one folder

`crowbar-bench <folder> --runs 21`, repeated 3 times per folder. Each cell is the
median of the three rounds' medians (63 listings per cell); the range is the lowest
and highest round median. **First batch** is the time until the first 512 entries
reach the caller, which is what the user sees. **Total** includes building every
`Entry`. The Nt backend uses `FileFullDirectoryInformation` (since 1d, for the
reparse tag; 1c used `FileDirectoryInformation`, 4 bytes less per record).

### `fixtures\100k`: 100,000 empty files

| Backend | First batch | Total | Range (total) | vs std |
|---|---:|---:|---:|---:|
| `std::fs::read_dir` | 0.37 ms | 41.16 ms | 41.1–41.5 | 1.00× |
| `FindFirstFileExW` | 0.43 ms | 43.40 ms | 43.0–43.5 | 0.95× |
| **`NtQueryDirectoryFile` 64 KB** | **0.41 ms** | **40.48 ms** | 40.4–40.7 | **1.02×** |
| `NtQueryDirectoryFile` 256 KB | 0.88 ms | 41.60 ms | 40.2–45.3 | 0.99× |
| `NtQueryDirectoryFile` 1 MB | 2.84 ms | 39.00 ms | 38.7–39.8 | 1.06× |

### `C:\Windows\System32`: 5,140 entries, mixed files and folders

| Backend | First batch | Total | Range (total) | vs std |
|---|---:|---:|---:|---:|
| `std::fs::read_dir` | 0.37 ms | 3.18 ms | 3.16–3.19 | 1.00× |
| `FindFirstFileExW` | 0.29 ms | 2.44 ms | 2.43–2.46 | 1.30× |
| **`NtQueryDirectoryFile` 64 KB** | **0.27 ms** | **2.35 ms** | 2.32–2.37 | **1.35×** |
| `NtQueryDirectoryFile` 256 KB | 0.28 ms | 2.33 ms | 2.32–2.38 | 1.36× |
| `NtQueryDirectoryFile` 1 MB | 0.42 ms | 2.61 ms | 2.59–2.65 | 1.22× |

### `C:\Windows\WinSxS`: 29,419 folders with long names

| Backend | First batch | Total | Range (total) | vs std |
|---|---:|---:|---:|---:|
| `std::fs::read_dir` | 4.52 ms | 53.29 ms | 52.6–53.9 | 1.00× |
| `FindFirstFileExW` | 6.68 ms | 48.36 ms | 47.3–49.7 | 1.10× |
| **`NtQueryDirectoryFile` 64 KB** | 6.59 ms | **49.20 ms** | 48.7–54.3 | **1.08×** |
| `NtQueryDirectoryFile` 256 KB | 6.51 ms | 46.67 ms | 46.0–46.8 | 1.14× |
| `NtQueryDirectoryFile` 1 MB | 6.48 ms | 46.83 ms | 46.0–47.1 | 1.14× |

### Why 64 KB is still the default

- **No native backend leads everywhere.** 1 MB leads on 100k files, 256 KB on System32
  and WinSxS. 64 KB is within 4% of the leader on 100k files and System32, and 5% on
  WinSxS. That is too close to call on warm-cache numbers, so the other reasons decide.
- **Early first rows.** On 100k files the first batch takes 0.41 ms with 64 KB,
  0.88 ms with 256 KB and 2.84 ms with 1 MB: the kernel fills the whole buffer
  before the call returns.
- **Same behaviour on network shares.** SMB servers cap a directory query at 64 KB.
- **Against `std`:** a tie on the synthetic fixture, 1.35× on System32 and 1.08× on
  WinSxS. The native backend also gives the reparse tag (junction vs OneDrive
  placeholder, see `Entry::link`) and room for later tuning.

256 KB is a reasonable alternative: it led on two of three folders and was within 7%
of the leader on the third, at the cost of a slower first batch on huge folders
(0.88 vs 0.41 ms, both well under a frame). Revisit with cold-cache numbers.

## Folder sizes (parallel walker, 1d)

`crowbar-bench --walk <folder> --runs N`: `folder_size` with the default lister on
rayon pools of 1, 2, 4, 8 and 12 threads, after one untimed warm-up walk. One rayon
task per subfolder; idle threads steal queued subfolders. Links are not followed.

### `C:\Program Files`: 265,151 files, 33,865 folders, 62.5 GB (`--runs 5`)

| Threads | Time | Files/s | Speed-up |
|---:|---:|---:|---:|
| 1 | 2,862 ms | 92,659 | 1.00× |
| 2 | 1,672 ms | 158,606 | 1.71× |
| 4 | 1,415 ms | 187,351 | 2.02× |
| 8 | 948 ms | 279,737 | 3.02× |
| 12 | 736 ms | 360,381 | 3.89× |

### `C:\Windows`: 219,096 files, 66,331 folders, 58.3 GB (`--runs 3`)

| Threads | Time | Files/s | Speed-up |
|---:|---:|---:|---:|
| 1 | 6,340 ms | 34,559 | 1.00× |
| 2 | 3,494 ms | 62,699 | 1.81× |
| 4 | 2,075 ms | 105,589 | 3.06× |
| 8 | 1,398 ms | 156,720 | 4.53× |
| 12 | 1,231 ms | 177,924 | 5.15× |

Notes:

- **The cost is per folder, not per file.** One thread spends about 85–95 µs per
  folder (open, query, close), so the tree with more folders is slower despite having
  fewer files. That is why the parallel walk pays off: the opens overlap.
- **12 threads on 6 cores still helps** (3.9–5.2× in total), because threads spend
  much of their time waiting in the kernel, not computing.
- Sizes are logical sizes with each hard link counted separately, as Explorer does;
  `C:\Windows` looks bigger than it is on disk because WinSxS hard-links many files.
- No folder was unreadable in either tree on this machine.

## Scrolling the details view (2e)

**Goal met: frame time p99 is 2.4–2.7 ms against a 7 ms budget (144 Hz)**, scrolling
100,000 rows in the worst case.

`crowbar <folder> --scroll-bench --no-vsync` waits until the folder is listed and
sorted, warms up for 30 frames, then scrolls from the first row to the last **one
full page per frame** (23 rows in the fixed 1280×800 window). Every visible row is
new in every frame, so nothing is reused from the frame before: no cached text
layout, no cached date strings. Real scrolling moves a few rows per frame and is
cheaper. Two numbers per frame:

- **frame**: eframe's `cpu_usage`, the whole frame on the CPU: our UI code, egui
  tessellation and wgpu rendering and submit, minus the vsync wait.
- **app**: our own `logic` + `ui` only (polling channels, building the visible rows).

### `fixtures\100k`: 100,000 rows, vsync off, 6 runs of 4,349 frames

| | p50 | p95 | p99 | max |
|---|---|---|---|---|
| frame | 1.66–1.69 ms | 1.98–2.30 ms | **2.38–2.70 ms** | 6.85–7.97 ms |
| app | 0.74–0.75 ms | 0.88–1.09 ms | 1.16–1.28 ms | 5.90–6.83 ms |

Each run took 9.6–10.0 s, about 2.2 ms per frame of wall time (≈450 frames/s).

### Other runs (1 run each)

| Run | frame p50 | frame p99 | frame max | app p99 |
|---|---|---|---|---|
| `C:\Windows\System32` (5,140 rows, 225 frames), vsync off | 1.99 ms | 2.90 ms | 3.65 ms | 1.51 ms |
| `fixtures\100k`, **vsync on** | 1.90 ms | 3.63 ms | 10.94 ms | 1.54 ms |

With vsync on, the run took 30.3 s for 4,349 frames, 6.97 ms per frame: the display's
143 Hz paces it and no frame was dropped for lack of CPU time. Frame times are a little
higher with vsync on (p99 3.6 vs 2.4 ms), likely because the CPU idles between frames
and clocks down.

### Notes

- **Our code is under half of each frame.** App p50 is 0.75 ms of a 1.7 ms frame; the
  rest is egui tessellation and wgpu. There is no need to optimize the row building yet.
- **System32 costs more per frame than the fixture** (p99 2.9 vs 2.4 ms) because its
  rows have different names, types and sizes in every row, so more distinct glyph runs.
- **The slow frame at row ≈57,400 was an egui focus cache, now fixed.** Before the
  fix, every 100k run had one slow frame at frame 2,494 (about 6 ms in our code) and a
  smaller one at frame 1,248 (3–5 ms). The max values in the table above come from it.
  - **Cause.** The table used `Sense::click()`, which is `CLICK | FOCUSABLE`. egui
    records the Id of every focusable widget in `Focus::focus_widgets_cache` (in
    `egui::memory`). Only arrow-key focus moves (`find_widget_in_direction`) prune
    that cache, so it is never pruned here. Each table cell is its own focusable
    widget, so the cache grew by 4 entries per row ever drawn: 388,000 entries
    (458,752 slots, about 11 MB) after one pass over 100k rows, never freed.
  - **Evidence.** A patched copy of egui printed the cache size every frame. It
    resized from 114,688 to 229,376 slots at row 28,635 (frame 1,248) and from
    229,376 to 458,752 at row 57,293 (frame 2,494). Rehashing a few hundred thousand
    entries is the slow frame.
  - **Fix.** The table now uses `Sense::CLICK`: clicks without focus. Keyboard
    selection is our own (`selection_keys`), so nothing used egui focus on rows. The
    cache now stays at 11 entries for the whole run. Side effects: Tab no longer
    stops on every table cell, and cells get no AccessKit node.
  - **Before / after**, `fixtures\100k`, 4 alternating runs each. These are app
    times (logic + ui) at the two frames:

    | | frame 1,248 | frame 2,494 | app p99 |
    |---|---|---|---|
    | before | 3.37–5.14 ms | 5.84–6.20 ms | 1.52–1.76 ms |
    | after | 0.63–0.75 ms | 0.63–0.81 ms | 1.31–1.82 ms |

    p99 does not change beyond run-to-run noise. The max is now set by noise on a
    busy machine: different frames in every run, 2.7 ms in the quietest run.
  - **Rule for later widgets:** use `Sense::CLICK`, not `Sense::click()`, for
    anything drawn once per row or item. The same applies to the copy queue and
    search results.

## Open questions

- **First batch on big real folders.** `std` delivers its first 512 entries 2 ms
  sooner on WinSxS (4.5 vs 6.5 ms), consistently, because it does not ask for a large
  first fetch. A small first query followed by 64 KB ones could give both.
- **Walker per-folder cost.** Each folder allocates a fresh 64 KB buffer and opens a
  handle. A per-thread reused buffer is an easy experiment; the open is probably the
  bigger share (antivirus filters see every open).
- **Cold cache** and **network drives** are not measured yet. Listing on a network
  share also needs a timeout (CLAUDE.md), which cancellation alone does not give: a
  syscall already waiting is not interrupted.

## Reproduce

```powershell
cargo build --release -p crowbar-bench
cargo run --release -p crowbar-bench -- --make-fixture fixtures\100k 100000
cargo run --release -p crowbar-bench -- fixtures\100k --runs 21
cargo run --release -p crowbar-bench -- C:\Windows\System32 --runs 21
cargo run --release -p crowbar-bench -- --walk "C:\Program Files" --runs 5
cargo run --release -p crowbar-app -- fixtures\100k --scroll-bench --no-vsync
cargo run --release -p crowbar-app -- C:\Windows\System32 --scroll-bench --no-vsync
```

In the app, F12 shows the same two numbers for the last 300 frames drawn.
