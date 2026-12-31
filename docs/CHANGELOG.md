# Changelog

Each version's detail, with the numbers behind it, is in [PLAN.md](PLAN.md) and [BENCHMARKS.md](BENCHMARKS.md).

## 1.17.0: "Show in folder" on Linux

- **"Show in folder" on Linux**: browsers and other programs show a file in Crowbar, selected, when "Open folders in Crowbar" (View menu) is on; it opened in Dolphin or GNOME Files even with Crowbar as the default file manager. The switch is new on Linux, and makes Crowbar the default for folders too
- **`crowbar --select <item>...`** opens the folder the items are in, with them selected
- **Showing a file in a folder not open yet** (from the command palette or "Recent changes" too) scrolls to it; it was selected, but could be out of sight
- **Long file names in the status bar and the copy queue** are cut with "…"; they pushed the index line and the buttons off the window. The whole text shows when you point at it

## 1.16.0: the Recycle Bin in the app, and no work while idle

- **Recycle Bin** (Windows): it is in the navigation pane and the command palette ("Go to Recycle Bin"), and opens in Crowbar like any folder: deleted items with the names they had, and where each was in the preview pane. Restore puts them back; Del deletes for good and Empty Recycle Bin empties it, both after a question. Another drive's bin has a row of its own while there is something in it
- **Less work while nothing happens**: the window is drawn again only when something in it changed. The folder sizes, the recent changes and the index's file count drew it every few seconds even so, which showed as processor load where Windows draws on the processor (no usable graphics card, a virtual machine). The file count in the status bar is now as of the last time the window was drawn
- **Scrolling past many programs or shortcuts** no longer makes the icons of all of them, only of those on screen
- **F12** says what draws the window: the graphics card, or the processor

## 1.15.0: safer files, fewer freezes, and more speed

- **Closing Crowbar during a copy, an extraction or a compression** no longer leaves a cut-off file under its final name
- **Split view**: a click on a menu, the palette or a dialog lying over the other pane runs its command on the pane it belongs to; it could hit the other one's files
- **Selecting**: after a delete, Shift+Down and Shift+click start where you were, not at the top of the list. What a finished paste, extraction or undo made is selected only if you have not selected something else meanwhile. A Ctrl or Shift selection box survives the folder changing under it
- **"Open folders in Crowbar?"** (Windows): Del, Enter and the other keys no longer reach the list behind it
- **Shift+Del on Linux asks first**
- **"Verify copies" on Linux** reads the copy from the disk, not from memory, and a move to another disk deletes the originals only once the copies are written to it
- **Copies on Linux keep their dates, permissions and tags**, and a link stays a link; pipes, sockets and devices are listed as problems (a pipe stopped the queue)
- **Archives**: a `.tar.gz` made of several gzip streams is read to its end; a file packed more than once comes out in its last version; files whose names clash are all kept
- **Copying items of the same name together** (from search results) keeps them apart; folders were merged
- **Undo** only touches what Crowbar itself made, takes moves between disks back on Linux too, and a step that fails twice no longer blocks the older ones. Retry on Linux copies just the files that failed
- **Two windows** keep each other's settings and saved searches
- **No waiting for long walks**: folder Properties, a search without an index, the size map and "Who's using it?" no longer hold up the quick filter, the sorting or the folder sizes; nor does the thumbnail cache's work on the disk
- **Dead network shares on Linux** are given up on after 15 s, and F5 tries again; they no longer hold up the thumbnails, the folder they are mounted in or closing Crowbar. A folder's size leaves out the shares and `/proc` inside it
- **Named pipes on Linux** no longer block thumbnails and the preview
- **Huge pictures on Linux**: one that takes over 600 MB decoded shows an icon (a 10 MB PNG could take 4 GB)
- **Renaming**: scrolling the field out of view cancels it; the keys were dead, and scrolling back renamed the file to what was typed so far
- **Unpinning from Quick access** (Windows) no longer holds up the window
- **Searches in two panes** and the search box's list each get their results; one could wait for ever
- **The index service** (Windows) is found again after it restarts, restarts after an error, no longer ends when 16 windows connect, stops quickly while it reads a drive, tries a failed drive again, frees the memory of deleted files, and indexes drives that come or are unlocked later, USB disks too, and lets go of a disk when Windows is asked to remove it safely. It has the files that changed while a drive was first read, sizes that could not be read at first, and the other name of a hard-linked file. **After the update it reads each drive once more**
- **The installer** (Windows) installs the service for the account signed in, not the administrator whose password was typed; the programs need no Visual C++ runtime; installing again right after an uninstall no longer loses the service at the next restart
- **The index on Linux** watches disks mounted while it runs, and an older listing no longer undoes a newer change
- **Less work in the background**: about half the wake-ups while idle; a folder that never stops changing takes a quarter of the processor time (20,000 files: 70% to 17% of a core), next to none in a hidden tab, which catches up the moment it is shown. Folder sizes and recent changes are asked for only where you see them, in the window you use; spinners no longer redraw the window at the display's full rate
- **Large copy jobs** no longer slow the window (20,000 files: 10 ms a frame), and copies on Linux are faster: small files 1.8 times, large ones 1.4 times; on btrfs and XFS a copy on the same disk is there at once and takes no room at first
- **`*.ext` searches** are about 7 times faster
- **Large folders on Linux** (10,000 files and more, local disks) are listed about twice as fast
- **Sorting huge folders** is 3 to 5 times faster on Linux and takes a fifth of the memory, which is given back ten seconds after the last sort
- **Search results show the sizes and dates of files at once**, from the index, and sort by them without waiting for the disk, which is still asked afterwards and has the last word. The Windows service now also tells the size and date of files in folders you cannot open; the list shows them only until Windows is asked
- **Thumbnails on Linux** take about a quarter of the video memory and disk space, and folders seen before show theirs about four times as fast (x86_64, graphics cards with BC7)
- **The index is written to the disk less**: every 4 hours, on Windows it was every 10 minutes
- **A file deleted while its folder is listed** (Linux) no longer cuts the list short
- **Undo** knows of a copy that ended and was dismissed at once
- **Links to folders on Linux** are folders: they sort, look and open as such, in search results too. A folder that only lets its names be read shows them
- **Finished operations** show in every tab and pane they changed, and what they made is selected in the one they were started in. "Extract all" takes only that one to the new folder
- **The search box's list** opens what you point at, also when the folder changed meanwhile
- **Very long lists** (over some 5,500 files) scroll smoothly to the end; past 262,000 slow scrolling stuck
- **Small windows**: the preview and navigation panes make way for the list, the buttons of batch rename, Properties and "Who's using it?" stay in sight, and the Linux right-click menu scrolls
- **Thumbnails** come back by themselves, or with F5, when a share answers again; files that cannot be read no longer turn them off for their type. Those of search results are made once, and two windows no longer spoil each other's cache
- **Archives on Linux**: extracted programs can be run and links are made, unless they lead out of the folder; what is left out is told. Files opened from an archive go to a folder only you can read
- **"Open with" on Linux** has the default program and those without a menu entry
- **Renames and moves on Linux** never replace anything, a broken link neither; an item that cannot be read no longer keeps its whole folder out of a copy
- **`~` and `~/Docs`** work in the address bar and the palette, which takes `/home/...` too
- **"What's eating my disk?" on Linux** leaves out other disks mounted inside the drive
- **"Who's using it?"** no longer keeps a program that has ended
- **Recycle Bin** (Windows): asks before it deletes for good what does not fit in the bin
- **Show in File Explorer** (Windows) finds paths with a comma, and the uninstaller asks to close Crowbar first
- **Linux desktops**: no busy pointer left over after the start, dropped files stay where you let go on X11, New window and Open as root work after an upgrade, and `install.sh` takes any folder

