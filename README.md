# Crowbar Explorer

A fast, GPU-rendered file explorer for Windows, written in Rust.
Status: v1 is done; v1.1 is under way: folder sizes are done (every folder's total
in the Size column, with bars, kept current by the index), and so is the mockup's
look (nav pane with Quick access, drives and Recent changes; Home/Share/View
command bar; Windows' light/dark mode and accent colour), and Material icons
(each file type and folder name its own icon; project folders show their
language), the command palette (Ctrl+P), fuzzy name search and saved searches: v1.1 is done. v1.2 is done too: the copy queue
(pause, resume, verify), "who's using this file?", batch rename and archives as folders.
v1.3 is done too: tabs and split panes, remembered between runs. v1.4 is done: a selection box,
Windows' menus and dialogs in dark mode, the look of the design mockup (tabs with folders,
menus on the command bar, a search drop-down, a folded copy line), settings and the
window's place remembered, network folders that give up after 15 s. v1.5 is done: a
new look (graphite with one signal-orange accent, gauges, mono figures), Quick access
with Windows' own pins, narrow windows that fold the command bar, undo and redo of file
operations (Ctrl+Z / Ctrl+Y), and a search drop-down twice as fast. Done: Phase 1
(listing), Phase 2 (GPU UI, p99 frame time 2.4–2.7 ms scrolling 100k rows), Phase 3
(file operations, drag and drop, the shell's right-click menu, live updates), Phase 4
(search across all drives in about 20 ms, from an index kept by a small Windows
service) and Phase 5 (thumbnails: a grid view, a preview pane, Windows' type icons;
a folder seen before shows its thumbnails in about 0.1 s).
Numbers: docs/BENCHMARKS.md. Roadmap: docs/PLAN.md.

## Install

From [Releases](https://github.com/M4vm/crowbar-explorer/releases):

- **Windows**: `CrowbarExplorer-<version>-setup-x64.exe`. "For everyone" installs into
  Program Files and can add the index service (instant search on every drive); "Just
  for me" needs no administrator. Uninstall from Settings → Apps; it asks whether to
  remove your settings too. Silent: `/VERYSILENT /ALLUSERS /TASKS=indexservice`.
- **Ubuntu / Debian**: `sudo apt install ./crowbar-explorer_<version>-1_amd64.deb`;
  `sudo apt remove crowbar-explorer` to uninstall.
- **Other Linux**: unpack `crowbar-explorer-<version>-linux-x86_64.tar.gz`, run
  `./install.sh` (into `~/.local`) or `sudo ./install.sh --system` (into `/usr/local`);
  `crowbar-explorer-uninstall` removes it (`--purge` also your settings, kept in
  `~/.local/share/crowbar-explorer`). Linux lacks the Windows-only parts: the shell's
  right-click menu, the index service, Windows' thumbnails and fonts.

The packages are built, installed and uninstalled by `.github/workflows/release.yml`;
pushing a `v*` tag publishes them (`packaging/` holds the scripts).

## One-time setup (Windows)

1. **Visual Studio Build Tools** with the "Desktop development with C++" workload
   (Rust's MSVC toolchain needs the linker and Windows SDK):
   `winget install Microsoft.VisualStudio.2022.BuildTools`
   then open the Visual Studio Installer, choose Modify, and tick
   "Desktop development with C++".
2. **Rust**: `winget install Rustlang.Rustup`, open a new terminal, then
   `rustup default stable-x86_64-pc-windows-msvc`.
3. **Git for Windows** (lets Claude Code use Git Bash): `winget install Git.Git`
4. **Claude Code** (PowerShell): `irm https://claude.ai/install.ps1 | iex`
   Open a new terminal and check with `claude --version`.
   Needs a Pro, Max, Team, Enterprise or Console account.
5. Optional: VS Code with the rust-analyzer extension.

## Start

```powershell
cd crowbar-explorer
cargo test --workspace
cargo run --release -p crowbar-bench -- --make-fixture fixtures\100k 100000
cargo run --release -p crowbar-bench -- fixtures\100k
claude
```

In Claude Code, follow docs/PROMPTS.md, starting with prompt 0.

## Using it

`cargo run --release -p crowbar-app -- [folder]` opens the folder (your home folder
without one; `--grid` starts in the thumbnail grid; `--theme light` or `--theme dark`
overrides Windows' mode; `--windows-icons` starts with Windows' icons instead of the
Material ones). It follows Windows' light/dark mode and accent colour,
also when you change them. It works like Explorer:

| | |
|---|---|
| Open | double-click or Enter (folders open in place, files in their program) |
| Navigate | Alt+Left / Backspace, Alt+Right, Alt+Up, mouse back/forward buttons; Ctrl+L or Alt+D to type a path |
| Select | click, Ctrl/Shift+click, arrows, PgUp/PgDn, Home/End, Ctrl+A, type a name; or press on empty space (in details, anywhere on a row but its icon and name) and drag a box over the files: Ctrl toggles what it covers, Shift adds it, and the list scrolls when you drag past its top or bottom |
| Files | F2 rename, Del to Recycle Bin, Shift+Del permanently, Ctrl+Shift+N new folder |
| Undo | Ctrl+Z takes the last file operation back, Ctrl+Y (or Ctrl+Shift+Z) does it again; also at the top of Home ▾ ("Undo rename") and in the palette. Renames (also by rules) go back, moves return to their old folder and name, copies and new folders go to the Recycle Bin, deletes come back from it. One history for every tab, the last 100 steps. Not undoable: Shift+Del, and what you run from Windows' right-click menu (Windows does those) |
| Clipboard | Ctrl+C / Ctrl+X / Ctrl+V, working with Explorer both ways |
| Right-click | Windows' own menu (Open with, Send to, Properties, your extensions); Shift for more; Shift+F10 or the menu key from the keyboard. The menu and the shell's dialogs (delete, progress) follow the app's light or dark look |
| Copy queue | pasting or dropping files to copy or move them puts the job in a queue docked at the bottom: progress, speed and time left; pause, resume or cancel each job; "Verify copies" reads each copy back and compares it. Jobs run one after another. Nothing is overwritten: a name taken gets " (2)", a copy into its own folder " - Copy". Problems (a missing or locked file) are listed and the rest is copied; Retry hands the files that failed to Windows' copy. Folded, the queue is one line (the job running, its bar, speed and time left, Pause, Show queue); Show queue opens the list. Closing the app cancels a running job (files already copied stay) |
| Archives | ZIP, 7z, RAR, TAR and .tar.gz/.tgz files open like folders (double-click, Enter, or a path typed into the address bar, such as `C:\photos.zip\2024`). Read-only: opening a file in one extracts it to a temporary folder first; Copy (Ctrl+C) extracts the selection and then puts it on the clipboard, to paste anywhere; Extract all (Home bar, or the palette, inside an archive or with archives selected) unpacks into a new folder beside it and goes there. Nothing is overwritten, nothing is written outside that folder, and online-only (cloud) archives are not read. Password-protected archives say so and are not opened. Reading a file late in a large "solid" 7z or RAR unpacks what comes before it |
| Batch rename | F2 (or Home → Rename, or right-click → Rename) with several items selected opens the batch rename window: Find and Replace as text or a regular expression (`$1` is a group), in the name, the extension or both, then lower/UPPER/Title case. In Replace, `{n}` counts in the order shown (`{n:3}` → 001, from any number) and `{name}` is the old text. A live preview shows every new name and marks the ones that can't be used (taken, the same as another, characters Windows refuses, reserved names); those stay as they are. Names that swap or chain rename through a temporary name, nothing is ever overwritten, and Undo puts the old names back |
| Who's using it | right-click → Who's using it? (or Home → Who's using it, or the palette) lists the programs that have the selection open: each with Show (its window to the front), Close (as its X button does, so it can ask to save) and End task (after a second click; never for parts of Windows or this window). A folder is checked with what is inside it (up to 20,000 items), including a terminal whose current folder it is. A copy that fails on a file in use names the program, with the same button |
| Drag and drop | to and from Explorer, the desktop and other programs; onto a folder row to drop inside it; Ctrl copies, Shift moves |
| Refresh | automatic when the folder changes; F5 by hand |
| Search | Ctrl+F or Ctrl+E, then type: a drop-down shows the best matches in this folder, on all drives (from the index, with how long it took) and among saved searches; click one, or Up/Down then Enter, to open it. Every drive is searched from the second letter on. Enter alone shows every result in the list, searching the open folder and below or every drive ("this folder" / "everywhere" inside the box switches); Esc or Back returns to the folder. Names holding your words come first; then names holding their letters in order ("crwexp" finds crowbar-explorer). `*` and `?` match whole names (`*.dll`) |
| Views | View ▾ on the command bar; Ctrl+Shift+1 / 2 / 3 for extra large, large and medium icons, Ctrl+Shift+6 for details; Ctrl+scroll to zoom |
| Preview | on at the start; Alt+P or View ▾ → Preview pane: a large picture, the name, its type and size, when it was modified and its folder |
| Command palette | Ctrl+P (or Ctrl+Shift+P): type a few letters of any command, place or recent file ("nf" finds New folder, "dow" Downloads) or a path (`C:\Windows`); arrows, Enter, Esc. Commands used lately come first |
| Nav pane | Quick access (Windows' own pins: right-click a folder → Pin to Quick access; right-click a pin → Unpin), drives with usage bars and their free space (red past 90%), Saved searches, and under Activity, Recent changes: a click unfolds the last 8 files you changed, from the index; a click on one opens the folder with the file selected. View ▾ → Navigation pane hides it |
| Saved searches | While results are shown, Ctrl+S (or Home → Save search) keeps the search in the nav pane; a click opens it again, in its folder or on all drives, after a restart too. Right-click → Remove. Also in the command palette ("saved …"). Kept in `%LOCALAPPDATA%\Crowbar Explorer\saved-searches.txt` |
| Tabs | in the title row: Ctrl+T opens a new tab on the folder you are in, Ctrl+W (or Ctrl+F4, its x, or a middle click) closes one (the last closes the window), Ctrl+Tab / Ctrl+Shift+Tab move between them, Ctrl+1 to 8 pick one and Ctrl+9 the last. Drag a tab to move it. A middle click on a folder (in the list or the nav pane) opens it in a new tab behind this one; so do right-click → Open in new tab and, for the selected folders, Ctrl+Enter. Each tab keeps its own folder, history, selection, search, view and scroll. Started without a folder, Crowbar opens the tabs (and splits) it had when it last closed, each with its view and sort, kept in `%LOCALAPPDATA%\Crowbar Explorer\tabs.txt`; started on a folder (`crowbar C:\x`), it opens just that one and leaves the kept tabs alone |
| Split panes | F3 puts a second pane beside the one you are in (`crowbar --split` starts so), each with its own address bar and search; F3 again closes the other one. Click a pane, or F6, to give it the keys: the accent line marks it, and the command bar, preview and status bar follow it. Shift+F5 copies the selection into the other pane's folder and Shift+F6 moves it (also right-click, Home and the palette), through the copy queue; or drag files from one pane to the other (Ctrl copies), or onto a folder row there |
| Window | its own title row: the logo and the tabs, then room to drag the window (Snap works; double-click maximizes), and minimize, maximize and close on the right. The edges resize it; Windows 11 rounds its corners |
| Command bar | Home ▾, Share ▾ and View ▾ menus (every command, with its keys), then New folder, Cut, Copy, Paste, Rename and Delete (and Extract all, Save search when they apply); on the right, Command palette (Ctrl+P) and Dual pane (F3). Refresh is F5. In a narrow window the buttons shrink to their icons, then fold into a ⋯ menu, and the list hides Type, Modified and Folder columns, in that order |
| More keys | Alt+Enter properties (of the selection, or the folder); Ctrl+Shift+C copies the selection's paths |
| Icons | Material Icon Theme's icons: one per file type (about 1,400 extensions and 2,000 file names) and per folder name (`src`, `docs`, `node_modules`...); programs, shortcuts and types it does not know keep Windows' icon. A folder holding a project shows it: Rust (`Cargo.toml`), Node (`package.json`), Python, Go, Java, Unity, Godot, Git as their own folder icons; .NET, C++, Visual Studio and Roblox (Rojo) as a mark in the corner. Found from the index's names, nothing read from disk. View → Material icons turns them off |
| Folder sizes | the Size column shows each folder's total and a bar, from the index (helper installed, or run as administrator); sort by Size to find what takes the space |
| Network folders | listed on a thread like any other; after 2 s with nothing to show the list says what it waits for ("Waiting for \\\\server\\share · 5 s"), and a share that sends nothing for 15 s is given up on with a message and a Try again button (F5). The window never waits on the network |
| Status bar | the count and selection, then the last error in red (until the next command), or what just worked in grey ("Copied the path", "Undone: rename of “a.txt”"), fading after 3 s |
| F12 | frame times and the last right-click menu's build time |
| Settings | remembered between runs, whatever folder the app opens on: the theme (palette → Theme), Material icons, Verify copies, whether the navigation and preview panes are shown and how wide they are, and where the window was (size, place, maximized; a window left on a monitor that is gone comes back on screen). Kept in `%LOCALAPPDATA%\Crowbar Explorer\settings.txt`; `--theme` and `--windows-icons` apply to that run only |

## Search and the index helper

Search works without setup: it walks the open folder, which takes seconds on a
big folder. For instant search everywhere, install the index helper once. It is
a small Windows service (`CrowbarIndex`, runs as SYSTEM) that reads the file
names of your fixed NTFS drives from the MFT and keeps them current. Only your
Windows account can ask it anything, and only for names.

- **From the app:** click "Index all drives (one admin prompt)" in the status
  bar and approve the prompt.
- **By hand**, from an administrator terminal:
  `target\release\crowbar-helper.exe install`
  It copies itself to `C:\Program Files\Crowbar Explorer`, keeps its index and
  `helper.log` in `C:\ProgramData\Crowbar Explorer`, and starts with Windows.
  The first start reads each drive: 5 s for 2.4M files on an SSD when Windows
  has the MFT cached, 30 s right after a reboot, longer on a hard disk (74 s for
  1M files here). Later starts load the saved index in under a second.
- **Check it:** `crowbar-helper status` and `crowbar-helper search <text>`.
- **Remove it**, from an administrator terminal:
  `"C:\Program Files\Crowbar Explorer\crowbar-helper.exe" uninstall`
  This stops and deletes the service, its copy in Program Files and its index.
- **Try it without installing:** `crowbar-helper run` in an administrator
  terminal does the same work until Ctrl+C.

Search results can show names inside folders your account cannot open, as
Everything's service does. Without the helper, "Restart as administrator" in
the status bar indexes inside the app instead; dropping files from other
programs into an administrator window does not work.

## Layout

```
CLAUDE.md          project guide Claude Code reads every session
docs/PLAN.md       architecture, roadmap, UI, pitfalls
docs/PROMPTS.md    prompts to paste into Claude Code, phase by phase
crates/fs-engine   listing backends, background streaming, folder sizes, file operations
crates/bench       benchmark CLI
crates/app         GPU UI (eframe/egui on wgpu, DirectX 12)
crates/index       MFT index, USN journal, search, the helper's pipe protocol
crates/helper      the CrowbarIndex Windows service (install, uninstall, run)
crates/thumbs      thumbnails: WIC, Media Foundation, shell providers; BC7 disk cache
assets/            app icon sources and the .ico built into crowbar.exe
```

## Credits

File and folder icons: [Material Icon Theme](https://github.com/material-extensions/vscode-material-icon-theme)
(MIT, `assets/material-icons/LICENSE`); the idea of marking project folders by
what they hold comes from [Iconizer](https://github.com/NexusOnePlus/Iconizer).
