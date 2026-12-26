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

(Superseded where the index runs: folder sizes now come from it, see
"Folder sizes from the index (v1.1)". The walker is what a folder the index
does not cover would need.)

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

## File operations (Phase 3)

Copy, move, delete, rename and new folder run through the shell's
`IFileOperation` on a background thread, so the UI never waits for them; their
speed is the shell's. What Crowbar adds is measured here: how fast the list
follows a change, how fast the right-click menu opens, and what drag and drop
costs per frame.

### A change shows up in the list (3b)

**A new file is in the list about 0.15 s after it appears: 2.4 ms of that is
ours on a 5,000-entry folder, 39 ms on 100,000.** The rest is a deliberate
150 ms wait, so a burst of changes (a copy of many files) costs one re-list,
not one per file.

`crowbar-bench --watch <folder> --runs 21` creates a probe file, waits for the
watcher's event (`ReadDirectoryChangesW`), re-lists the folder with the default
lister and checks the probe is there, then deletes it and lets the folder
settle. Two runs per folder, medians and max of 21 each:

| folder | file created → event | event → re-list done | file created → listed |
|---|---|---|---|
| `fixtures\5k` (5,000 files) | 0.39–0.41 ms (max 0.5–5.0) | 2.04–2.06 ms (max 2.2) | 2.44–2.47 ms (max 2.7–7.1) |
| `fixtures\100k` (100,000 files) | 0.35–0.39 ms (max 0.5) | 38.3–38.9 ms (max 41–42) | 38.6–39.3 ms (max 42) |

In the app, after the event: the 150 ms debounce, then this re-list and a
sort, both on background threads. The old list stays on screen until the new
one is complete and sorted, then swaps in with the selection and scroll
position kept. The one 5 ms event was a single outlier in the first run.

### The right-click menu opens (3d)

**Later menus open in 46–117 ms; the first file menu after start takes about
0.6 s.** The menu is Windows' own (`IContextMenu`), so every shell extension
installed adds its items, and loading them is most of the time. The F12 overlay
shows the last menu's build time (from the click until the menu is ready to
show).

Measured on this machine, which has WinRAR, 7-Zip, Notepad++, VS Code, Defender,
Malwarebytes and more installed; release build:

| menu | time |
|---|---|
| first file menu, no warm-up | 1,019–1,038 ms |
| first file menu, with warm-up | 614 ms |
| first folder menu (with warm-up) | 245 ms |
| empty-space menu | 35 ms |
| any menu after that | 46–117 ms |

The warm-up builds and drops one file's, one folder's and the background's
menu on a background thread after the first listing, so the extensions' DLLs
are already loaded at the first right-click. What it cannot do is the
first-use work some extensions do on the thread that shows the menu.

### Drag and drop, per frame (3e)

**About 0.05 ms per frame with folders on screen; nothing measurable without.**
Each frame the visible folder rows go to the drop target, so it knows where a
drop would land. Scroll benchmark, the commit before 3e against 3e, 2 runs each:

| folder | p50 before → after | p99 before → after |
|---|---|---|
| `fixtures\100k` (files only) | 0.87 → 0.87 ms | 1.32–1.45 → 1.18–1.19 ms |
| `System32` (5,140 rows, many folders) | 1.15–1.18 → 1.21–1.25 ms | 1.45–1.53 → 1.62–1.77 ms |

The System32 runs are 225 frames each, so their p99 is noisy. Against the
7 ms budget, both are small.

## Index and search (Phase 4)

**Search across both drives (3.4M names) answers in about 20 ms; a one-letter
search in 65–90 ms. After a restart the index is ready in under a second.**
Reading a drive from scratch takes 5 s for C: and 2 s for E:, once.

The index holds each file's name, folder and attributes, read from the MFT
(`FSCTL_ENUM_USN_DATA`) and kept current from the USN journal. It held no
dates then (see "Search filters"); results get those afterwards (see the app numbers). Sizes came in
v1.1 ("Folder sizes from the index"). All
runs: release build, elevated. C: has 2.37M records (349k folders), E: 1.07M.

### Reading a drive (4a)

`crowbar-bench --index <drive>`, median of 3:

| drive | records | read | memory |
|---|---|---|---|
| C: (SSD) | 2,367,447 | 4.73–4.79 s | 126.7 MB (53.5 B per record) |
| E: (HDD) | 1,058,113 | 2.06–2.10 s | 53.9 MB |

4.5 s of C:'s read is inside `FSCTL_ENUM_USN_DATA` itself; parsing adds nothing
measurable and building the index 0.65 s. The buffer size (64 KB, 256 KB,
1 MB) makes no difference, so it is 64 KB. C:'s memory is the 24-byte nodes, the
record-number table (12.1 MB) and the names as WTF-8.

Memory went down twice during the phase:
- **No stored lower-case copy of the names (4d).** C: 210 → 133.5 MB. Folding
  each name while scanning costs about 4.5 ms per search instead.
- **Growing by small steps (4e).** The first change after loading doubled the
  node and name buffers (C: 134 → 248 MB). A settled index now grows by 1/32.

### Following changes (4b)

`crowbar-bench --journal <folder> --runs 21` times a probe file until the
index shows it, medians / max:

| | create | rename | delete |
|---|---|---|---|
| C: (`%TEMP%`) | 0.23 / 0.32 ms | 0.55 / 0.79 ms | 0.09 / 0.14 ms |
| E: (`fixtures\5k`) | 0.23 / 0.32 ms | 0.26 / 0.43 ms | 0.12 / 0.17 ms |

The first create after a read takes 38 ms on C: (16 ms on E:): it waits behind
the changes made during the 5 s read.

### Saving and loading (4c)

`crowbar-bench --save <folder>`, median of 3, after the 4d change:

| drive | file | load | restart with 1,000 new files |
|---|---|---|---|
| C: | 114.6 MB | 98 ms | 112 ms (load 88 + catch-up 24), 1,000 of 1,000 found |
| E: | 46.6 MB | 54 ms* | 66 ms* (load 50 + catch-up 16) |

\* Measured in 4c, before the lower-case copy was dropped (the file was then
67.4 MB), so the current numbers are lower.

The file is an rkyv archive, validated on load (the SYSTEM service reads it).
Saving is written to a temporary file and renamed; it runs off the search
path.

### Searching (4d)

`crowbar-bench --search <folder>`, inside the index, median of 5, 12 threads,
at most 10,000 results kept:

| search | C: whole drive | matches | E: whole drive |
|---|---|---|---|
| `explorer` | 11.6 ms | 1,395 | 4.5 ms |
| `notepad` | 11.8 ms | | |
| `win 32` (two words) | 14.5 ms | | |
| `ex` | 15.6 ms | | 6.8 ms |
| `e` | 30.1 ms | 1,644,219 | 14.5 ms |
| `*.dll` | 33.3 ms | 112,635 | 11.9 ms |
| no match | 11.6 ms | 0 | 4.6 ms |

Below a folder (`C:\Windows`, `E:\project`): 4.5–33.7 ms. A new keystroke
stops the previous search within one 32K-name chunk per thread.

### Through the helper (4e)

`crowbar-helper run --drives C:,E:` in an elevated console (the same code the
service runs) and `crowbar-helper search` from another process:

| | |
|---|---|
| first start, no saved index | E: ready 2.4 s, C: ready 5.7 s (in parallel) |
| same, as the installed service right after a reboot (cold) | C: 29.9 s, E: 74.3 s |
| restart, saved index | E: ready 0.1–0.5 s, C: ready 0.6–0.9 s (service restart: 0.6 s) |
| connect | 0.4–0.6 ms |
| `explorer`, both drives | 19.2 ms (1,433 matches) |
| `e`, both drives | 64.0 ms (2,412,085 matches, 10,000 sent) |
| `*.rs` below `crates` | 12.3 ms (49) |
| helper memory, C: + E: | 130.3 + 52.5 MB |

Against the in-index times (11.6 ms on C: plus 4.5 ms on E:), the rest is
merging the drives by rank, building the result paths and sending them in
256 KB frames.

### In the app (4f)

