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

What each crate holds: docs/BUILDING.md, "Where things are"; the design: docs/PLAN.md.
`app` reads snapshots only and never touches disk.

Data flow: `fs-engine` / `index` / `thumbs` → channels (crossbeam or flume) → `app`.

## Where the project is

**Current phase: search filters, the quick filter and the size map ("What's eating my disk?")
are released and work on Windows, speed there not measured yet (docs/SEARCH_FILTERS.md, docs/PLAN.md); one window for many folders is built but not released or tested on Windows (docs/PLAN.md); next not decided (open ideas and the roadmap in docs/PLAN.md). Latest
release: v1.13.0; what each version holds is in docs/CHANGELOG.md.** Update this line when
a phase is done or a version is released. (Phase 1–5 results: docs/BENCHMARKS.md.)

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
