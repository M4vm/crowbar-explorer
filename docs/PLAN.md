# Crowbar Explorer: plan

## Goal

A Windows file explorer that feels instant: folders open in milliseconds, search across
every drive is immediate, and the UI never stutters, even with 500k files in one folder.

## Where the speed comes from

| Technique | What it gives |
|---|---|
| `NtQueryDirectoryFile` / `FindFirstFileExW` with large buffers | Hundreds of entries per syscall, no per-file metadata calls |
| Streaming results in batches | First rows on screen within milliseconds |
| Parallel work-stealing walker | Fast recursive folder sizes |
| MFT read via `FSCTL_ENUM_USN_DATA` | Index millions of files in seconds (needs admin) |
| USN change journal | Keep the index current without rescanning |
| IoRing (Win 11) / IOCP | Batched async reads for previews and hashing |
| Cached listings validated by the USN journal | Instant back-navigation |

## Where the GPU helps

- **Rendering** (wgpu on DirectX 12): virtualized list, cost independent of file count.
- **Thumbnails**: GPU image decode and downscale, video frames via Media Foundation,
  BC7-compressed texture cache.
- **Search (after v1)**: fuzzy scoring of millions of names per keystroke in a compute
  shader (measured in v1.1: kept on the CPU).
- **Not** for loading files or building the index: those are disk- and syscall-bound.

## Architecture

```
            +------------------------------+
            |  app (GPU UI thread)         |  wgpu + egui, reads snapshots only
            +------------------------------+
               ^ listings    ^ textures     ^ search hits (named pipe)
   +-------------+   +-------------+   +------------------------------+
   | fs-engine   |   | thumbs      |   | helper (elevated service)    |
   | listing,    |   | WIC, video, |   |  index: MFT + USN journal    |
   | watching,   |   | shell, BC7  |   |  fallback: "Run as admin"    |
   | file ops    |   | disk cache  |   |                              |
   +-------------+   +-------------+   +------------------------------+
               \           |              /
                +----------------------+
                |  NTFS volume (disk)  |
                +----------------------+
```

The helper keeps the main window unelevated, so drag and drop from other apps keeps
working (Windows blocks drag and drop from normal apps into elevated windows).

## Roadmap (estimate)

| Phase | Weeks | Content |
|---|---|---|
| 1 Listing benchmark | 1–2 | Compare listing APIs on 100k files, pick the fastest |
| 2 GPU UI | 3–4 | Window, virtualized list, streamed loading, sorting |
| 3 File operations | 5–6 | Recycle Bin, drag and drop, context menus (COM, often runs over) |
| 4 Index + search | 7–9 | MFT index, elevated helper, admin mode, live search |
| 5 GPU thumbnails | 10–12 | BC7 cache, grid view, preview pane (decode stayed on the CPU: faster, see BENCHMARKS) |

v1 (phases 1–5) is done: docs/BENCHMARKS.md has the numbers for each phase.

After v1, in order:

- **v1.1 search wins + the mockup's look**, in this order:
  1. Instant folder sizes, with size bars in the details view: **done** (sizes from
     each file's MFT record, 1.5 s for C:; numbers in BENCHMARKS, "Folder sizes from
     the index"). Pipe protocol 2: the service is reinstalled
  2. Look: **done**: nav pane (Quick access, drives with usage bars, Recent changes),
     slim Home/Share/View command bar, follows Windows light/dark mode and accent
     colour (numbers in BENCHMARKS, "The look"). Pipe protocol 3: the service is
     reinstalled
  3. Material icons: **done**: Material Icon Theme's icon for each file type and
     folder name; a folder holding a project (`Cargo.toml`, `package.json`, `.git`...)
     shows its language, found from the index's names (no disk reads; 3.0 ms more per
     sizes answer on C:). Pipe protocol 4
  4. Command palette, Ctrl+P: **done**: every command-bar action, navigation, views,
     panes, theme, Quick access, drives, recent changes and typed paths, matched by
     letters in order (at most 0.08 ms a frame for 100 entries)
  5. Fuzzy name search: **done, on the CPU**. The GPU scored 3x faster on selective
     queries (2.6 vs 8.5 ms on C:) but slower on one letter (19.5 vs 12.5 ms), and
     would need the GPU in the SYSTEM service and 127 MB of video memory kept in step
     with the journal. On the CPU, letters in order are checked first, so a search
     costs 2.7 ms more than before on C: and nothing more on E:
  6. Saved searches as folders, shown in the nav pane: **done**: Ctrl+S or Home →
     Save search while results are shown; a click opens the search again in its
     folder or on all drives; right-click removes it. Read and written on a thread of
     its own (`saved-searches.txt` in %LOCALAPPDATA%), never on the UI thread