The app's own search code against the helper (`cargo test --release -p
crowbar-app searches_a_running_helper -- --ignored`), from the call until the
first rows arrive, then until sizes and dates are filled in. Three runs; the
first right after a restart of the PC (cold disk cache), then warm:

| search | results | first rows | first 512 dated, cold / warm | all dated, cold / warm |
|---|---|---|---|---|
| `notepad`, all drives | 333 | 21–24 ms | 444 / 24–26 ms | 444 / 24–26 ms |
| `e`, all drives | 10,000 of 2,413,238 | 76–86 ms | 606 / 91–99 ms | 31.9 s / 131–142 ms |
| `*.rs`, open folder | 25 | 11–15 ms | 11–15 ms | 11–15 ms |
| no match | 0 | 20–26 ms | | |

New results replace the shown ones once the search ends, or after 250 ms if it
is still running (the walker). Dates come from `GetFileAttributesExW`, 512
results at a time in rank order, so the rows on top are dated first. The cold
`e` run shows its cost on a hard disk: 10,000 metadata reads, most of them on
E:, took 32 s. Sorting by date or size waited for them; since protocol 6 only for folders,
links and what the index does not know ("More speed" below).

Without the helper or admin rights the app walks the open folder with the
parallel walker instead, at the folder-size speed above (1.2 s for the 285k
entries of `C:\Windows`, warm); All drives then asks for the index.

## Thumbnails (Phase 5)

**A folder seen before shows its first screen of thumbnails 55–140 ms after
Crowbar starts. New ones are made at 86 photos/s (12 MP) or 1,450
screenshots/s, and the grid scrolls with p99 frames of 3–7 ms.** Summary
(5g); the step sections below have the detail.

| | Result | Where |
|---|---|---|
| New thumbnails, 11 workers | 86/s for 12 MP photos, 1,450/s for screenshots; video 61 ms each (median), shell providers 3.7 ms | 5b, 5d |
| From the disk cache | 7,900–9,200/s (0.11–0.13 ms each) | 5c |
| First screen ready, cached | System32 grid 53–70 ms, photos 56–83 ms, screenshots 106–136 ms | 5e, 5g |
| First screen ready, empty cache | screenshots 183 ms, photos 675 ms (files in Windows' file cache) | 5e |
| Photos read cold from a hard disk | 25.6 s → 3.0 s: one reader per spinning disk, reading whole files | 5e |
| Grid scroll, frame p99 | System32 2.7–3.5 ms, screenshots 3.0–3.4 ms with atlas pages (5.0–6.6 ms before; goal: under 7 ms) | 5e, 5g, 5i |
| Details scroll with row thumbnails, frame p99 | System32 3.4–4.3 ms (1.8–2.7 ms with outline icons) | 5f |
| Video memory for thumbnails | 2.5 MB for 444 screenshot tiles at 96 px (BC7), 4.4 MB of atlas slots for 462; budget 256 MB | 5g, 5i |
| Disk cache | 41–49 KB per 256 px thumbnail; capped at 1 GB | 5c |

Process memory did not change with thumbnails: 530–540 MB private in
System32 or Screenshots, 660–730 MB with 100,000 rows, the same with the
thumbnail pool switched off (5g, `--scroll-bench` now prints it). Most of it
was not thumbnails, and it is now 150–170 MB: see "Process memory".

**Decision (5a): thumbnails are made on the CPU.** WIC decodes straight to
thumbnail size, and Intel's ISPC encoder makes the BC7 for the cache: "ultra
fast", redone at "very fast" when it falls below 38 dB. The GPU draws the
thumbnails and keeps them as BC7 textures (4× less video memory than RGBA). It
does not decode, scale or encode them:

- **Downscaling on the GPU loses to sending the pixels there.** A 12 MP decode is
  48 MB to upload: 9–11 ms of the GPU's 19–21 ms, against 30 ms for WIC's Fant
  scaler on the CPU. For JPEG there is nothing to downscale: WIC's decoder
  reduces by 1/8 while decoding. For screenshots the CPU is faster outright
  (0.8 vs 1.2 ms).
- **GPU BC7 does not work on our backend.** `block_compression`'s BC7 shader
  fails on DX12's FXC compiler (error X3511, after about 9 minutes of trying).
  DXC would need `dxcompiler.dll` shipped with the app. On Vulkan it compiles in
  12.5 s and encodes ultra fast in 0.32 ms per thumbnail, but 12 CPU threads
  already encode 7,400–10,300 per second (0.1 ms each).
- **Ultra fast alone is not good enough for text.** It is fine on photos
  (52.6 dB) but drops to 24 dB on some screenshots, where letters smear. Very
  fast keeps the worst case at 31.7 dB but is 13× slower. Redoing only the
  thumbnails under 38 dB costs 1.7 ms per thumbnail (median) on screenshots,
  and 800–1,160 thumbnails/s on 12 threads, which is still faster than decoding
  photos.

`crowbar-bench --thumbs <folder> --runs 2`. 256 px thumbnails (longest side;
smaller images keep their size). Warm file cache. PSNR is on RGB against the
uncompressed thumbnail; "worst" is the worst single image.

### Decode (5a)

| | 12 MP fixture, 80 images (60 JPEG, 20 PNG) | `Pictures\Screenshots`, 200 PNG |
|---|---|---|
| Full decode, 1 thread | 66.8 ms | 1.42 ms |
| WIC scaler to 256 px, 1 thread | 39.7 ms | 1.92 ms |
| Full decode + Fant, 12 threads | 53 images/s | 1,379 images/s |
| WIC scaler, 12 threads | **107 images/s** | **1,816 images/s** |
| Downscale a full decode, CPU (Fant) | 29.8 ms | 0.83 ms |
| Downscale a full decode, GPU (upload + box filter + read-back) | 20.7 ms (11.1 upload) | 1.21 ms |

The decoder reduced the 60 fixture JPEGs to 500×375 (1/8). It did not reduce
any PNG.

**Through `crowbar-thumbs` (5b)**: its worker pool and WIC decoder, with the
premultiply and EXIF orientation the app needs, at 90–92% of the bare WIC scaler
in the same run (`--runs 3`):

| | Fixture | Screenshots |
|---|---|---|
| WIC scaler, 12 threads | 95.3 images/s | 1,581 images/s |
| `crowbar-thumbs`, 11 workers (one core left for the UI) | **86.2 images/s** | **1,453 images/s** |

### BC7 (5a)

Per 256 px thumbnail. ISPC on the CPU; GPU on Vulkan (DX12 cannot compile it):

| Encoder | Fixture: 1 thread | 12 threads | PSNR mean | Screenshots: 1 thread | 12 threads | PSNR mean / worst |
|---|---|---|---|---|---|---|
| CPU ultra fast | 0.80 ms | 7,431/s | 52.6 dB | 0.79 ms | 8,974/s | 39.4 / 24.0 dB |
| CPU very fast | 11.1 ms | 525/s | 53.3 dB | 10.3 ms | 640/s | 44.6 / 31.7 dB |
| CPU fast | 18.9 ms | 310/s | 53.5 dB | 17.4 ms | 379/s | 44.8 / 31.7 dB |
| CPU basic | 48.4 ms | 138/s | 53.8 dB | 43.6 ms | 148/s | 45.7 / 33.7 dB |
| **CPU adaptive** (ultra fast, very fast under 38 dB) | | | | 1.68 ms (mean 5.3) | 1,161/s | 42.2 / 31.7 dB |
| GPU ultra fast, batches of 32 | 0.32 ms | | 52.0 dB | | | |
| GPU very fast, batches of 32 | 5.31 ms | | 52.8 dB | | | |

Adaptive redid 84 of 200 screenshots. On `Pictures\Roblox` (56 PNG game
screenshots) it redid 44 of 56: 9.3 ms per thumbnail, 809/s on 12 threads,
mean 38.3 dB, worst 32.6 dB. The BC7 encode can run after the thumbnail is on
screen (it is for the cache), so it does not delay the first picture.

### Disk cache (5c)

**A folder seen before gets its thumbnails at 7,900–9,200 per second (about
0.12 ms each), and making the cache costs what is on screen 0.5–5%.** BC7 for
the cache is encoded only when no picture waits to be decoded, so it never
slows down what is on screen.

`crowbar-bench --thumbs <folder> --runs 3`, 11 workers, 256 px, a new cache
in a temporary folder; best of 3 (cold runs each start from an empty cache):

| | Fixture, 80 photos | Screenshots, 200 PNG |
|---|---|---|
| No cache (`crowbar-thumbs`, same run) | 87.3 images/s | 1,489 images/s |
| Cold: all answered (on screen) | 86.9 images/s | 1,408 images/s |
| Cold: answered, BC7-encoded and stored | 86.8 images/s | 622 images/s |
| **Warm: all from the cache** | **7,921 images/s** (0.126 ms each) | **9,171 images/s** (0.109 ms each) |
| Cache size | 3.9 MB (49.2 KB each) | 8.3 MB (41.6 KB each) |
| Index reopened | 0.51 ms | 0.52 ms |

The first version encoded inline, after each answer: screenshots reached the
screen at 614/s instead of 1,489/s, because each 5 ms encode held up the next
decode. Encodes now wait in a queue of up to 256 pictures that workers take
only when idle; past 256 a worker encodes its own (memory stays under 64 MB).

### Sources: video and the shell (5d)

**Every picture and 15 of 16 videos in a real Downloads folder (473 files)
got a thumbnail; a video frame takes 61 ms (median).** The one video
without is audio-only. PDFs have none: no PDF thumbnail provider is
installed here, so Explorer shows only their icon too.

`crowbar-bench --thumbs-sources C:\Users\…\Downloads`, 256 px, one file at a
time through the app's decoder (WIC, then Media Foundation, then the shell):

| Source | Files | Thumbnails | Median | Slowest |
|---|---|---|---|---|
| Picture (WIC) | 133 | 133 (.png, .jpg, .webp, .gif, .avif, .ico) | 4.2 ms | 210 ms |
| Video (Media Foundation) | 16 | 15 (.mp4, .mkv, .mov) | 61 ms | 970 ms |
| Shell providers | 324 | 8 (.pdn, .ttf, one .mp3 with cover art) | 3.7 ms | 24 ms |

- Video: the frame 10% in. A seek lands on the key frame before it, so the
  reader decodes forward to 10% (at most 30 frames); the slowest file is
  the one decoding most frames.
- Shell providers run on 4 STA threads with a 5 s timeout. A file type
  whose provider times out is skipped for the rest of the session (tested
  with a provider that hangs, not seen on this PC).
- Network drives: at most 2 workers on network files at a time, 10 s
  timeout, and a share that times out is skipped. The other workers keep
  making local thumbnails (tested with a share that hangs).
- Online-only files are never read: they only get what Windows' own
  thumbnail cache has (`SIIGBF_INCACHEONLY`), and attributes are checked
  again just before any read. There are no online-only files on this PC, so
  this is tested by marking real files offline.
- Pictures through the cache pool are unchanged: screenshots 1,672 images/s
  without the cache, 1,619/s cold to screen, 9,345/s warm.

### Grid view (5e)

**The grid scrolls as smoothly as the details view (p99 2.9 ms against 1.9
ms on System32), and a folder seen before shows its first screen of
thumbnails 56–106 ms after Crowbar starts.**

`crowbar <folder> --scroll-bench --no-vsync [--grid]`, 1280 x 800 window,
large icons (96 pt, 8 tiles across). "Ready" is from start to listed,
sorted and, in the grid, every visible thumbnail drawn (or known to have
none); then it scrolls one page a frame, thumbnails streaming in:

| Folder | View | Ready after | Frame p50 | Frame p99 | App p99 |
|---|---|---|---|---|---|
| System32 (5,140 items) | details | 51 ms | 1.28 ms | 1.74–1.92 ms | 1.21 ms |
| System32 (5,140 items) | grid | 53 ms | 1.40 ms | 2.68–2.88 ms | 1.94 ms |
| Screenshots (461 PNG), empty cache | grid | 183 ms | | | |
| Screenshots (461 PNG), cached | grid | 106 ms | 3.08 ms | 6.62 ms | 5.65 ms |
| Fixture (80 × 12 MP JPEG), empty cache | grid | 675 ms | | | |
| Fixture (80 × 12 MP JPEG), cached | grid | 56 ms | | | |

- Textures: BC7 straight from the cache (64 KB at 256 px), RGBA for fresh
  decodes until they are cached; 256 MB budget, the longest unseen freed
  first, never one drawn this frame.
- The screenshots' p99 is the frames that upload a page of new thumbnails
  (12 frames: p99 is the slowest).
- **Hard disk, cold: 25.6 s → 3.0 s.** The fixture sits on a hard disk
  (E:, a 7200 rpm Toshiba DT01ACA100), and the first screen is 55
  thumbnails. Read cold, 11 workers reading 6 MB files at once made the disk
  seek between them: 25.6 s (median of 4). Now a disk that reports a seek
  penalty (`IOCTL_STORAGE_QUERY_PROPERTY`, asked once per drive, no admin)
  gets one reader at a time. That reader reads the whole file in 1 MB blocks
  (up to 64 MB), so Windows' file cache holds it. Then it hands the disk to
  the next file and decodes from memory: **3.0 s** (median of 5). With the
  files already in the file cache, "ready" is 0.95 s before and after
  (this setup: a fresh `LOCALAPPDATA` per run, so an empty thumbnail cache).
  Cold reads come from opening each photo unbuffered first, which makes
  Windows drop its cached copy. Runs right after a `cargo build` are left
  out: the build writes to the same disk.

  `crowbar-bench --thumbs-cold E:\crowbar-photos --runs 3`: the pool on all
  80 photos, file cache dropped before each run, no thumbnail cache. Median
  of 3:

  | Readers on the hard disk | All 80 answered | First answer | Read rate |
  |---|---|---|---|
  | 11 (no cap, before) | 26.0 s | 825 ms | 19 MB/s |
  | 3 (decode while reading) | 21.5 s | 347 ms | 23 MB/s |
  | 2 (decode while reading) | 18.2 s | 309 ms | 27 MB/s |
  | 1 (decode while reading) | 11.9 s | 67 ms | 42 MB/s |
  | 3, read whole then decode | 5.5 s | 112 ms | 90 MB/s |
  | 2, read whole then decode | 5.4 s | 79 ms | 92 MB/s |
  | **1, read whole then decode** | **4.4 s** | **86 ms** | **114 MB/s** |

  A cap alone helps only so much: one reader that also decodes keeps the
  disk idle for its ~90 ms of decoding per photo. Even two whole-file readers
  seek between their files. Files over 64 MB, or ones that cannot be read
  whole, keep the reader's place while they decode. Local SSDs are not
  capped and nothing is read twice there.

### Preview pane, type icons, row thumbnails (5f)

Details rows now show a 32 px thumbnail (a third cache size, 1/20 of the
budget) or the shell's icon for the file type (`SHGetFileInfoW` with
`SHGFI_USEFILEATTRIBUTES`: from the name alone, no disk access, one per type
and size). The preview pane (Alt+P) decodes at 512 or 1024 px and is not
cached.

`--scroll-bench --no-vsync`, 1280 x 800, System32 (5,140 items), 3 runs:

| View | | app p50 | app p99 | frame p99 |
|---|---|---|---|---|
| details | 5e (outline icons) | 0.83 ms | 1.1-1.5 ms | 1.8-2.7 ms |
| details | 5f | 1.12-1.18 ms | 2.1-2.7 ms | 3.4-4.3 ms |
| grid | 5f | 0.92-1.02 ms | 1.8 ms | 2.9-3.1 ms |

- The extra 0.3 ms in details is the thumbnail workers, not the UI: with the
  requests built but not submitted, details is back at 0.92 ms p50. Every
  scrolled frame brings ~23 new rows, and 11 workers try each file (WIC,
  then the shell's providers). System32 is mostly DLLs, which have none.
- So a type is no longer asked for once 8 files of it had no thumbnail and
  none had one. Each bench run is a new process scrolling for 0.6 s, so most
  of that run comes before the give-up: the table is the worst case.
- Still under the 7 ms goal with room to spare. Screenshots (461 PNG) in
  details: ready 89 ms, app p99 2.4 ms.

### Linux pictures (v1.7)

Off Windows, pictures are decoded by the `image` crate (`freedesktop.rs`): no
WIC, and no decoding a JPEG at 1/8 size. One thread, warm file cache, 256 px,
the decoder as the app uses it (premultiply, EXIF orientation), measured on
Windows (the code is the same):
`CROWBAR_PICTURES=<folder> cargo test -p crowbar-thumbs --release -- --ignored decode_speed --nocapture`.

| | Per picture (median) |
|---|---|
| Windows wallpapers, 3840×2400 JPEG (19) | 51–64 ms (median 56.3 ms) |
| WIC to 256 px, 12 MP fixture JPEGs (5a, above) | 39.7 ms |

About 1.8× WIC's time per megapixel, on worker threads only. A thumbnail the
desktop already made (`~/.cache/thumbnails`) is read instead whenever it is
current, and the app's own cache answers the second time either way.

## Folder sizes from the index (v1.1)

**Every folder's size, kept current, for 2.2 s of reading once.** The
index holds each file's size and each folder's total. Filling them in
takes 1.5 s on C: (2.0M files) and 0.66 s on E: (1.0M), once, right after
the drive is read. A 1 MB write reaches the index in under 1 ms. The app asks
for the open folder's subfolders once it is listed and every 2 s after: 3–4 ms
an answer for an ordinary folder.

### Where the sizes come from

`FSCTL_ENUM_USN_DATA` gives names, not sizes, so each file's size is read
from its MFT record: the unnamed `$DATA` attribute (named streams are not
counted, as in Explorer). Three ways compared,
`crowbar-bench --sizes <drive> --runs 3` (median; the index is read first,
so the MFT is in the file cache, as it is in the helper):

| | C: (SSD, 2.0M files) | E: (HDD, 1.0M files) |
|---|---|---|
| `$MFT` read raw from the volume, 4 MB blocks | 19.6 s | refused |
| `FSCTL_GET_NTFS_FILE_RECORD`, one thread | 5.8 s | 2.3 s |
| **the same, 8 threads (own volume handle each)** | **1.48 s** | **0.66 s** |

- **Raw reads lose.** C:'s `$MFT` is 3.1 GB (3.0M records, most in use).
  The SSD reads raw at 190 MB/s (buffered or unbuffered, 4 or 16 MB blocks:
  same), and raw reads skip the file cache the index read just filled.
- **E: refuses raw reads** (`ERROR_NOT_SUPPORTED` at any offset, from
  Python too): a third-party filter driver on that volume (an anti-cheat's;
  `fltmc instances -v E:`). Records through NTFS are allowed.
- NTFS returns the records with their fixups already undone. A file spread
  over several records names the one with its data in `$ATTRIBUTE_LIST`. If
  that list is not resident, or a record cannot be read, the file is opened
  by its ID for its size. Every file got a size on both drives.
- **They add up:** C: 434.0 GB against 440.8 GB used, E: 853.4 against
  856.5 GB. The rest is NTFS's own files (`$MFT`, the journal), free-space
  slack, and a file with hard links counted once.
- The ignored test `sizes_match_the_file_system` checks notepad.exe and
  explorer.exe against `std::fs::metadata`.

### Keeping them current

- A delete, a move, or a new size carries the difference up every folder to
  the root. A folder's total is one lookup.
- The journal says a file's data changed (overwrite, extend, truncate) but
  not its size. The follower opens the file by ID, for its attributes only
  (no data read, so a cloud file stays online-only), outside the index lock.
- `crowbar-bench --journal <folder> --runs 21`, median / max:

  | write 1 MB -> the file's size in the index | |
  |---|---|
  | C: (`%TEMP%`) | 0.78 / 1.03 ms |
  | E: (`E:\project`) | 0.66 / 1.01 ms |

- Saved with the index (format 3: each file's size; folder totals are added
  up again on load). A saved index from before is read again once.
- **Memory:** nodes went from 24 to 32 bytes. C: 126.7 → 145.8 MB.

### Asking

- Children of a folder: one parallel pass over the volume's nodes. 2.9 ms on
  C:, 1.8 ms on E: (`--sizes` prints it for the root).
- In the app, from asking to the answer compared and ready (`--scroll-bench
  --wait-sizes` prints it):

  | | in-process index | installed service |
  |---|---|---|
  | `C:\` | 3.2–3.8 ms | 8.0–9.1 ms |
  | `C:\Windows` | 3.6–4.0 ms | 8.0–8.9 ms |
  | `C:\Windows\WinSxS` (29,419 folders) | 29–41 ms | 45.6–47.0 ms |
  | `E:\` | | 3.1–6.5 ms |

  The service reads the drives again after an update from index format 2
  (C: 7.3 s, E: 3.2 s, once); search through it is unchanged (`explorer`
  19.6 ms).
- Each answer is compared with the last one on a background thread, so an
  unchanged answer (most of them) costs the UI thread nothing. Before that,
  updating WinSxS's 29,419 entries made one 7.4–7.7 ms frame every 2 s.

### Scrolling with the bars

`crowbar-app C:\Windows\WinSxS --scroll-bench --no-vsync [--wait-sizes]`,
same binary, alternating, 3 runs each (frame, eframe's cpu_usage):

| | p50 | p99 | slowest |
|---|---|---|---|
| no sizes | 1.30–1.31 ms | 2.02–2.31 ms | 3.6–4.5 ms |
| sizes and bars | 1.37–1.39 ms | 1.56–1.66 ms | 2.9–3.0 ms |

The bars cost 0.07 ms a frame at the median (one rectangle per row).

## The look (v1.1)

**Same speed with the nav pane, command bar and theme.** Release build,
`crowbar-app <folder> --scroll-bench --no-vsync`, this machine (dark mode,
Windows' blue accent):

| | ready after start, C:\Windows | WinSxS scroll p50 | p99 |
|---|---|---|---|
| before (folder sizes, `main`) | 44–49 ms | 1.37–1.42 ms | 1.80–1.92 ms |
| + theme and accent | 45–48 ms | 1.37–1.42 ms | 1.80–1.92 ms |
| + nav pane | 47–50 ms | 1.46–1.52 ms | 1.93–2.06 ms |
| + command bar | 46–49 ms | 1.44–1.48 ms | 1.85–2.31 ms |
| + Recent changes, through the service | 44–50 ms | 1.48 ms | 1.97 ms |

- **Accent colour:** WinRT's `UISettings` takes 5.5–5.8 ms to start in a
  fresh process, so it is read on its own thread from the first line of
  `main`, while the window is made; the first frame waits for it at most
  200 ms and has never had to. Changes arrive through `ColorValuesChanged`.
- **Nav pane:** known folders and drives are read on a thread; drive space
  every 30 s, the drive list every 3 s; network drives get 2 s each, then
  are left behind. The pane costs about 0.08 ms a frame at the median.
- **Recent changes:** the index notes each file closed after a write,
  create or rename (last 256 per drive, in memory: empty after the service
  restarts). `crowbar-helper recent --limit 8` answers in 0.08–0.10 ms over
  the pipe; the app asks every 5 s.

## Material icons and project folders (v1.1)

**No measurable cost on screen; 3.0 ms more per sizes answer on C:.**

Icons: Material Icon Theme 5.41.0, 903 SVGs (676 KB) built into the exe,
drawn with resvg on their own thread, once per icon and size.
`cargo test --release -p crowbar-app material_timing -- --ignored --nocapture`:

| | |
|---|---|
| name table (8,016 names), once, on the icon thread | 1.48 ms |
| picking a row's icon (`look_of`), each frame | 128 ns |
| drawing an icon: 16 / 32 / 48 / 256 px | 38 / 46 / 57 / 319 µs |

Same binary, `C:\Windows\System32 --scroll-bench --no-vsync`, 3 runs each
(the index loading in this process, as the service was not updated yet):

| | ready | p50 | p99 |
|---|---|---|---|
| Material icons | 55–56 ms | 2.43–2.65 ms | 3.81–4.85 ms |
| `--windows-icons` | 51–59 ms | 2.48–2.61 ms | 4.40–4.57 ms |

Project folders: each sizes answer also says which subfolders hold a
project, from the names directly inside them (13 kinds: `Cargo.toml`,
`package.json`, `.git`...).
The index has no child lists, so it is one more pass over the volume that
reads a name only when its parent is one of the open folder's subfolders.
`crowbar-bench --sizes C:` (median of 9, the root's subfolders):

| | subfolders | + badges, name first | + badges, parent first |
|---|---|---|---|
| C: (2.4M records) | 2.3 ms | 5.1 ms | 3.0 ms |
| E: (1.1M records) | 1.0–1.1 ms | 1.9 ms | 1.3 ms |

In the app (index in this process): E:\project, 11 folders, 10 badged,
answered in 3.5–3.9 ms; WinSxS scroll p50 1.43–1.44 / p99 1.68–2.07 ms
(1.48 / 1.97 ms before).

## Tabs and split panes (v1.3)

`crowbar <folder> --scroll-bench --no-vsync [--split]`: with `--split` the left pane
scrolls through `fixtures\100k` while the right one, the same 100,000 files, is drawn
too every frame.

| | ready (C:\Windows) | scroll p50 | p99 | max |
|---|---|---|---|---|
| one pane (as before) | 46–51 ms | 1.11 ms | 1.47–1.55 ms | 2.27–2.40 ms |
| split, both 100k | 58 ms | 1.64–1.65 ms | 2.11–2.12 ms | 3.41–3.65 ms |

- One pane costs what it did (v1.2: ready 47–51 ms, p99 1.49–1.81 ms): every frame
  swaps each pane in to serve its listing, watcher and sorting, which is a few moves
  of a struct per tab.
- A split draws two lists: +0.55 ms p50, still a third of the 7 ms budget. The grid
  view (`--grid`, one pane): p99 1.32 ms.
- Hidden tabs keep their watcher and refresh when their folder changes, so a tab is
  up to date when shown.

Tabs polish (remembered tabs, dragging, Shift+F5/F6), the build before and after run
in turn on the same machine (slower that day than the table above), 100k files,
one pane:

| | ready (C:\Windows), 6 runs | scroll p50 | p99 |
|---|---|---|---|
| before (9062447) | 55–63 ms | 1.16–1.18 ms | 1.83–1.94 ms |
| after | 53–59 ms | 1.18–1.20 ms | 1.91–2.00 ms |

The same within noise. Remembered tabs are read on a thread while the window opens
(the constructor waits at most 50 ms); the shown pane starts on its own folder, the
others list in the background. Each frame the tab state is compared with what was
kept (a few paths) and written on a thread when it changes; `--scroll-bench` keeps
nothing.

## Selection box and dark menus (v1.4)

`crowbar fixtures\100k --scroll-bench --no-vsync [--grid]`, the build before (main,
7834e3f) and after run in turn, 3 times each:

| | details p50 | p99 | grid p50 | p99 |
|---|---|---|---|---|
| before | 1.19–1.20 ms | 2.10–2.15 ms | 1.04 ms | 1.89–1.99 ms |
| after | 1.20–1.22 ms | 2.10–2.37 ms | 1.02–1.03 ms | 1.82–1.95 ms |

The same within noise. Each drawn row now keeps its icon and name rectangle (to tell a
file drag from a box) and the list reports where its items lie; the box itself only
costs while it is drawn: the rows it covers come from arithmetic on the row or tile
stride, not from a walk over the listing. The dark menus are one call into uxtheme when
the theme changes.

## A faster search drop-down (v1.5)

**The drop-down's all-drives row answers in half the time: `rep` 58.5 →
29.6 ms.** It used to run the whole search: the best 10,000 of every drive,
each made into a full path, sent through the pipe, then sizes and dates read
for them, to show three names. It now asks the index for the best 32, paths
only. A single letter no longer searches all drives (millions of matches);
the folder's own matches show until the second letter.

`cargo test --release -p crowbar-app drop_down_timings -- --ignored
--nocapture`, the installed service, C: + E: (3.4M names), median of 5, until
the first rows (the end of the drop-down's search is the same moment):

| typed | full search, first rows | drop-down now |
|---|---|---|
| `r` | 61.7 ms | 32.9 ms (no longer asked) |
| `re` | 79.3 ms | 36.6 ms |
| `rep` | 58.5 ms | 29.6 ms |
| `repo` | 59.0 ms | 28.4 ms |
| `report` | 42.1 ms | 22.1 ms |
| `e` | 73.3 ms | 39.8 ms (no longer asked) |
| `explorer` | 25.2 ms | 23.9 ms |
| `zzqxj` (no match) | 16.9 ms | 16.7 ms |

What is left is the scan of every name itself (no match: 16.7 ms, the same as
C: 11.3 ms + E: 4.7 ms in the index); a short word costs more because more
names match. Going below that needs the folded copy of the names (Phase 4:
77 MB for 4.5 ms) or searching on from the last keystroke's matches, both in
the service.

## The mockup's look (v1.4)

The build before (961e87e) and after run in turn, 3 times each, this machine busier
than for the table above. After has the preview pane open (on at the start now) and
a taller address row (19 rows a frame instead of 20):

| | ready (C:\Windows) | 100k scroll p50 | p99 |
|---|---|---|---|
| before | 50–53 ms | 1.77–1.81 ms | 2.46–2.59 ms |
| after | 54–58 ms | 1.63–1.66 ms | 2.27–2.42 ms |

- Ready is about 4 ms later: Segoe UI Semibold (about 1 MB) is read with the other
  fonts before the window opens, and the preview pane is drawn from the first frame.
- Scrolling is a little faster: lines between rows cost less than stripes.
- The search drop-down matches the folder's names in memory once per keystroke (a
  byte scan, no allocation for ASCII names); all drives is one index query, dropped
  after its first 3 results. The first answer took 62–68 ms here.

## Archives as folders (v1.2)

`crowbar-bench --archive <file>`: the archive's index read from nothing (what opening
it costs) and its top listed, then a folder listed again from the kept index (what
every later folder in it costs). Median of 5.

| archive | files | index read + top listed | listed again |
|---|---|---|---|
| `fixtures\100k.zip` (E:, 14 MB, 100 folders) | 100,000 | 129 ms | 0.10 ms |
| 7 files, 3 folders | 7 | 0.2 ms | 0.06 ms |
| `fixtures\100k.7z` (E:, 67 KB solid LZMA2, empty files) | 100,000 | 113 ms | 0.10 ms |
| a RAR (C:, 355 MB) | 1,807 | 25 ms | 0.05 ms |
| two smaller RARs (C:, 3.6 MB and 52 KB) | 15 and 11 | 0.6 and 0.5 ms | 0.05 ms |

`crowbar-bench --archive <file> --extract <folder>`: Extract all into a new folder,
once, against 7-Zip 24.09 (`7z x`) on the same archive into the same disk (C:, %TEMP%):

| archive | Crowbar | 7-Zip |
|---|---|---|
| `fixtures\100k.zip` | 61.7 s | 74.8 s |
| `fixtures\100k.7z` | 48.1 s | 71.3 s |
| RAR, 15 files, 7.5 MB | 55 ms (138 MB/s) | |
| RAR, 11 files, 4.9 MB | 19 ms (262 MB/s) | |

- 100,000 files is file creation on C: (Defender scans each new file), not unpacking:
  both tools are bound by it. Both RARs and a 7z came out with the same bytes and
  the same file times as 7-Zip's.

- The ZIP's central directory is read for the index (`by_index_data`); no file's
  data is touched until it is opened or copied.
- 100k: 236 ms at first; 165 ms after folders were found by a hash lookup instead
  of scanning the parent's items; 129 ms after each ZIP time (local wall-clock time,
  converted with `TzSpecificLocalTimeToSystemTime`) was converted once per distinct
  value. The rest is the `zip` crate parsing 100,000 directory entries.
- It all runs on the listing thread: the UI keeps drawing. A `.tar.gz` has no
  directory: listing it reads it through once.
- Idle, nothing changed: C:\Windows ready 50–51 ms; `fixtures\100k` scroll p99
  1.66–1.81 ms.

## Batch rename (v1.2)

`crowbar-bench --rename <folder> [--apply]`: the preview of every item in the folder
(the folder listed once, for names already taken; then what each change of the rules
costs), median of 5; with `--apply`, everything renamed with a counter and back,
median of 3.

| folder | first preview | plain text | counter | regex | rename | undo |
|---|---|---|---|---|---|---|
| `fixtures\5k` (E:) | 10.2 ms | 6.9 ms | 6.8 ms | 8.5 ms | 1.64 s (3,040/s) | 1.74 s (2,872/s) |
| `fixtures\100k` (E:) | 222 ms | 161 ms | 160 ms | 191 ms | – | – |

- The preview runs on the window's own thread ("crowbar-rename"), never the UI
  thread, and skips to the newest rules: typing in a 100,000-item window does not
  wait for it. The window draws only the visible rows.
- The duplicate and taken checks hash names per folder number (no path copies);
  that took the 100k preview from 230 to 140 ms in the engine's own test.
- Renaming is one `MoveFileExW` a file (never replacing); a swap or chain costs one
  more for the items involved.
- Idle, nothing changed: C:\Windows ready 49–51 ms; `fixtures\100k` scroll p99
  1.64–1.73 ms.

## Own title row (v1.2)

**Nothing measurable.** The system title bar is off and the app draws a
32 pt row: the logo (drawn from `icon-small.svg` at the screen's pixel
size, once), a drag area and three buttons. Moving, Snap, maximizing and
resizing are handed to Windows (`StartDrag`, `BeginResize`). C:\Windows
ready in 51–57 ms (50–64 before); `fixtures\100k` scroll p99 1.64–1.75 ms
(1.65 before), now 20 rows a page instead of 22 in the benchmark's fixed
1280x800 window, the row taking 32 pt of it.

## Who's using it (v1.2)

**A file: 7–80 ms. A folder of 5,000 files: 0.5 s. Under C:\Windows,
about 8.5 ms a file**, so a big system folder takes minutes; the window
shows progress and stops when closed. `crowbar-bench --locks <path>`,
median of 5 (System32 once):

| asked about | items | found | time |
|---|---|---|---|
| a file nobody holds (E:) | 1 | 0 | 7–16 ms |
| `NTUSER.DAT` (held by Windows) | 1 | 2 (Registry, System) | 62–80 ms |
| `fixtures\5k` (E:) | 5,001 | 0 | 0.46–0.50 s |
| `C:\Windows\INF` | 1,549 | 0 | 12.2 s |
| `C:\Windows\System32` | 20,000 (cap), 5,000 skipped | 230 | 6.0 min |

- Restart Manager names the programs and says what kind they are, at
  about 0.1 ms a file in a user's folders. Under C:\Windows it is 90x
  slower (likely its check for Windows' protected files), and on
  System32 some batches fail ("The handle is invalid"): files go in
  batches of 500, one session each, so a failed batch skips only its
  files and progress shows between batches.
- Asking each file which processes hold it
  (`FileProcessIdsUsingFileInformation`) was tried instead and is about
  30 ms a call, in parallel or not (the kernel looks through every open
  handle): 12.9 s for `fixtures\5k`, 4.0 s for `C:\Windows\INF`. It is
  used for folders only, which Restart Manager does not take, at most 256
  of them: 154 folders in 0.4 s. It finds a terminal whose current folder
  is inside the one asked about.
- Idle, it costs nothing: C:\Windows ready in 50–64 ms (55–65 before),
  `fixtures\100k` scroll p99 1.65 ms.

On screen: a hidden PowerShell holding a file without sharing was found
(console, PID shown) and ended after the confirmation; a PowerShell with
a window was brought to the front by Show and closed by Close, and the
window looked again by itself 1.5 s later ("Nothing is using it now").

## Copy queue (v1.2)

**Small files: 6–8x faster than Windows' copy (IFileOperation, as
Explorer); large files: as fast or faster.** `crowbar-bench --copy`, 5,000
files of 1–64 KB in 50 folders (165 MB) and two files of 512 MB, copied
within the same drive; median of 3. The methods take turns, a different one
first each run, after one untimed copy that warms the cache for the sources:

| method | C: (SSD), small | C:, large | E: (HDD), small | E:, large |
|---|---|---|---|---|
| copy queue | **3.14 s** (1,592 files/s) | **12.06 s** (89 MB/s) | **3.82 s** (1,307 files/s) | **2.29 s** |
| copy queue, verified | 7.12 s | 16.70 s | 16.88 s | 8.28 s |
| Windows (IFileOperation, quiet) | 26.81 s (186 files/s) | 12.24 s | 20.27 s (247 files/s) | 2.48 s |
| `std::fs::copy`, one by one | 4.96 s | 18.99 s | 4.00 s | 2.53 s |

- 1 GB fits in the write cache, so E:'s large copies show each method's
  overhead, not the disk: Windows writes them out afterwards.
- Small files go 4 at a time, but one at a time when either side is a hard
  disk: 4 at a time made E: seek more and lose to `std::fs::copy` (first
  run: 3.11 vs 2.46 s).
- `COPY_FILE_NO_BUFFERING` for large files was slower on both drives
  (E: 22.8 vs 17.4 s in the first run) and is not used.
- Verify reads each copy back, uncached, and compares it with the source:
  about twice the time on the SSD, 2–4x on the hard disk.
- The first runs, in a fixed order, put the queue first while the disk was
  still writing out the fresh sources, and made it look 2x slower than it is.

Idle, it costs nothing. An A/B against the commit before, in turns, 3
rounds: C:\Windows ready in 55–65 ms (54–62 before), WinSxS scroll p50
1.52–1.53 / p99 2.50–2.67 ms (1.53–1.60 / 2.22–2.70 before);
`fixtures\100k` p99 1.84–1.94 ms.

On screen: 1 GB (4 files of 256 MB, 200 of 20 KB) from C: to E: in 14 s
verified; paused, the job waits with its file half done and goes on when
resumed; cancelled, the file half done is deleted and the finished ones stay.

## Saved searches (v1.1)

**Nothing measurable.** The list is read on its own thread at start and
written there on each change; the UI thread only reads a list of at most 50.
C:\Windows ready in 43–49 ms (44–46 before), WinSxS scroll p50 1.55 / p99
2.12 ms (1.51 / 2.06 before). Opening a saved search costs what typing it
does: `*.toml` in E:\project\crowbar-explorer, 24 results in 19.8–27.6 ms.

## Fuzzy name search (v1.1)

**CPU, not GPU. A search on C: costs 2.7 ms more than before; on E:,
nothing.** A name that lacks a word but holds its letters in order now
matches, ranked below every plain match by an fzf-like score (word starts,
letters in a row, gaps).

### CPU vs GPU

`crowbar-bench --fuzzy C:\`, fuzzy scoring alone over every name, median
of 5, 12 threads; GPU: GTX 1660 SUPER, DX12, a WGSL compute shader over the
folded names uploaded once (57 ms, 84 MB of video memory for C:, 43 MB for
E:), matches read back and the best 100 picked on the CPU. All three gave
the same counts and the same best scores.

| query | matches on C: | CPU, folding as it scans | CPU, folded copy | GPU |
|---|---|---|---|---|
| `e` | 1,647,770 | 18.4 ms | 12.4 ms | 19.9 ms |
| `ex` | 212,852 | 14.8 ms | 9.0 ms | 5.9 ms |
| `explorer` | 1,806 | 13.3 ms | 7.5 ms | 2.6 ms |
| `crwexp` | 2,518 | 13.1 ms | 7.5 ms | 2.6 ms |
| `mnrs` | 132,819 | 16.0 ms | 9.9 ms | 5.0 ms |
| `zzqx` | 57 | 10.5 ms | 5.1 ms | 2.5 ms |

E: (1.1M names): CPU 4.1–8.0 ms, folded copy 2.0–5.7 ms, GPU 0.9–9.6 ms.

The GPU wins on selective queries by 6–11 ms and loses on short ones (a
million matches to read back). It was not taken: the index lives in the
CrowbarIndex service, which runs as SYSTEM where a GPU is not assured; the
names on the GPU would have to follow every journal change; and it costs
127 MB of video memory. A folded copy of the names (67.5 MB for C:) was
turned down again, as in Phase 4.

### In the search

Every plain match holds its words' letters in order, so that check runs
first: most names fail it on the first letter (memchr), and only the rest
are searched for the words. `crowbar-bench --search C:\Windows`, median of
5, whole drive:

| query | before: matches, time | fuzzy: matches, time |
|---|---|---|
| `e` | 1,647,796, 31.6 ms | 1,647,806, 34.9 ms |
| `ex` | 106,767, 17.0 ms | 212,852, 20.9 ms |
| `explorer` | 1,400, 11.8 ms | 1,806, 14.5 ms |
| `notepad` | 254, 12.0 ms | 16,081, 17.4 ms |
| `win 32` | 9,637, 14.9 ms | 81,435, 18.7 ms |
| `zzqx` | 0, 11.8 ms | 57, 11.3 ms |

E: whole drive: `explorer` 5.7 ms, `zzqx` 4.7 ms (4.5–4.6 before). The
plain matches rank exactly as before; the fuzzy ones come after them. In
the app, `crwexp` in E:\project: 2,022 results in 13.1 ms, crowbar-explorer
first.

## Command palette (v1.1)

**Nothing while closed; at most 0.08 ms a frame while open.** The entries
(about 40 commands, the Quick access folders, drives and recent changes)
are listed and ranked again every frame the palette is open.
`cargo test --release -p crowbar-app palette_timing -- --ignored --nocapture`,
100 entries:

| query | rank |
|---|---|
| nothing (used lately first) | 33 µs |
| "nf" | 59 µs |
| "folder 42" | 78 µs |
| "zzz" (no match) | 59 µs |

Closed, it costs nothing: C:\Windows ready in 52–58 ms (51–58 before),
WinSxS scroll p50 1.33–1.41 / p99 1.96–2.33 ms (index loading in this
process both times).

## Process memory

`--scroll-bench` ends with a memory line: the process's private bytes now
and once the window was made, the working-set peak, and the part that is
Rust's heap (the app's global allocator counts it). Private bytes are the
commit charge (`PagefileUsage`); they include the GPU driver's memory.

Runs: release build, elevated terminal with the `CrowbarIndex` service
running, GTX 1660 SUPER on DirectX 12. Before is `2d26367` (5g), after is
this change, run in turns on the same machine.

| Folder | Private before | Private after | Frame p50 before → after | Frame p99 before → after |
|---|---|---|---|---|
| System32, details, 5,140 rows (8 runs) | 531–544 MB | 172–175 MB | 2.43–2.67 → 2.35–2.86 ms | 3.3–5.0 → 3.7–5.8 ms (one 11.2) |
| `fixtures\100k`, details (3 runs) | 602–725 MB | 159–161 MB | 1.16–1.44 → 1.13–1.40 ms | 2.0–2.5 → 2.0–2.7 ms |
| Screenshots, grid, 462 tiles (8 runs) | 531–644 MB | 254–255 MB | 4.6–11.5 → 4.2–5.6 ms | 6.7–8.7 → 7.5–10.3 ms (two runs before: 42, 68) |

The p99 of the grid run is its slowest frame (12 frames). Frame times on
this machine moved by ±0.3 ms between runs of the same build that day.

### Where the 530 MB went

| Part | Private | How it was found |
|---|---|---|
| The MFT index, loaded a second time | 190 MB of Rust heap, more while it saved | counting allocator; backtraces of allocations over 1 MB |
| wgpu's allocator blocks (128–256 MB by default) | 180 MB | empty window: 338 MB, 157 MB with `MemoryHints::MemoryUsage` |
| DirectX 12 descriptor heap for 1,000,000 views | 31 MB | ETW VirtualAlloc stacks (`xperf`) |
| Driver, device and adapters (left) | 125 MB with the window | the same |
| Our threads, fonts, icons, rows | 2–15 MB | counting allocator, threads stopped one by one |

**The index.** Run as administrator, the app built its own index in the
process even with the helper service running: it loaded both drives' saved
index (156 MB), rebuilt it (142 MB), followed the journal and saved it again.
That was the "extra 200 MB for 100,000 rows": making `fixtures\100k` on E:
gave the journal 100,000 changes to apply and save. The rows themselves take
11 MB of heap (about 110 bytes a row: the `Entry`, its name, the sort order).
Now the app always looks for the helper first and only indexes in the process
when the helper is not there (search.rs). Not elevated, it never did this:
with that fix alone, System32 was 417 MB and `fixtures\100k` 428 MB.

**The GPU allocator.** wgpu suballocates from blocks of 128–256 MB of video
memory and 64–128 MB of upload memory by default. Windows charges them to the
process's private bytes. `MemoryHints::MemoryUsage` (8–64 MB) halves an empty
egui window (`--example empty_window`):

| Empty window, 300 frames | Private |
|---|---|
| wgpu defaults, DirectX 12 | 336–340 MB |
| wgpu defaults, Vulkan | 327–342 MB |
| wgpu defaults, OpenGL | 192 MB |
| `MemoryUsage`, DirectX 12 | 156–158 MB |
| `MemoryUsage` and 65,536 views (the app's settings) | 130 MB |

At first that cost the grid: each thumbnail was a texture of its own with a
staging buffer, both 64 KB-aligned. A screen of new thumbnails grew the small
blocks, so the grid's worst frame was 2–3 ms slower and the grid ended 130 MB
above the window (26 MB with the default blocks). Block sizes measured on the
grid then (4 runs each), before the atlas below:

| Blocks | With the window | Grid at the end | Slowest grid frame |
|---|---|---|---|
| 8–64 MB (`MemoryUsage`, chosen) | 124–125 MB | 254–256 MB | 7.8–9.7 ms |
| 32–128 MB | 158–159 MB | 216–217 MB | 7.0–10.6 ms |
| 64–256 MB | 206 MB | 296–297 MB | 10.0–12.0 ms |
| 128–256 MB (default) | 302–304 MB | 328–330 MB | 5.5–6.5 ms |

**Thumbnail atlas (5i).** Thumbnails now share atlas pages, one texture per
page: slots of 32, 96 and 256 px (the cache sizes) plus a 4 px gutter, on
pages of 1,008, 1,000 and 2,080 px (784, 100 and 64 slots; BC7, or RGBA
without BC textures). A page is freed when its last thumbnail goes, except
its size's last page. A frame's new thumbnails go up from one staging buffer
in one submit (`atlas.rs`, `thumbs.rs`). Before is 5h (`0ea57f1`, one texture
each), run in turns:

| Run | Private before | Private after | Frame p50 before → after | Frame p99 before → after |
|---|---|---|---|---|
| Screenshots, grid, 462 tiles (5 runs) | 254–257 MB | 161–163 MB | 3.7–7.6 → 1.8–1.9 ms | 6.9–15.8 → 3.0–3.4 ms (slowest of 12 frames) |
| System32, grid (3 runs) | 175 MB | 167–170 MB | 1.56–1.80 → 1.54–1.69 ms | 3.5–3.7 → 2.7–3.5 ms |
| System32, details (3 runs) | 173 MB | 150–157 MB | 1.81–1.86 → 1.73–1.83 ms | 3.4–3.5 → 3.0–3.1 ms |
| `fixtures\100k`, details (3 runs) | 160–161 MB | 161–162 MB | 1.00–1.02 → 0.99–1.00 ms | 1.30–1.32 → 1.27–1.29 ms |

The grid now ends 37 MB above the window, and its slowest frame is faster
than with wgpu's default blocks. The p50 halved too: egui draws a page's
tiles in one batch instead of switching textures per tile. Slots cost more
than the pictures (4.4 MB of slots for 2.6 MB of 16:9 screenshots), which
the budget counts.

**The descriptor heap.** wgpu's DirectX 12 backend makes one shader-visible
heap of `max_non_sampler_bindings` views up front, 32 bytes each. The app asks
for 65,536 (2 MB). Thumbnails are now also capped at 16,384 textures, since
small row thumbnails would otherwise fit hundreds of thousands in the 256 MB
budget (thumbs.rs).

**What is left** (System32, 173 MB): the device the app draws with (21 MB),
the adapters egui-wgpu enumerates and keeps (42 MB: it opens a DirectX 12
device on each to list them), buffers and textures (37 MB), the shader
compiler and the driver. Our part is 4 MB of Rust heap, 15 MB with
100,000 rows. Thread stacks are reserved, not committed: all committed
allocations under 1 MB together came to 3–7 MB.

Two traps when measuring. Capturing a `Backtrace` loads `dbghelp.dll` and the
app's symbols: 60 MB of private bytes. And `peak_memory` reads
`PagefileUsage`, which is the commit charge now, not a peak.

## The index on Linux

`crowbar-bench --local-index <work folder>`, release build, ext4 on an NVMe
SSD, 8 threads, 1.18 million items. The cache was warm (emptying it needs
root), and other builds ran at times, so a first read after a start of the
computer takes longer.

| | |
|---|---|
| First read | 5.6 s, 1.2 s when repeated |
| Saved index answers after | 0.16 s |
| Load and rescan, almost nothing changed | 0.46 s (0.8 s of CPU) |
| Index in memory | 75-81 MB |
| Saved file | 65.8 MB |
| Following changes, idle | 0 ms of CPU in 10 s |

Search over all disks, 100 runs a query:

| Query | p50 ms | p99 ms |
|---|---|---|
| `e` (775,000 matches) | 31 | 34 |
| `readme` | 19 | 25 |
| `*.rs` | 40 | 59 |
| `main py` | 20 | 21 |
| `crwexp` (fuzzy) | 16 | 19 |
| `zzqxj` (nothing) | 12 | 14 |

Thumbnails by other programs (machine busy): a video 0.26-0.43 s, 4K video
0.58 s, a PDF 0.08-0.13 s, an odt 0.06 s.

## Search filters

`size:`, `modified:`, `type:` and `ext:`, answered by the index.
`crowbar-bench --local-index <work folder>` on Linux: release build, 1.22 million
items, 8 threads, 100 runs a query, the version before and the one with filters run
in turn (before, with, with, before). Medians over all disks:

| Search | p50 ms | matches |
|---|---|---|
| `size:>100mb` | 3.4-3.5 | 191 |
| `type:folder size:>1gb` | 2.6-2.7 | 145 |
| `modified:<7d` | 9.1-9.5 | 224,582 |
| `*.rs modified:<7d` | 10 | 1,056 |
| `readme size:<10kb` | 16 | 4,908 |
| `type:image` | 19-20 | 120,833 |

What it costs:

| | before | with filters |
|---|---|---|
| Index in memory | 78 MB | 83 MB |
| Saved file | 68.8 MB | 78.6 MB |
| First read, warm | 0.95 s | 0.95 s |
| `e`, `readme` in the home folder | 39.0-39.6, 17.6 ms | 40.7-40.8, 18.4-18.5 ms |
| `zzqxj` (13 matches) in the home folder | 12.0-12.2 ms | 13.1-13.2 ms |
| `*.rs` in the home folder | 35.9-36.1 ms | 33.9-34.3 ms |

- **A search without a filter takes about 1 ms longer** (`*.rs` is 2 ms faster). The
  cause was not found: keeping the filter check out of the loop over the names, and
  forcing the name matching inline, changed nothing.
- **Not measured on Windows yet**: searches there, the dates' cost while reading a
  drive, and the extra files opened by ID when many change at once.

## Open questions

- **First batch on big real folders.** `std` delivers its first 512 entries 2 ms
  sooner on WinSxS (4.5 vs 6.5 ms), consistently, because it does not ask for a large
  first fetch. A small first query followed by 64 KB ones could give both.
- **Walker per-folder cost.** Each folder allocates a fresh 64 KB buffer and opens a
  handle. A per-thread reused buffer is an easy experiment; the open is probably the
  bigger share (antivirus filters see every open).
- **First right-click.** 0.6 s remains after the warm-up, spent in shell
  extensions on the UI thread. Building the first menu while the app is idle
  would move that cost, but not remove it, and it would freeze the window
  for that time instead.
- **Watching a busy folder.** Every change re-lists the whole folder. With
  100,000 entries that is 39 ms of background work per burst of changes:
  fine for occasional changes, wasteful for a folder that changes every
  second (a log folder, a download in progress). Patching the list from the
  change records would avoid it, if it ever matters.
- **Dates for search results on a hard disk.** Cold, 10,000 results took 32 s
  to date. Dating the rows on screen first (now: the top results first) would
  help when scrolling down. (Files have the index's dates at once since protocol 6;
  folders and links still wait.)
- **Index memory.** 200 MB for 3.4M names in the helper (sizes added 27 MB). Names could share
  their folder's prefix bytes, or the record table could become a sorted
  array; neither is needed yet.
- **ReFS and FAT drives** are not indexed (128-bit file IDs, no journal);
  search walks them.
- **Cold cache** and **network drives** are not measured for listing yet. A
  network folder that sends nothing for 15 s is given up on (v1.4); its
  listing thread stays in the stuck call until Windows returns. For a host
  that is not there Windows itself gives up after 14 s ("network path was not
  found") and answers a second try at once (under 1 ms) from its cache.
- **Process memory** is 150–170 MB private in the details view and the grid
  (was 530–730 MB; see "Process memory"). Most of what is left is the GPU
  driver and wgpu. The 42 MB of enumerated adapters is egui-wgpu's
  (`RenderState::available_adapters`); a native adapter selector does not
  avoid it, as it enumerates first.
- **Row thumbnails in a fresh session** cost 0.3 ms a frame while the workers
  try types that have none (5f). Remembering those types across sessions
  would remove it.

## Reproduce

```powershell
cargo build --release -p crowbar-bench
cargo run --release -p crowbar-bench -- --make-fixture fixtures\100k 100000
cargo run --release -p crowbar-bench -- fixtures\100k --runs 21
cargo run --release -p crowbar-bench -- C:\Windows\System32 --runs 21
cargo run --release -p crowbar-bench -- --walk "C:\Program Files" --runs 5
cargo run --release -p crowbar-bench -- --make-fixture fixtures\5k 5000
cargo run --release -p crowbar-bench -- --watch fixtures\5k --runs 21
cargo run --release -p crowbar-bench -- --watch fixtures\100k --runs 21
cargo run --release -p crowbar-app -- fixtures\100k --scroll-bench --no-vsync
cargo run --release -p crowbar-app -- C:\Windows\System32 --scroll-bench --no-vsync
# Phase 4, from an elevated terminal:
cargo run --release -p crowbar-bench -- --index C:
cargo run --release -p crowbar-bench -- --journal $env:TEMP --runs 21
cargo run --release -p crowbar-bench -- --save $env:TEMP\crowbar-save
cargo run --release -p crowbar-bench -- --search C:\Windows
cargo run --release -p crowbar-helper -- run --drives C:,E:
# then, from another terminal while the helper runs:
cargo run --release -p crowbar-helper -- search explorer
cargo test --release -p crowbar-app searches_a_running_helper -- --ignored --nocapture
# Search filters: both now search with filters too (on Windows elevated; on Linux):
cargo run --release -p crowbar-bench -- --search C:\Windows
cargo run --release -p crowbar-bench -- --local-index <work folder> --runs 1
# v1.1 folder sizes, elevated:
cargo run --release -p crowbar-bench -- --sizes C: --runs 3
cargo run --release -p crowbar-app -- C:\Windows\WinSxS --scroll-bench --no-vsync --wait-sizes
# v1.1 fuzzy search, CPU vs GPU (elevated):
cargo run --release -p crowbar-bench -- --fuzzy C:\
cargo run --release -p crowbar-bench -- --search C:\Windows
# v1.2 who's using it:
cargo run --release -p crowbar-bench -- --locks <file or folder>... --runs 5
cargo run --release -p crowbar-bench -- --rename fixtures\100k
cargo run --release -p crowbar-bench -- --rename fixtures\5k --apply --runs 3
cargo run --release -p crowbar-bench -- --make-fixture-zip fixtures\100k.zip 100000
cargo run --release -p crowbar-bench -- --archive fixtures\100k.zip
"C:\Program Files\7-Zip\7z.exe" a fixtures\100k.7z fixtures\100k
cargo run --release -p crowbar-bench -- --archive fixtures\100k.7z
cargo run --release -p crowbar-bench -- --archive fixtures\100k.7z --extract %TEMP%
# v1.5 search drop-down (the service installed):
cargo test --release -p crowbar-app drop_down_timings -- --ignored --nocapture
# v1.2 copy queue (makes 1.2 GB of sources in <work>\copy-source once):
cargo run --release -p crowbar-bench -- --copy <work folder> [dest folder] --runs 3
# v1.1 command palette:
cargo test --release -p crowbar-app palette_timing -- --ignored --nocapture
# v1.1 Material icons and project folders (elevated):
cargo test --release -p crowbar-app material_timing -- --ignored --nocapture
cargo run --release -p crowbar-app -- C:\Windows\System32 --scroll-bench --no-vsync [--windows-icons]
cargo run --release -p crowbar-bench -- --sizes C: --runs 1
cargo run --release -p crowbar-app -- E:\project --scroll-bench --no-vsync --wait-sizes
# v1.1 look (the service installed):
cargo run --release -p crowbar-app -- C:\Windows --scroll-bench --no-vsync
cargo run --release -p crowbar-app -- fixtures\100k --scroll-bench --no-vsync --split
cargo run --release -p crowbar-helper -- recent --limit 8
# Phase 5:
cargo run --release -p crowbar-bench -- --make-fixture-photos E:\crowbar-photos 80
cargo run --release -p crowbar-bench -- --thumbs E:\crowbar-photos --runs 2
$env:WGPU_BACKEND = "vulkan"; cargo run --release -p crowbar-bench -- --thumbs E:\crowbar-photos --runs 2
cargo run --release -p crowbar-bench -- --thumbs-sources $env:USERPROFILE\Downloads
cargo run --release -p crowbar-app -- C:\Windows\System32 --scroll-bench --no-vsync --grid
cargo run --release -p crowbar-app -- $env:USERPROFILE\Pictures\Screenshots --scroll-bench --no-vsync --grid
# Process memory: the empty egui window, with the app's GPU settings or wgpu's:
cargo run --release -p crowbar-app --example empty_window
cargo run --release -p crowbar-app --example empty_window -- --wgpu-defaults
```

In the app, F12 shows the same two numbers for the last 300 frames drawn, and
the last right-click menu's build time.

## Quick filter

One keystroke in a folder of 500,000 files (names in memory, 8 threads, Linux, release build),
matching and making the rows, one run each:
`cargo test --release -p crowbar-app keystroke -- --ignored --nocapture`

| Typed | rows left | a buffer per name | one per thread |
|---|---|---|---|
| `r` | 500,000 | 26.5 ms | 9.5 ms |
| `49` | 24,700 | 24.8 ms | 9.8 ms |
| `report 499` | 1,499 | 24.8 ms | 12.2 ms |
| `*.txt` | 500,000 | 25.5 ms | 17.9 ms |
| `ext:txt` | 500,000 | 5.3 ms | 9.0 ms |

## What's eating my disk?

Linux, release build. The index's part: the largest items of a made-up drive of 2,400,000 names
(3,705 were large enough), five runs:
`cargo test --release -p crowbar-index map_timing -- --ignored --nocapture`

| Step | time |
|---|---|
| Picking the items from the index | 1.9–2.5 ms |
| Laying out and labelling up to 756 tiles, on the UI thread, once per map or size | 0.2–2.9 ms |
| No index: walking a disk of 1,242,092 names (folders in the disk cache), one run | 3.1 s |
| Another folder's map from a walk already done | 7 ms |

Not measured on Windows yet, nor with a cold disk cache.

## One window for many folders

`crowbar <folder>` with a Crowbar already open, from its start to its end, release build, Linux
(KWin on a virtual screen): 3 ms, five runs; 10 ms the one time the window had only just taken
the door over from one that closed. Not measured on Windows yet.

## Copies that keep dates, permissions and tags (Linux)

5,000 files of 1-64 KB in 50 folders, copied by the queue on one ext4 NVMe disk, sources in the
cache, release build, the versions before and after in turn, 7 runs each, median: 76 ms before,
81 ms with dates, permissions, extended attributes and links kept. Not in these numbers: a
move to another disk now waits until the copies are written out to it.

## Freezes and the index service

Linux, release build, 8 threads, warm cache, other builds running: take ratios.

| | Before | After |
|---|---|---|
| A 2-3 ms job on the shared threads (as a quick filter) started during a walk of 279,000 files | 137-142 ms | 24-34 ms |
| The same, 508,000 files | 255-275 ms | 19-26 ms |
| Folder sizes of `/usr/include` during a size map of `/usr` | 483 ms | 14 ms |
| That size map | 0.55 s | 0.25 s |
| Longest wait for 200 lookups in the thumbnail cache while it is written and compacted (`ui_waits`) | 245-313 ms | 0.14-0.16 ms |
| Peak memory for the thumbnail of an 11 MB PNG (19,000 x 19,000, 16 bits) | 4,235 MB | 4 MB (refused) |
| Index of 100,000 files after 1M more were made and deleted | 67.0 MB | 7.8 MB |
| A search in it | 4.0-4.7 ms | 1.9-2.7 ms |

Compacting an index of 1M files takes 110-210 ms beside the searches, which are held up for
about 1 microsecond.

## Less work

Linux, release build, 8 threads, before and after in turn. The whole app on a virtual display
(KWin), two runs each of 12-15 s, saved index, nothing else running:

| | Before | After |
|---|---|---|
| Idle in `/usr/lib64`: wake-ups | 89-94/s | 41-42/s |
| Idle: processor time | 12-14 ms/s | 10 ms/s |
| A folder of 20,000 files with some 600 changes a second: processor time | 70-71% of a core | 16-18% |
| The same: wake-ups | 2,170-2,210/s | 340-400/s |

Idle, most of what is left is the index following files that change. Memory is as before
(127 MB). The parts, with other builds running (take ratios):

| | Before | After |
|---|---|---|
| The same busy folder in a hidden tab (refresh loop without a window) | 63-78% of a core | 0.1% |
| Questions for folder sizes in 60 s, 10 tabs (played, as on Windows) | 300 | 30; 0 in a window behind |
| Frames a second while a file is compressed (played, 60 Hz) | 59 | 12.5 |
| A look at the copy queue, 20,000 files (each frame, twice at times) | 10 ms | 0.003 ms |
| Copying 100,000 loose files with a look every 16 ms | 25.8 s | 12.6 s |
| Copying 5,000 files of 1-64 KB (ext4, NVMe, median of 7) | 176 ms | 100 ms |
| Copying one file of 1 GB | 399 ms | 290 ms |
| Copying one file of 256 MB on btrfs / XFS (in a virtual machine) | 255 / 78 ms | 5 / 0.6 ms |
| Searching 2.4M names for `*.rs` (median of 15) | 94-121 ms | 14-15 ms |
| The same for `comp*.rs` | 118-141 ms | 19-22 ms |
| The same for `*_12*` | 111-113 ms | 92-97 ms |
| Written for the index of a C: of 2.4M files in 8 hours (calculated) | 6 GB | 250 MB |

Not measured on Windows yet.

## More speed

Linux, release build, 4 cores and 8 threads, warm cache, before and after in turn, other builds
running: take ratios.

**Listing a folder** (`crowbar-bench <folder>`, ext4 on NVMe, median of 9). Details are read on up
to four threads once more than 2,560 items are there; the first rows come as before (1.2-1.3 ms).

| Files | Before | After |
|---|---|---|
| 1,000 | 2.1 ms | 2.2 ms |
| 3,000 | 6.6 ms | 5.0 ms |
| 10,000 | 21 ms | 13 ms |
| 100,000 | 208 ms | 108 ms |
| 200,000 | 404 ms | 176 ms |

With 100,000 files 1 / 2 / 3 / 4 / 6 / 8 threads took 126 / 88 / 72 / 59 / 63 / 63 ms. Network and FUSE folders
stay on one thread. Not measured on a hard disk.

**Sorting 500,000 names** (`sort.rs` on its own, medians of 4 rounds). The keys take 12 MB, 63 MB
before (without what the allocator adds), and are freed ten seconds after the last sort.

| | One thread | Eight threads |
|---|---|---|
| First sort by name | 1,494 to 443 ms | 624 to 134 ms |
| Again by name | 1,107 to 220 ms | 423 to 83 ms |
| By size | 493 to 178 ms | 190 to 62 ms |
| By date | 451 to 177 ms | 166 to 64 ms |
| By type | 1,746 to 339 ms | 638 to 176 ms |

**Sizes and dates of search results** (index of 1.28M files, median of 15, three runs each), until
the last one is there. The disk is asked all the same, afterwards: that ends 10 ms later than
before with 10,000 results, 100 ms with 100,000.

| Results | Files only | Files and folders |
|---|---|---|
| 1,000 | 50 to 45 ms | 47 to 46 ms |
| 10,000 | 84 to 62 ms | 76 to 72 ms |
| 100,000 | 340 to 216 ms | 342 to 286 ms |

What it is for is a cold hard disk, where the disk took 32 s for 10,000 results: files no longer
wait for it, folders still do. That was not measured, on Windows neither.

**BC7 thumbnails on Linux** (x86_64, Intel Xe with Vulkan; as on Windows since 5a):

| | RGBA | BC7 |
|---|---|---|
| Cache on disk, 1,000 pictures at 256 px | 196.6 MB | 52.1 MB |
| Shown from the cache | 146 ms | 37 ms |
| 1,000 photos of 5 MP made for the first time | 15.0 s | 15.6 s |
| Video memory of 1,000 at 96 px | 38.1 MB | 9.5 MB |
| Video memory of the whole app then | 112 MB | 75 MB |

An encode takes 1.5-2 ms for a photo, 7 ms with transparency, at most 19 ms; two workers do them,
after what is on screen. Quality at 256 px: 42 dB median, 38 dB lowest; at 32 px 37 and 28 dB.
The program grows by 1.4 MB (4%). On llvmpipe, which draws from BC7 six times slower, and on GPUs
without BC7 thumbnails stay RGBA. AMD and NVIDIA were not tried.

## Frames only for news

Linux, release build, 8 threads, saved index (1.5M items), an idle window of 1100 x 720 in use,
drawn on the processor (llvmpipe with 4 threads, standing in for Windows' WARP), 15 s, before and
after side by side:

| | Before | After |
|---|---|---|
| Processor time | 5.1% of a core | 0.7% |
| Bursts of 80 ms and more | every 2 s | one (at 6 s) |

What drew was the answer about the folder's sizes, the same each time. On Windows the index
service's file count did so too, every 3 s that any program had made or deleted a file; that, and
WARP itself, were not measured. Scrolled past 2,000 programs with their icon thread held up: 20
icons are left to make, not 2,000 (a test, no timing).