## 1.14.0: one window for many folders

- **One window for many folders**: a folder opened from another program, or from the desktop with "Open folders in Crowbar" on, comes to the Crowbar already open as a tab, and that window comes to the front; one already open in a tab is shown. The command palette switches back to a window for each
- **New window**: Ctrl+N, or `crowbar --new-window`
- **Shortcut labels** (Ctrl+P, F3 and others) have their text in the middle; on Windows it sat too high

## 1.13.0: search filters, and what's eating my disk

- **What's eating my disk?**: right-click a drive in the navigation pane for a map of its largest files and folders, each as large as its share and coloured by what it is; the worst offenders are numbered and listed. Double-click or scroll to go into a folder, and delete or find a file from the map. Any folder has one: Ctrl+Shift+7. Straight from the index; drives without one are read once
- **Filters to click**: a click in the search box offers filters by kind, size, date and ending, says in words what they find and shows what to type for each; the button with three lines in the box opens them any time
- **Quick filter**: `/` narrows the open folder's list as you type, keeping its order and view; Esc shows everything again. What it hides is never selected
- **Search filters**: `size:>1gb`, `modified:<7d`, `type:image`, `ext:jpg,png` in the search box, alone or with words, in this folder and on every drive; the drop-down offers them while you type, and the command palette has a few ready-made (large files, files changed today)
- **The index knows when files were changed**, for `modified:`. Drives are read again once after the update, and on Windows the index service must be updated with the app (the installer does)
- **The text in the search box and the address bar is centred**: it sat a little too high

## 1.12.1: the selection box in the details view

- **The selection box** appears again when you drag from empty space in the details view; the list scrolled and jumped to another place instead
- **The list keeps its place** when selecting something changes which columns fit beside the preview pane

## 1.12.0: Properties like Dolphin's, and starting programs on Linux

