# Crowbar Explorer — project guide for Claude Code

A fast, GPU-rendered file explorer for Windows 10/11, written in Rust.
Working name: **Crowbar Explorer** (crate prefix `crowbar-`). Not final.

## The one rule that shapes everything

Speed comes from the **filesystem engine**, not the GPU. The GPU is used for:
rendering the UI, holding thumbnails as BC7 textures (fuzzy search was measured on the GPU
and kept on the CPU). Thumbnails are decoded and BC7-encoded on the CPU: measured faster in 5a
(docs/BENCHMARKS.md, "Thumbnails").
Never block the UI thread on disk I/O. Every layer talks to the UI through channels.

## Architecture

```
crates/
  app/        GPU UI (wgpu + egui to prototype). Reads snapshots only, never touches disk.
  fs-engine/  Directory listing, change watching, file operations. Streams results.
  bench/      CLI benchmarks. Every performance claim must be backed by a number from here.
  index/      MFT index + USN journal + search, and the pipe protocol to the helper.
              Linux: `local/`, walked and run in the app, kept current by inotify.
  helper/     Elevated Windows service that owns the index; talks to app over a named pipe.
  thumbs/     Thumbnails: WIC decode on worker threads, newest request generation only;
              BC7 pack-file disk cache; Media Foundation video frames; shell
              providers on STA threads with timeouts; network files capped.
```

Data flow: `fs-engine` / `index` / `thumbs` → channels (crossbeam or flume) → `app`.

## Phase roadmap (see docs/PLAN.md for detail)

1. **Listing benchmark** — compare `std::fs::read_dir`, `FindFirstFileExW`
   (`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`) and `NtQueryDirectoryFile`
   (64 KB+ buffers) on a folder with 100k files. Pick the fastest.
2. **Minimal GPU UI** — window, virtualized list, streamed loading, sorting.
3. **File operations** — copy/move/delete (Recycle Bin via `IFileOperation`), rename,
   drag and drop, shell context menus (`IContextMenu`, COM: budget extra time).
4. **Index + search** — MFT reader (`FSCTL_ENUM_USN_DATA`), USN journal watcher,
   elevated helper service, "Run as administrator" fallback, rkyv-saved index.
5. **GPU thumbnails** — CPU decode (WIC, measured faster in 5a), video frames via Media Foundation, BC7 cache, grid view, preview pane.

After v1: v1.1 instant folder sizes, look (nav pane, command bar, light/dark + accent),
command palette, fuzzy search (CPU vs GPU measured first), saved searches ·
v1.2 copy queue, "who's locking this file?" (Restart Manager), batch rename, archives as
folders · v1.3 tabs + split panes (semantic search dropped) · v1.4 dark menus, selection
box, the mockup's look, settings and window remembered, network timeout · v1.5 a new look,
Quick access pins, narrow windows, undo/redo, faster search drop-down.

**Current phase: next not decided (open ideas in docs/PLAN.md). v1.12.1 released (the selection box in details no longer scrolls the list or loses its place); v1.12.0 released (Linux: Properties with Dolphin's four tabs, edits written on OK: rename, default program, permissions, checksums, tags, rating and comment; programs and scripts started after asking); v1.11.0 released (Linux: an index in the app's own process for instant search, Recent changes and folder sizes; who's using it from /proc; drag and drop on Wayland and X11; RAR; video, PDF and document thumbnails by sandboxed programs; New file with Templates; disks mounted by a click, network folders; the desktop's dates and accent, the window's size); v1.10.0 released (Linux: the trash in the app; folder sizes by walking; the desktop's icon theme when Material icons are off; Open as root through pkexec; mounted disks and USB sticks with their space in the nav pane); v1.9.0 released (Linux: a right-click menu of the app's own with Open with, terminal, compress and extract; files on the desktop clipboard both ways; Quick access pins as GTK bookmarks; a Properties window; details columns resize under the pointer); v1.8.0 released (open folders in Crowbar: opt-in HKCU keys for Win+E and folder and drive opens, View menu switch, --set-explorer / --unset-explorer, stale-key offer, removed by the uninstaller; Open in File Explorer; text preview of a file's first 64 KB; large picture previews fixed); v1.7.1 released (a new app icon; fixes from a code review: large-photo decodes on Linux two at a time, one read thread per hung network drive, long names in the Linux trash, unique thumbnail temp names); v1.7.0 released (Linux thumbnails: pictures via the image crate, the freedesktop shared thumbnail cache read and written; a once-a-day new-version check against GitHub, shown in the status bar); v1.6.0 released (Linux: live updates via inotify, the freedesktop trash with undo, xdg-open, bundled Fluent icon font; Fedora .rpm; MIT license); v1.5 done (a new look: graphite and one signal-orange accent, gauges, mono figures, preview spec sheet; Quick access shows Windows' pins; narrow windows fold the command bar into ⋯ and hide list columns; Ctrl+Z / Ctrl+Y undo and redo of file operations, deletes back from the Recycle Bin; the search drop-down twice as fast; a quiet status line for notices); v1.4 done (Windows' menus and dialogs dark in dark mode, selection box; the mockup's look: menus, search drop-down, folded copy line; settings and the window's place remembered between runs; network folders give up after 15 s); v1.3 done (tabs + split panes, then tabs remembered, dragged, middle-click and copy/move to the other pane; GPU semantic search dropped); v1.2 done (copy queue, "who's locking this file?", batch rename, archives as folders); v1.1 done.** Update this line when a phase is done. (Phase 1–5 results: docs/BENCHMARKS.md.)

## Commands

- Build: `cargo build --release`
- Test: `cargo test --workspace`
- Lint: `cargo clippy --workspace --all-targets -- -D warnings`
- Format: `cargo fmt --all`
- Benchmark: `cargo run --release -p crowbar-bench -- <folder> [--runs N]`
- Make a 100k-file test folder: `cargo run --release -p crowbar-bench -- --make-fixture <folder> 100000`

Run fmt, clippy and tests before saying a task is done.

## Conventions

- Target: Windows 10 1809+ / Windows 11, x86_64-pc-windows-msvc. Windows-only code goes
  behind `#[cfg(windows)]`; keep a portable `std` fallback so tests also run elsewhere.
- Win32 bindings: the official `windows` crate (add only the feature flags you use).
  `ntapi` or hand-written `extern "system"` for Nt* calls not covered by `windows`.
- `unsafe`: keep each block small, wrap it in a safe function, and add a `// SAFETY:` comment.
- Paths: keep them as `OsString`/`PathBuf` (UTF-16 under the hood). Use `\\?\` prefixes for
  long paths. Never `to_string_lossy()` a path you will use again.
- Errors: `thiserror` in libraries, `anyhow` in binaries. No `unwrap()` outside tests.
- Never block: network drives and OneDrive placeholders get timeouts; never read
  cloud-only files (doing so triggers a download).
- Performance changes need before/after numbers from `crowbar-bench` in the PR or commit
  message.
- Small, reviewable commits. One phase step per branch.

## Look and feel (from the design mockups)

Windows 10 "Familiar+" layout: tabs in the title bar, slim Home/Share/View command bar,
breadcrumb address bar, instant-search box, nav pane (Quick access, drives with usage
bars, Saved searches, Recent changes), details view with folder-size bars, preview pane,
copy queue docked at the bottom, status bar. Dual-pane mode toggled with F3.
Segoe UI (Cascadia Mono for figures and keycaps), follows Windows light/dark mode;
signal-orange accent, or Windows' accent colour (palette: "Accent: As Windows").