- **v1.2 file handling** (done):
  1. Copy queue (pause/resume/verify): **done**. Paste and drop copy or move through
     a queue docked at the bottom, one job at a time, on a thread of its own:
     `CopyFileExW` per file (small files 4 at a time, 1 on a hard disk), pause and
     cancel inside its progress callback, an optional read-back check of each copy.
     Faster than Windows' copy on both drives measured (docs/BENCHMARKS.md, "Copy
     queue")
  2. "Who's locking this file?" (Restart Manager API): **done**. Right-click → Who's
     using it?, Home bar, palette, and the copy queue's files in use. Restart Manager
     names the programs holding files; folders are asked for the processes holding
     them (`FileProcessIdsUsingFileInformation`), which finds a terminal open there.
     Show, Close (WM_CLOSE) and End task (checked against the process's start time).
     Off the UI thread, in batches with progress and Stop: under C:\Windows Restart
     Manager takes about 8.5 ms a file (docs/BENCHMARKS.md, "Who's using it")
  3. Batch rename with regex: **done**. F2 on several items (or the palette): Find
     and Replace as text or regex, name/extension/both, case, `{n}`/`{n:3}` counters
     and `{name}`; live preview on a worker thread with the problems marked (taken,
     duplicate, invalid, reserved); renames that swap or chain go through temporary
     names, never overwriting; Undo in the window (docs/BENCHMARKS.md, "Batch rename")
  4. Archives as folders: **done**. ZIP (deflate, deflate64, LZMA, XZ) through the `zip`
     crate, TAR and .tar.gz/.tgz through `tar` + `flate2`; an archive-aware `Lister`, so
     paths go on inside an archive and the breadcrumb, history and sorting just work.
     Read-only: open extracts to a temporary folder, Copy extracts then uses the
     clipboard, Extract all makes a folder beside it. The index is read once and kept
     for 8 archives (docs/BENCHMARKS.md, "Archives as folders"). Then 7z (`sevenz-rust2`,
     Rust: LZMA/LZMA2, PPMd, BZip2, Deflate, BCJ) and RAR 1.5–5 (`unrar-ng`, RARLAB's
     UnRAR built from its C++ source). No passwords yet
- **v1.3**: tabs + split panes (GPU semantic search was dropped)
  1. Tabs + split panes: **done**. A `Pane` holds one folder view (listing, watcher,
     history, selection, search, view); a tab holds one or two. The focused pane is
     swapped into the app, so every command works unchanged; each frame every pane's
     listing, watcher and sorting is served, the thumbnails of all panes drawn are
     asked for at once, and the drop target knows each pane's area. Ctrl+T/W/Tab/1-9,
     F3, F6, Ctrl+Enter (docs/BENCHMARKS.md, "Tabs and split panes")
  2. Tabs polish: **done**. Tabs are remembered between runs (`tabs.txt`: each
     pane's folder, view and sort, the focus, the tab shown; read while the window
     opens, written on a thread as they change; only a window started without a
     folder keeps them). Drag a tab to move it; a middle click or right-click → Open
     in new tab opens a folder behind; Shift+F5 / Shift+F6 copy or move the selection
     into the other pane through the copy queue
- **v1.4**: done (not planned as a whole; steps as asked)
  1. Dark menus + selection box: **done**. Windows' right-click menu, its submenus and
     the shell's dialogs (confirm, progress) follow the app's dark or light look
     (uxtheme's `SetPreferredAppMode` + `FlushMenuThemes`, ordinals 135/136, as
     Explorer does; nothing if they are missing). A press on empty space, or on a
     details row away from its name, draws a box that selects what it touches (Ctrl
     toggles, Shift adds), kept in content coordinates so the list scrolls under it
  2. The mockup's look: **done**. One grey for the bars and the list, a darker title
     row whose shown tab runs into the command bar, folders on tabs; Home/Share/View
     menus and text buttons, Command palette and Dual pane on the right; outlined
     address and search boxes, the scope inside the search box; a drop-down of quick
     matches while typing (the folder's names in memory, all drives from the index,
     saved searches), Enter for every result; lines between rows instead of stripes;
     nav pane with stars, drive free space, Activity; preview with name and quiet
     lines; the copy queue folded to one line; Segoe UI Semibold for emphasis
  3. Settings remembered: **done**. Theme, Material icons, Verify copies, nav and
     preview panes in `settings.txt`, read on a thread while the window opens and
     written on one when they change (the tabs' reader and writer, now shared in
     `keep.rs`). Not read by `--scroll-bench`; flags set a run only
  4. The window remembered: **done**. Its place through Windows' own
     `GetWindowPlacement` / `SetWindowPlacement`, set while the window is still
     hidden (eframe shows it after the first frame), so it opens where it was
     with no jump; the nav and preview panes' widths
  5. Network timeout: **done**. A network folder (share path, or a letter
     mapped to one) that sends nothing for 15 s fails with "\\server\share did
     not answer in 15 s"; its stuck thread is left to end on its own. Any
     folder still empty after 2 s says what it waits for; a folder that
     failed shows Try again, which lists it again in place
- **v1.5**: done (steps as asked)
  1. A new look: **done**. Graphite neutrals and one signal-orange accent;
     selection as a neutral fill with an accent mark; gauges for drive space,
     folder sizes and copy progress; Cascadia Mono for figures and keycaps; the
     preview as a spec sheet. Then every screen in it: dialogs (batch rename,
     who's using it), the palette, the search drop-down, the copy queue
  2. Quick access shows Windows' own pins (`shell:::{679f85cb-...}`, pinned ones
     by `System.Home.IsPinned`), read again after Pin or Unpin; Unpin runs the
     `unpinfromhome` verb on the item inside Quick access
  3. Narrow windows: the command bar folds its buttons into a ⋯ menu as room
     runs out (names, then glyphs only), and the list drops Type, Modified and
     Folder columns in that order before the name gets cut
  4. Undo and redo: **done**. Ctrl+Z / Ctrl+Y across every tab, the last 100
     steps, recorded from what each operation reported item by item: renames
     (also by rules) back, moves back to their old names, copies and new folders
     to the Recycle Bin, deletes back from it by the bin's own Restore
     (`Op::MoveTo`, `Op::Renames`, `Op::Restore`). Permanent deletes are not
     undoable; operations from Windows' right-click menu are not recorded
  5. A faster search drop-down: **done**. It asks the index for 32 paths, not
     10,000 with dates: `rep` 58.5 → 29.6 ms; one letter no longer searches all
     drives (docs/BENCHMARKS.md, "A faster search drop-down"). A quiet status
     line says what worked ("Copied the path", "Undone: …") and fades
- **v1.8** (steps as asked)
  1. Text preview: the preview pane shows a text file's first 64 KB in mono
     (UTF-8, UTF-16, Windows-1252), read on a thread per file, at most one at a
     time per network share, never a cloud-only file; only the lines in view
     are laid out
  2. Open folders in Crowbar (Win+E, folder and drive double-clicks), opt-in,
     with a clean way back. Step 0, keys tested by hand on Windows 11 (HKCU
     only, `target\release\crowbar.exe`, removed after):
     - `Directory\shell` and `Drive\shell` (Default) = `crowbar`, with
       `shell\crowbar\command`: a folder or drive opened by ShellExecute or
       by its default verb (as a double-click runs it, `InvokeVerb`) starts
       Crowbar with its path. `CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\
       shell\opennewwindow\command` with an empty `DelegateExecute`: Win+E
       starts Crowbar with no argument. No sign-out needed
     - Stay with Explorer: `explorer.exe <path>`, `explorer /select,...`, and
       virtual folders (Recycle Bin, This PC), since `Folder` is left alone
     - A drive root comes as `"C:\"`, which Rust reads as `C:"` (the
       backslash escapes the quote): register `Drive` with an unquoted `%1`
       and repair `X:"` when parsing arguments
     - `Directory\shell` and `Drive\shell` already hold other programs' verbs
       (VS Code, WizTree, Take Ownership): the way back deletes only our
       subkey and the default value if it is still ours, never the `shell`
       key. The default value needs `RegDeleteValueW` with no name
       (PowerShell's `Remove-ItemProperty '(default)'` cannot)
     - A default still naming `crowbar` with its subkey gone is harmless:
       folders open in Explorer
     - The exe gone (moved, uninstalled): a double-click shows "Application
       not found" and the folder does not open, hence the uninstaller hook
       and the stale-key check
     - After the way back, both `shell` keys matched their backups and Win+E
       opened Explorer's Home again
     - Not tried with a real mouse: double-clicks in an Explorer window and
       on the desktop (the same default verb was run through the shell)

     Built in steps, each checked on the real HKCU and put back after:
     1. `explorer_default.rs`: the keys over a small `Hive` trait (tests in
        memory, one ignored test on a scratch HKCU key); turning off removes
        only ours; status On / Off / Elsewhere (another copy) / Partial, and
        another program's default named before it is replaced
     2. Arguments: `X:"` repaired; `::{CLSID}`, `shell:` and Explorer's
        switches (`/select,`, `/e,`, `/root,`, `/n`) handed to explorer.exe,
        and Crowbar exits
     3. `crowbar --set-explorer` / `--unset-explorer`, no window, the
        registry read back after
     4. View menu and palette: "Open folders in Crowbar" (asks before turning
        on), "Open in File Explorer"; registry work on a thread; the registry
        is the only record (nothing in settings.txt)
     5. Keys naming a Crowbar that is gone, or half there: the status bar
        offers Fix and Turn off
     6. The uninstaller runs `--unset-explorer` (as the account uninstalling:
        another account's keys stay); test-install.ps1 checks both install
        modes, in CI
     7. Docs: GUIDE.md "Open folders in Crowbar", README

     Checked after: the switch clicked through in the app (Win+E opened
     Crowbar); real mouse double-clicks on a desktop folder and on a folder
     in a File Explorer window each started Crowbar with the whole path
     (both names with a space); the install test in CI passed both install
     modes, keys set and then gone after each uninstall. One window
     for many folders came later (below)
- **v1.9** (steps as asked)
  1. Details columns resize under the pointer: Name, Date modified and Type
     keep widths of their own, Size takes what is left and stays in view
  2. Linux right-click menu, drawn by the app, with Open with, terminal,
     compress and extract; files on the desktop clipboard both ways; Quick
     access pins as GTK bookmarks; a Properties window
- **v1.10** (Linux, steps as asked)
  1. The trash in the app: a row in the nav pane, Restore, Delete
     permanently, Empty Trash; other disks' trashes too
  2. Folder sizes by walking the folders shown, local disks only
  3. The desktop's icon theme when Material icons are off, found by
     shared-mime-info type: 0.04-1.2 ms an icon with Breeze
  4. Open as root: a second window through `pkexec` for a folder the user
     may not list; it starts no programs
  5. Mounted disks and USB sticks in the nav pane, with their space. Later:
     drives not mounted yet, network shares
- **v1.11** (Linux, the gaps to Windows)
  1. Who's using it, from `/proc`; signals through a pidfd after comparing
     the process's start time
  2. RAR: UnRAR unpacks into memory only and the app writes the files
  3. Drag and drop: inside the app by its own drawing; with other programs
     through a second `wl_data_device` on winit's connection, and XDND
  4. Thumbnails by `.thumbnailer` programs, ffmpeg and pdftoppm, in `bwrap`
  5. An index in the app's own process (`crates/index/src/local`): walked,
     saved, then kept current by inotify and a rescan every 20 minutes
     (docs/BENCHMARKS.md, "The index on Linux")
  6. Disks to mount and network folders in the nav pane; the desktop's
     accent, dates and icons by name; the window's size
  7. New file in the right-click menu, with the Templates folder
- **v1.12** (Linux, steps as asked)
  1. Properties with Dolphin's four tabs, edits written on OK; permissions
     change through a descriptor (`O_PATH`), never following links
  2. Programs that may be executed start from the app after a question, as
     KDE's `xdg-open` refuses them; scripts ask whether to run or open
- **v1.12.1**: the selection box in details fixed (the list's visible part
  measured from the table's body; the scroll offset kept when the columns change)
- **v1.13**: **search filters**: `size:`, `modified:`, `type:`, `ext:`; dates in the
  index, pipe protocol 5 (docs/SEARCH_FILTERS.md; numbers in BENCHMARKS, "Search
  filters"). To do: measure on Windows
- **Quick filter and filters to click** (v1.13): `/` narrows the list on the UI thread
  from the names in memory (BENCHMARKS, "Quick filter"); rows are hidden, flat indices stay,
  so sorting, refreshes and the selection work unchanged (`folder.rs`, `Narrow`). A click in
  the search box offers the search filters as buttons (`ui/filter_deck.rs`)
- **"What's eating my disk?"** (v1.13): a treemap as a third view of a folder
  (`View::Map`), so going into a folder is ordinary navigation. The index picks the
  6,000 largest items below it in one pass (`index/src/map.rs`; pipe message 7, still
  protocol 5); without an index the folder is walked once and the walk kept
  (`fs_engine::size_tree`, `app/src/disk_map.rs`). Drawn as one mesh
  (`ui/disk_map.rs`). While it shows, nothing in the list is selected, so no key acts
  on what cannot be seen. To do: measure on Windows
- **v1.14**: **one window for many folders**: a second start hands its folder to the
  running Crowbar and ends (`app/src/one_window.rs`): a named pipe on Windows, a socket in
  `$XDG_RUNTIME_DIR` on Linux. Claimed before the window opens, so several folders opened
  at once still make one window; another window takes over when the owner closes. Root and
  administrator windows stay apart. Tried by hand on Windows
- **v1.15**: the fixes and speed-ups from the audit of v1.14.0 ([AUDIT.md](AUDIT.md)): file
  safety, freezes, the index service, display bugs, less work in the background. Search
  results carry sizes and dates (protocol 6). To do: try the Windows parts by hand
- **v1.16**: the Recycle Bin opens in the app on Windows (`fs-engine/src/recycle_bin.rs`),
  restoring and emptying tried by hand; the window is drawn only for news
  ([BENCHMARKS.md](BENCHMARKS.md), "Frames only for news")
- **"Show in folder" on Linux** (not released): `crowbar --file-manager` answers
  `org.freedesktop.FileManager1` on the session bus and starts `crowbar --select <file>`
  (`app/src/file_manager.rs`). The packages bring no service file, as which of several in
  `/usr/share` wins is not defined: "Open folders in Crowbar" writes one for the user
- **Next** (planned, not started; one branch a step, in this order):
  - **Dragging out of archives** (refused now; Ctrl+C already unpacks). Always a copy
    1. Drops inside Crowbar (the other pane, a folder row): unpacked straight into the
       target folder with `archive::extract`, no temporary copy. `Dropped` gets an
       "extract" case, `Purpose` a "to this folder" one
    2. To other programs on Linux: a target may read the file list while the pointer
       hovers, so the files must exist before the desktop gets the drag. Unpacked to the
       temporary folder while the app holds the drag, then handed over; the label shows
       progress. Small selections start at once, over about 100 MB only when the
       pointer leaves the window
    3. To other programs on Windows: paths in the temporary folder, unpacked on a worker
       thread when the button is released, before the target gets the drop, with a
       progress window and Cancel. Needs our own drag source and data object: the main
       risk, so a prototype first

    Temporary files stay after a drop (the target may still be reading them); the
    one-day clean-up of `archive::temp_folder` takes them
  - **Duplicate finder**
    4. Search and hashing. The index finds files of 1 MB or more that share a size, most
       reclaimable space first (a new pipe message, protocol 7: the service is updated
       with the app). Drives without an index are walked, with a higher limit than the
       size map's 2,000 named files a folder. Then `fs-engine/src/duplicates.rs`: the
       first and last 64 KB hashed, and the whole file (SHA-256) only where those match;
       off the UI thread, with progress and Stop. Attributes are checked before opening:
       cloud-only files are never read. Links are skipped, hard links count as one file.
       `crowbar-bench` timings on Linux and Windows
    5. The view and deleting. Opened like the size map (a drive's or folder's right-click
       menu, the palette): groups with paths, dates and reclaimable space; "Keep newest",
       "Keep oldest", "Keep the ones in this folder". Nothing ticked at first; system and
       program folders left out by default. One copy in each group always stays; files are
       checked again just before deleting, and changed ones skipped. Deletes go to the
       Recycle Bin, so undo works. To check first: what Windows does with files too big
       for the bin, or on drives without one (never silently deleted for good). On btrfs
       copies can share disk space: say "up to" for the space freed
- **Open ideas**:
  - Archives with passwords: ask for it (they are refused now)
  - **Compare and sync the two panes**: mark what is missing, newer or different on
    each side, then send the chosen files to the copy queue
  - Undo for operations chosen in Windows' right-click menu
  - Search from the last keystroke's matches in the service (below 16 ms)

## UI

Default layout "Familiar+" (Windows 10, modernized): tabs in the title bar, slim
Home/Share/View command bar, breadcrumb address bar with per-segment dropdowns,
instant search with grouped results, nav pane (Quick access, drives with usage bars,
Saved searches, Recent changes), details view with folder-size bars, preview pane,
copy queue docked at the bottom, status bar with index status.

Dual-pane mode (F3): two tabbed panes, F5 copy / F6 move to the other pane, expanded
copy queue, F-key bar.

Follows Windows light/dark mode and accent colour. Segoe UI. Smooth Ctrl+scroll
thumbnail zoom.

## Pitfalls to remember

- MFT access needs admin: the helper service handles it.
- Network drives and OneDrive placeholders: timeouts everywhere; never read cloud-only
  files.
- Long paths and Unicode: `\\?\` prefixes, keep paths as UTF-16 internally.
- Shell integration (icons, context menus, "Open with") is COM-heavy and takes longer
  than the fast parts.

## Name

Working name **Crowbar Explorer**. `crowbar` on crates.io is taken (AWS credentials tool),
and a Half-Life modding tool is also called Crowbar, so use the full name and
`crowbar-explorer` for packages. Run a trademark search (EUIPO, USPTO) before a public
release.