- **Properties on Linux** has the tabs of KDE's Dolphin, and changes things: the name, the default program, permissions (simple, or every bit under Advanced), the group, and for folders everything inside; MD5, SHA1, SHA256 and SHA512 checksums, checked against one you paste; tags, rating and comment, shared with Dolphin
- **Programs start on Linux** when opened, after asking, if they are allowed to be executed; KDE refused them ("launching executables is not allowed in this context"); a script asks whether to run it, run it in a terminal, or open it

## 1.11.0: instant search, drag and drop, RAR and more on Linux

- **Instant search on Linux**: Crowbar keeps an index of the files on your built-in disks, for you only and without admin rights; Recent changes, project badges and folder sizes use it too. Turn it off, and delete it, in the command palette: "Search index"
- **Who's using it on Linux**: the programs that have a file or folder open, with Close and End task; in the right-click menu too. System programs, which only an administrator may look into, are mentioned
- **Drag and drop on Linux**: onto folders and into the other pane, and to and from other programs, on Wayland and X11; the same copy and move rules as on Windows (Ctrl copies, Shift moves, Esc cancels)
- **New file on Linux**: right-click the background → New file: a text document, a Markdown document, an empty file, or a copy of any file in your Templates folder
- **RAR on Linux**: opens as a folder and extracts, split and solid archives too
- **Video, PDF and document thumbnails on Linux**, made by your desktop's thumbnailers, or by ffmpeg and pdftoppm if they are installed; in a sandbox (bubblewrap) without network or your files, and never in a root window
- **Drives on Linux**: disks not mounted yet are listed and mounted by a click; mounted network folders are listed
- **The window's size** is remembered on Linux (Wayland tells no program where its window is)
- **Accent: As the desktop** follows KDE's or GNOME's accent colour
- **Dates on Linux** are in your time zone, not UTC, and written as your language writes them; dates in ZIP archives too
- **README, Makefile** and other files known by name have the desktop's own icons (Material icons off)
- **Submenus** of the Linux right-click menu open beside it; they covered it, so some rows could not be clicked
- Windows' Share is gone from the Linux menus

## 1.10.0: trash, folder sizes, drives and Open as root on Linux

- **Drives on Linux**: the navigation pane lists every mounted disk and USB stick (it showed only `/`), with its usage bar and free space, as on Windows; one plugged in or taken out shows within a few seconds
- **Open as root on Linux**: a folder you may not read offers a second window as root, after the desktop asks for your password (`pkexec`); that window is marked with a red "Root", keeps its own settings and starts no programs
- **The trash on Linux**: a Trash row in the navigation pane, Restore, Delete permanently (asks first) and Empty Trash (asks first); other drives' trashes too
- **Folder sizes on Linux**: shown in the Size column, by walking the folders in the background; local disks only
- **The desktop's own icons on Linux** (Material icons off): folders and file types show the icons of the desktop's icon theme (Breeze, Adwaita and others), instead of the same small outline for everything; the outline, now full size, shows only until an icon is drawn

## 1.9.0: a right-click menu on Linux

- **Right-click on Linux**: a menu of the app's own (Windows keeps its shell menu): Open with (the desktop's programs for the file, from the `.desktop` files and `mimeapps.list`), open in a new tab or a terminal, pin, cut, copy, copy path, copy and move to the other pane, Compress to ZIP, Extract here, Extract to folder, rename, trash, Properties; on the background, Paste, New folder, Refresh, Open terminal here
- **The desktop clipboard on Linux**: files copied or cut in Crowbar paste in Dolphin, GNOME Files and other programs, and the other way round (Wayland and X11); never asked on the UI thread
- **Quick access on Linux** shows the GTK bookmarks; pin and unpin from the menus
- **Properties on Linux** (Alt+Enter): type, location, size (folders totalled in the background), dates, owner, permissions
- **Columns in the details view** (Windows and Linux) resize under the pointer, Name too; Size always stays in view

## 1.8.0: open folders in Crowbar, text preview

- **Open folders in Crowbar** (Windows, opt-in): Win+E and folders and drives opened through Windows start Crowbar; View → Open folders in Crowbar asks first and turns it off again, as do `crowbar --unset-explorer` and uninstalling; only Crowbar's own keys in HKCU are written and removed; a Crowbar that was moved or deleted is offered to be fixed; `--set-explorer` / `--unset-explorer` on the command line; Explorer-only places (`shell:` paths, This PC, `/select`) are handed back to File Explorer
- **Open in File Explorer**: the folder shown, the selected item selected
- **Text preview**: a text file's first 64 KB in mono (UTF-8, UTF-16, Windows-1252), read on a thread per file, at most one at a time per network share, never a cloud-only file; only the lines in view are laid out
- **Pictures in the preview pane again**: the thumbnail atlas had no slot over 256 px, so large previews fell back to the icon; 512 and 1024 px slots added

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
