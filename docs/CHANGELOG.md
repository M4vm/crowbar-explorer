# Changelog

Each version's detail, with the numbers behind it, is in [PLAN.md](PLAN.md) and [BENCHMARKS.md](BENCHMARKS.md).

## 1.7.1: a new icon, fixes from a code review

- **A new app icon**: a flat orange folder with a thick red crowbar in front, in the window, the taskbar, the installer, the Linux menus and the README
- **Fixes from a code review**: Linux thumbnails of very large photos (over 20 MP) are made two at a time, so a folder of them no longer takes a picture's worth of memory per core; a network drive that stops answering keeps one waiting thread, not a new one every 30 s; on Linux, Del moves files with very long names (over 245 bytes) to the trash instead of failing; two Linux thumbnail writes of the same picture no longer share a temporary file

## 1.7.0: thumbnails on Linux, new versions

- **New versions**: once a day the app asks GitHub for the newest release, and the status bar says when one is out (click for the release page, ✕ to hide it); "Updates" in the command palette checks now or turns it off
- **Linux thumbnails**: pictures (JPEG, PNG, GIF, WebP, BMP, TIFF, ICO) decoded by the app; videos, PDFs and documents from the desktop's shared thumbnail cache (`~/.cache/thumbnails`), which the app also adds its picture thumbnails to; its own thumbnail cache now works on Linux (`~/.cache/crowbar-explorer`)

## 1.6.0: Linux catches up

Packages for Windows, Ubuntu/Debian (`.deb`), Fedora (`.rpm`) and other Linux (tarball).

- **Linux**: folders update by themselves (inotify); Del moves to the desktop's trash, and undo brings it back; files open in their default program; the interface icons are drawn from a bundled font
- **Fedora**: an `.rpm` package (`sudo dnf install`), tested in a Fedora container; the Linux packages now name the desktop libraries the app loads
- **MIT license**
- The Name column fills what the others leave, so Size stays in view with the preview open

## 1.5.0: the first release

Installers for Windows (with an optional index service) and Linux (`.deb`, tarball).

- **A new look**: graphite with one signal-orange accent, gauges for drives and folder sizes, mono figures, the preview as a spec sheet
- **Quick access** shows Windows' own pins; pin and unpin from the right-click menu
- **Narrow windows** fold the command bar into ⋯ and drop list columns before names get cut
- **Undo and redo** of file operations (Ctrl+Z / Ctrl+Y): renames, moves, copies, new folders, and deletes back from the Recycle Bin
- **A search drop-down twice as fast** (`rep`: 58.5 → 29.6 ms), and a quiet status line for what worked

## 1.4

- Windows' right-click menu and dialogs follow the dark look; a selection box
- The design mockup's look: menus on the command bar, a search drop-down, a folded copy line
- Settings and the window's place remembered; network folders give up after 15 s

## 1.3

- Tabs and split panes (F3), remembered between runs; drag tabs, middle-click folders into tabs, Shift+F5 / Shift+F6 to the other pane

## 1.2

- A copy queue with pause, resume and verify
- "Who's using this file?" through Restart Manager
- Batch rename with regex, counters and a live preview
- ZIP, 7z, RAR and TAR archives open as folders

## 1.1

- Folder sizes in the Size column, kept current by the index
- The nav pane, command bar, light/dark mode and accent colour; Material icons
- The command palette (Ctrl+P), fuzzy search, saved searches

## 1.0

- **Listing**: `NtQueryDirectoryFile` with 64 KB buffers, 100,000 files in about 40 ms
- **The UI**: egui on wgpu, p99 frame time 2.4–2.7 ms scrolling 100,000 rows
- **File operations**: copy, move, delete to the Recycle Bin, rename, drag and drop, the shell's right-click menu, live updates
- **Search**: every NTFS drive in about 20 ms, from an MFT index kept by a small Windows service
- **Thumbnails**: a grid view and preview pane; a folder seen before shows its thumbnails in about 0.1 s
