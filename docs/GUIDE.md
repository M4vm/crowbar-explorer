# Crowbar Explorer: the guide

Everything the app does, in one place. The short version is in the [README](../README.md).

- [Install and uninstall](#install-and-uninstall)
- [Starting it](#starting-it)
- [Getting around](#getting-around)
- [Working with files](#working-with-files)
- [Finding things](#finding-things)
- [Seeing more](#seeing-more)
- [Behind the scenes](#behind-the-scenes)
- [Instant search: the index service](#instant-search-the-index-service)
- [Linux](#linux)

## Install and uninstall

From [Releases](https://github.com/M4vm/crowbar-explorer/releases):

- **Windows**: `CrowbarExplorer-<version>-setup-x64.exe`. "For everyone" installs into
  Program Files and can add the index service (instant search on every drive); "Just
  for me" needs no administrator. Uninstall from Settings → Apps; it asks whether to
  remove your settings too, and folders open in File Explorer again if
  [Open folders in Crowbar](#open-folders-in-crowbar) was on. Silent:
  `/VERYSILENT /ALLUSERS /TASKS=indexservice`.
- **Ubuntu / Debian**: `sudo apt install ./crowbar-explorer_<version>-1_amd64.deb`;
  `sudo apt remove crowbar-explorer` to uninstall.
- **Fedora** (and other RPM systems): `sudo dnf install ./crowbar-explorer-<version>-1.x86_64.rpm`;
  `sudo dnf remove crowbar-explorer` to uninstall.
- **Other Linux**: unpack `crowbar-explorer-<version>-linux-x86_64.tar.gz`, run
  `./install.sh` (into `~/.local`) or `sudo ./install.sh --system` (into `/usr/local`);
  `crowbar-explorer-uninstall` removes it (`--purge` also the thumbnail cache and your settings, kept in
  `~/.local/share/crowbar-explorer`). Linux lacks the Windows-only parts: the shell's
  right-click menu (the app has its own) and Windows' fonts.

## Starting it

`crowbar [folder]` opens the folder; without one, the tabs from last time come back (or your home folder).

### One window

With Crowbar already open, a folder opened from another program (or `crowbar <folder>`) comes to that window as a new tab, and the window comes to the front; a tab already on that folder is shown instead of a second one. Started without a folder (its icon, or Win+E), the open window comes to the front, with the tabs from last time if it does not have them yet. A folder waits while a dialog or the command palette is open there.

- **Another window**: Ctrl+N (or the palette: "New window"), on the folder you are in; or `crowbar --new-window [folder]`
- **A window for each folder, as before**: the command palette, "Folders from other programs: Open a window for each"; the same place turns it back

Windows run as root or as administrator stay apart: they take no folders and hand none over. On Linux some desktops only mark the window in the taskbar instead of bringing it to the front, if the program that opened the folder does not pass on permission.

| Flag | |
|---|---|
| `--split` | start with two panes |
| `--grid` | start in the thumbnail grid |
| `--theme light` / `--theme dark` | override the system's mode for this run |
| `--windows-icons` | Windows' icons (on Linux, the desktop's) instead of the Material ones, for this run |
| `--new-window` | a window of its own, though Crowbar is [already open](#one-window); the flags above do the same |
| `--select <item>...` | open the folder the items are in, with them selected |
| `--set-explorer` / `--unset-explorer` | turn [Open folders in Crowbar](#open-folders-in-crowbar) on or off, no window |
| `--version` | print the version |

It follows Windows' light/dark mode and accent colour, also when you change them.

### Open folders in Crowbar

Off until you turn it on. On Linux: [see there](#show-in-folder-linux). On Windows, these then open in Crowbar instead of File Explorer:

- Win+E (the last tabs come back)
- a folder or drive opened through Windows: double-clicked on the desktop, or opened by another program; each comes as a tab in the [one window](#one-window)

These stay with File Explorer: This PC, the Recycle Bin when another program or the desktop opens it, Control Panel and other places that are not folders, `shell:` paths and Explorer's own `/select` (the app hands them over and closes), and `explorer.exe` started by name.

- **Turn on**: View → Open folders in Crowbar, or the command palette (Ctrl+P): "Open folders in Crowbar: Turn on". It asks first, and says so when it would replace another program that opens folders (that program's setting does not come back when you turn this off). Or `crowbar --set-explorer`
- **Turn off**: the same menu item again (no question), "Open folders in Crowbar: Turn off", `crowbar --unset-explorer`, or uninstalling Crowbar
- **Open in File Explorer** (View menu, palette): the folder shown, in File Explorer, with the one selected item selected

It is per Windows account and needs no administrator: a few keys under `HKEY_CURRENT_USER\Software\Classes`, and only those are removed when turned off (other programs' right-click entries, such as VS Code's, stay). Nothing is kept in settings.txt: the registry is the only record, so the app, the command line and the uninstaller always agree. The folder's right-click menu gets "Open in Crowbar Explorer" in bold, as the default.

#### Show in folder (Linux)

Making Crowbar the default file manager in the desktop's settings covers opening folders, but not "Show in folder" in browsers: they call a service of the desktop (`org.freedesktop.FileManager1`), which Dolphin or GNOME Files answers. View → Open folders in Crowbar (or the palette, or `crowbar-explorer --set-explorer`) sets both, for you only: the file is then shown selected in Crowbar.

- If another file manager is answering at that moment, "Show in folder" comes to Crowbar from the next login; the message says so. A Dolphin that is open before the first "Show in folder" of a session answers it too
- It writes `~/.local/share/dbus-1/services/org.freedesktop.FileManager1.service` and Crowbar's place in `~/.config/mimeapps.list`. Turning it off removes both, and the program from before opens folders again
- **Turn it off before you uninstall Crowbar** (the `.deb` and `.rpm` cannot; `crowbar-explorer-uninstall` does it for you)

If Crowbar is moved or deleted while it is on, opening a folder shows "Application not found". The next Crowbar to start says so in the status bar ("Folders are set to open in a Crowbar that is gone"), with Fix (point them at this Crowbar) and Turn off. Another copy that is still there (an installed one and one you built) is no fault: the switch just shows off in the one that is not set

## Getting around

### Open

Double-click or Enter (folders open in place, files in their program). To open folders from the desktop and Win+E here too: [Open folders in Crowbar](#open-folders-in-crowbar)

### Navigate

Alt+Left / Backspace, Alt+Right, Alt+Up, mouse back/forward buttons; Ctrl+L or Alt+D to type a path (`~` and `~/...` are your home folder; a folder called `~` is `./~`)

### Select

Click, Ctrl/Shift+click, arrows, PgUp/PgDn, Home/End, Ctrl+A, type a name; or press on empty space (in details, anywhere on a row but its icon and name) and drag a box over the files: Ctrl toggles what it covers, Shift adds it, and the list scrolls when you drag past its top or bottom

### Tabs

In the title row: Ctrl+T opens a new tab on the folder you are in (Ctrl+N a new window), Ctrl+W (or Ctrl+F4, its x, or a middle click) closes one (the last closes the window), Ctrl+Tab / Ctrl+Shift+Tab move between them, Ctrl+1 to 8 pick one and Ctrl+9 the last. Drag a tab to move it. A middle click on a folder (in the list or the nav pane) opens it in a new tab behind this one; so do right-click → Open in new tab and, for the selected folders, Ctrl+Enter. Each tab keeps its own folder, history, selection, search, view and scroll. Started without a folder, Crowbar opens the tabs (and splits) it had when it last closed, each with its view and sort, kept in `%LOCALAPPDATA%\Crowbar Explorer\tabs.txt`; started on a folder (`crowbar C:\x`), it opens just that one and leaves the kept tabs alone, until you start Crowbar without a folder

### Split panes

F3 puts a second pane beside the one you are in (`crowbar --split` starts so), each with its own address bar and search; F3 again closes the other one. Click a pane, or F6, to give it the keys: the accent line marks it, and the command bar, preview and status bar follow it. Shift+F5 copies the selection into the other pane's folder and Shift+F6 moves it (also right-click, Home and the palette), through the copy queue; or drag files from one pane to the other (Ctrl copies), or onto a folder row there

### Command palette

Ctrl+P (or Ctrl+Shift+P): type a few letters of any command, place or recent file ("nf" finds New folder, "dow" Downloads) or a path (`C:\Windows`, on Linux `/usr/share` or `~/Docs`); arrows, Enter, Esc. Commands used lately come first

### Nav pane

Quick access (Windows' own pins: right-click a folder → Pin to Quick access; right-click a pin → Unpin), drives with usage bars and their free space (red past 90%), Saved searches, and under Activity, Recent changes: a click unfolds the last 8 files you changed, from the index; a click on one opens the folder with the file selected. Right-click a drive for [What's eating my disk?](#whats-eating-my-disk). The Recycle Bin (also in the palette: "Go to Recycle Bin") shows deleted items with the names they had: right-click one, or use the command bar, for Restore, which puts it back where it was; Del there deletes for good, after asking. A file is opened, copied or dragged out only once it is restored. Empty Recycle Bin is on the row's right-click menu, in the command bar while the bin is shown, and in the palette; it asks first. Each drive has a bin of its own, with its own row while there is something in it, emptied on its own. On Linux, see [Trash](#linux). View ▾ → Navigation pane hides it

### Window

Its own title row: the logo and the tabs, then room to drag the window (Snap works; double-click maximizes), and minimize, maximize and close on the right. The edges resize it; Windows 11 rounds its corners

### More keys

Alt+Enter properties (of the selection, or the folder); Ctrl+Shift+C copies the selection's paths

## Working with files

### Files

F2 rename, Del to Recycle Bin, Shift+Del permanently (after a question), Ctrl+Shift+N new folder

### Undo

Ctrl+Z takes the last file operation back, Ctrl+Y (or Ctrl+Shift+Z) does it again; also at the top of Home ▾ ("Undo rename") and in the palette. Renames (also by rules) go back, moves return to their old folder and name (on Linux through the copy queue, also from another disk), copies and new folders go to the Recycle Bin, deletes come back from it. One history for every tab, the last 100 steps. A step that cannot be undone, tried twice, is skipped. Not undoable: Shift+Del, and what you run from Windows' right-click menu (Windows does those)

### Clipboard

Ctrl+C / Ctrl+X / Ctrl+V, working with Explorer both ways

### Drag and drop

To and from Explorer, the desktop and other programs; onto a folder row to drop inside it; Ctrl copies, Shift moves

### Right-click

Windows' own menu (Open with, Send to, Properties, your extensions); Shift for more; Shift+F10 or the menu key from the keyboard. The menu and the shell's dialogs (delete, progress) follow the app's light or dark look. On Linux the app draws its own menu: see [Linux](#linux)

### Copy queue

Pasting or dropping files to copy or move them puts the job in a queue docked at the bottom: progress, speed and time left; pause, resume or cancel each job; "Verify copies" reads each copy back from the disk and compares it. On Linux a move to another disk writes the copies out to it before it deletes the originals, so a slow USB stick is busy a little longer. On btrfs and XFS a copy on the same disk is there at once: it shares its room with the original until one of them changes, so it does not protect against a failing disk. Jobs run one after another. Nothing is overwritten: a name taken gets " (2)", a copy into its own folder " - Copy". When a paste ends, what it made is selected, unless you have selected something else since it began. Copies keep their dates, permissions, tags and links (on Linux a link is copied as a link; pipes, sockets and devices are listed as problems). Problems (a missing or locked file) are listed and the rest is copied; Retry hands the files that failed to Windows' copy; on Linux the queue copies just those again. Folded, the queue is one line (the job running, its bar, speed and time left, Pause, Show queue); Show queue opens the list. Closing the app cancels a running job (files already copied stay; the one half copied is deleted)

### Batch rename

F2 (or Home → Rename, or right-click → Rename) with several items selected opens the batch rename window: Find and Replace as text or a regular expression (`$1` is a group), in the name, the extension or both, then lower/UPPER/Title case. In Replace, `{n}` counts in the order shown (`{n:3}` → 001, from any number) and `{name}` is the old text. A live preview shows every new name and marks the ones that can't be used (taken, the same as another, characters Windows refuses, reserved names); those stay as they are. Names that swap or chain rename through a temporary name, nothing is ever overwritten, and Undo puts the old names back

### Who's using it

Right-click → Who's using it? (or Home → Who's using it, or the palette) lists the programs that have the selection open: each with Show (its window to the front), Close (as its X button does, so it can ask to save) and End task (after a second click; never for parts of Windows or this window). A folder is checked with what is inside it (up to 20,000 items), including a terminal whose current folder it is. A copy that fails on a file in use names the program, with the same button

### Archives

ZIP, 7z, RAR, TAR and .tar.gz/.tgz files open like folders (double-click, Enter, or a path typed into the address bar, such as `C:\photos.zip\2024`). Read-only: opening a file in one extracts it to a temporary folder first; Copy (Ctrl+C) extracts the selection and then puts it on the clipboard, to paste anywhere; Extract all (Home bar, or the palette, inside an archive or with archives selected) unpacks into a new folder beside it, and the tab you started it in goes there (if you went elsewhere in it meanwhile, or closed it, the status bar says where the folder is). Nothing is overwritten, nothing is written outside that folder, and online-only (cloud) archives are not read. On Linux files keep their permissions (a program stays one that runs), and links that stay in the folder are made; links that lead out of it, and other things that are not files, are left out and the status bar says so. Password-protected archives say so and are not opened. Reading a file late in a large "solid" 7z or RAR unpacks what comes before it

### Refresh

Automatic when the folder changes; F5 by hand

## Finding things

### Search

Ctrl+F or Ctrl+E, then type: a drop-down shows the best matches in this folder, on all drives (from the index, with how long it took) and among saved searches; click one, or Up/Down then Enter, to open it. Every drive is searched from the second letter on. Enter alone shows every result in the list, searching the open folder and below or every drive ("this folder" / "everywhere" inside the box switches); Esc or Back returns to the folder. Names holding your words come first; then names holding their letters in order ("crwexp" finds crowbar-explorer). `*` and `?` match whole names (`*.dll`)

### Search filters

Click the search box, or the three lines inside it: a panel offers filters by kind, size, date and ending. A click on one writes it into the box, another takes it out; the line below says in words what the search finds, or what to type for the filter under the pointer. Enter (or Show all) shows the results.

Or type them, alone or with words: `report type:document modified:<30d`. The drop-down offers them while you type (`si` offers `size:`), and says why when one cannot be read.

| Filter | Examples | |
|---|---|---|
| `size:` | `>1gb`, `<10kb`, `1mb..50mb`, `0` | 1 KB is 1,024 bytes, as in the Size column. `size:1gb` is 1 GB up to 2 GB |
| `modified:` | `today`, `yesterday`, `<7d`, `>1y`, `2026-11`, `>2026-01-01`, `2026-01..2026-03` | `<7d` is less than 7 days ago. Units: `min`, `h`, `d`, `w`, `m` (months), `y` |
| `type:` | `image`, `video`, `audio`, `document`, `archive`, `code`, `folder`, `file` | by extension; `type:image,video` finds both |
| `ext:` | `jpg,png` | |

Different filters must all match. `size:` and `modified:` find files only; add `type:folder` to find folders by their total size (this needs the index). Without a word, the largest come first with `size:`, else the newest. Ctrl+P has a few ready-made: "Search: large files" and others. A search kept with Ctrl+S stays relative: `modified:<7d` always means the last 7 days.

### Quick filter

`/` opens a bar over the list, and the list shows only what fits as you type, in the same order and view; subfolders are not searched. Also from the search box's panel and the palette ("Filter this list"). Every word must be in the name; `*` and `?` match whole names, and the search filters work too (`type:image`). Enter or Down goes on in the list with the filter kept; `/` goes back to it; Esc or ✕ closes it. Items it hides are never selected, so no command touches them. It ends when you go to another folder, and when something hidden is to be shown, such as a new folder or a pasted file

### Saved searches

While results are shown, Ctrl+S (or Home → Save search) keeps the search in the nav pane; a click opens it again, in its folder or on all drives, after a restart too. Right-click → Remove. Also in the command palette ("saved …"). Kept in `%LOCALAPPDATA%\Crowbar Explorer\saved-searches.txt`

## Seeing more

### Views

View ▾ on the command bar; Ctrl+Shift+1 / 2 / 3 for extra large, large and medium icons, Ctrl+Shift+6 for details, Ctrl+Shift+7 for the size map; Ctrl+scroll to zoom

### Preview

On at the start; Alt+P or View ▾ → Preview pane: a large picture, the name, its type and size, when it was modified and its folder. A text file (code, Markdown, logs, settings, or any file whose first bytes are text) shows its first 64 KB instead of the picture, in mono, scrolling both ways: UTF-8, UTF-16 and Windows-1252 are read; a longer file says "First 64 KB". Online-only files are never read (that would download them), and a network share that does not answer shows "Reading…" without holding up anything else. In a narrow window it makes way for the list (then the navigation pane does), and is back when there is room

### Folder sizes

The Size column shows each folder's total and a bar, from the index (helper installed, or run as administrator); sort by Size to find what takes the space. On Linux the app keeps an index of its own: see [Linux](#linux)

### What's eating my disk?

Right-click a drive in the navigation pane → What's eating my disk?: a map of the drive, in a tab of its own. Every file is a tile as large as its share, inside the frames of its folders. The colour says what it is (video and music, programs, archives and disk images, pictures, documents and code), and the five largest files are numbered. For any folder: View ▾ → Size map, or Ctrl+Shift+7

- **Go in and out**: double-click a folder, or scroll up over it; scroll down, Alt+Up or Zoom out to go back out. Back, Forward and the address bar work too
- **The list beside it** has the 40 largest files; the arrow keys go through them. Point at a kind of file to see only that in colour, click it to keep it so
- **Click a tile** for its path, then Show in the list, or Delete (Del; right-click has the same and Copy path). Delete always goes to the Recycle Bin or Trash, so Ctrl+Z works; the room is free once that is emptied
- **Esc** takes you back to the list

With the index the map is there at once and follows changes every few seconds. A drive without one (a USB stick, a network drive) is read once, and F5 reads it again. Files too small to see are drawn together as "smaller files"; going into the folder shows more of them. On Linux other disks mounted inside a drive are left out (subvolumes of the same disk are not): each drive has a map of its own. Sizes are the files' lengths: an online-only OneDrive file counts in full, though it takes no room here

### Icons

Material Icon Theme's icons: one per file type (about 1,400 extensions and 2,000 file names) and per folder name (`src`, `docs`, `node_modules`...); programs, shortcuts and types it does not know keep Windows' icon (on Linux, the desktop's). A folder holding a project shows it: Rust (`Cargo.toml`), Node (`package.json`), Python, Go, Java, Unity, Godot, Git as their own folder icons; .NET, C++, Visual Studio and Roblox (Rojo) as a mark in the corner. Found from the index's names, nothing read from disk. View → Material icons turns them off

### Command bar

Home ▾, Share ▾ and View ▾ menus (every command, with its keys), then New folder, Cut, Copy, Paste, Rename and Delete (and Extract all, Save search when they apply); on the right, Command palette (Ctrl+P) and Dual pane (F3). Refresh is F5. In a narrow window the buttons shrink to their icons, then fold into a ⋯ menu, and the list hides Type, Modified and Folder columns, in that order

### Status bar

The count and selection, then the last error in red (until the next command), or what just worked in grey ("Copied the path", "Undone: rename of “a.txt”"), fading after 3 s

## Behind the scenes

### Settings

Remembered between runs, whatever folder the app opens on: the theme (palette → Theme), Material icons, whether folders from other programs open in [one window](#one-window), Verify copies, whether the navigation and preview panes are shown and how wide they are, and where the window was (size, place, maximized; a window left on a monitor that is gone comes back on screen). Kept in `%LOCALAPPDATA%\Crowbar Explorer\settings.txt`; `--theme` and `--windows-icons` apply to that run only

### New versions

Once a day the app asks GitHub for the newest release: one HTTPS request to `api.github.com` that says only which version is asking, on a thread of its own (Windows' WinHTTP, with your proxy settings; on Linux `curl` or `wget`). When a newer version is out, the status bar says "Crowbar Explorer 1.7.0 is out": click it for the release page, or ✕ to hide that version. Without a network, nothing shows and nothing waits. In the command palette: "Updates: Check for a new version now", and "Updates: Turn off the daily check". Nothing is downloaded or installed by itself

### Network folders

Listed on a thread like any other; after 2 s with nothing to show the list says what it waits for ("Waiting for \\\\server\\share · 5 s"), and a share that sends nothing for 15 s is given up on with a message and a Try again button (F5). The size map of a network folder does the same. The window never waits on the network. On Linux these are the mounted shares (NFS, SMB, sshfs and the like) and what GNOME Files opened; a link to one elsewhere is not recognized for it. The folder a share is mounted in shows no date for it

### F12

Frame times, what draws the window (the graphics card, or the processor where Windows has none to use), and the last right-click menu's build time

## Instant search: the index service

Search works without setup: it walks the open folder, which takes seconds on a
big folder. For instant search everywhere, install the index helper once. It is
a small Windows service (`CrowbarIndex`, runs as SYSTEM) that reads the
names, sizes and dates of the files on your fixed NTFS drives from the MFT and keeps them current. Only your
Windows account can ask it anything, and only for names, sizes and dates.

- **From the app:** click "Index all drives (one admin prompt)" in the status
  bar and approve the prompt.
- **By hand**, from an administrator terminal:
  `target\release\crowbar-helper.exe install`
  The index answers the account signed in to this desktop, also when the
  prompt took another account's password (`--user SID` picks one).
  It copies itself to `C:\Program Files\Crowbar Explorer`, keeps its index and
  `helper.log` in `C:\ProgramData\Crowbar Explorer`, and starts with Windows.
  The first start reads each drive: 5 s for 2.4M files on an SSD when Windows
  has the MFT cached, 30 s right after a reboot, longer on a hard disk (74 s for
  1M files here). Later starts load the saved index in under a second.
  A drive that is plugged in or unlocked later is noticed within a minute,
  USB disks too. When Windows is asked to remove one safely, the index lets go
  of it; its files are found again once it is back. USB sticks are not indexed.
- **Check it:** `crowbar-helper status` and `crowbar-helper search <text>`.
- **Remove it**, from an administrator terminal:
  `"C:\Program Files\Crowbar Explorer\crowbar-helper.exe" uninstall`
  This stops and deletes the service, its copy in Program Files and its index.
- **Try it without installing:** `crowbar-helper run` in an administrator
  terminal does the same work until Ctrl+C.

Search results can show names inside folders your account cannot open, as
Everything's service does, and for a moment the sizes and dates of the files
there, until Windows is asked and refuses. Without the helper, "Restart as administrator" in
the status bar indexes inside the app instead; dropping files from other
programs into an administrator window does not work.

## Linux

The Linux build lists, sorts, tabs, splits, copies, moves, renames and opens archives like the Windows one, and:

- **Live updates** through inotify: a folder changed by another program updates by itself.
- **Links to folders** show, sort and open as folders, under the link's own path; Type says "Link to folder". Deleting, renaming or copying one is about the link, never what is in the folder, and folder sizes and searches do not go into it. A link into a network share that does not answer within a second shows as a file.
- **The trash** (Del): the desktop's own, by the freedesktop.org spec, so GNOME Files, Dolphin and the rest list and restore what Crowbar trashed, and Ctrl+Z brings it back. Shift+Del (or Shift and right-click → Delete permanently) deletes for good, after asking. Files on another drive go to that drive's `.Trash-<uid>`.
- **Trash in the navigation pane**: click it to see what is in it. Right-click an item (or use the command bar) for Restore, which puts it back where it was; Del there deletes for good, after asking. Empty Trash is on the row's right-click menu, in the command bar while the trash is shown, and in the command palette; it asks first. Another drive's trash has a row of its own while there is something in it, and is emptied on its own.
- **Instant search**: Crowbar keeps an index of the names, sizes and dates of the files on this computer's built-in disks, made at the first start (seconds to minutes) and kept in `~/.local/share/crowbar-explorer/index`, readable only by you. It needs no admin rights, so folders you may not open are not in it. Not in it either: USB sticks, network and FUSE mounts, NTFS through ntfs-3g; those are searched by walking them when open. Changes in your home folder show within about a second; in system folders, caches, `.git`, `node_modules` and `target`, within about 20 minutes. A file rewritten in place there can count with its old size and date for up to a day, in folder sizes and search filters; search results show them only until the disk has been asked, a moment later. Ctrl+P → "Search index: Turn off and delete it" turns it off.
- **Folder sizes** come from the index; folders outside it on a local disk are walked in the background. Network shares, FUSE mounts and `/proc` show no size, nor do folders you may not open.
- **Who's using it** (right-click, Home, or the palette): the programs with the selection open, found without admin rights, so other users' and system programs cannot be checked; the window says so. Close asks a program to quit, and most quit without asking to save; End task stops it at once. The desktop's own parts cannot be closed.
- **Opening files** in their default program, through `xdg-open`. Compiled programs and AppImages are started, after asking, once Properties → Permissions → Execute is ticked. A script that may be executed (it starts with `#!`) asks first: Run, Run in terminal, or Open in its default program.
- **Right-click** (Shift adds Delete permanently): Open, Open with (the desktop's programs for the file, the default first), Open in new tab, Open in terminal, Pin to Quick access, Cut, Copy, Copy path, Copy and Move to other pane, Compress to ZIP, Extract here, Extract to folder, Rename, Move to Trash, Properties. On the background: Paste, New folder, New file, Refresh, Open terminal here, Copy folder path, Pin, Properties. New file offers a text document, a Markdown document, an empty file, and each file in your Templates folder (`~/Templates`, or where your desktop has it): put a letter or a script there to start from a copy of it.
- **Clipboard**: files copied or cut here paste in Dolphin, GNOME Files and other programs, and theirs paste here, on Wayland and X11.
- **Drag and drop**: onto a folder or into the other pane, and to and from other programs, on Wayland and X11. A drop on the same drive moves, on another drive copies; Ctrl copies, Shift moves, Esc cancels; the label at the pointer says which. In a root window, only inside Crowbar.
- **Quick access** shows the GTK bookmarks, the ones GNOME Files shows; pinning and unpinning changes them there too.
- **Properties** (Alt+Enter), laid out as in KDE's Dolphin. Nothing is written until OK; Cancel or Esc drops the edits.
  - *General*: the name, to rename it (Ctrl+Z undoes that); type; the default program, Change… picks another for every file of that type; location, size (a folder's is totalled in the background; network shares and `/proc` and the like inside it are left out), size on disk, dates.
  - *Permissions*: what the owner, the group and others may do, whether a file runs as a program, every single permission under Advanced Permissions, and the group. For a folder, also for everything in it: files there keep whether they run. Only the owner (or a root window, which can change the owner too) may change them. Access rules beyond these (ACLs) are mentioned, not edited.
  - *Checksums* of a file: MD5, SHA1, SHA256, SHA512. Paste the one a website gives, and the right kind is made and compared.
  - *Details*: tags, rating and comment, kept on the file itself where Dolphin keeps them; a picture's dimensions.
- **Drives**: the navigation pane lists the mounted disks, USB sticks and discs by their label, with a usage bar and free space; one plugged in or taken out shows within a few seconds. A disk not mounted yet says "mount": click to mount and open it (needs `udisks2`, which desktops install; yours may ask for a password). Network folders you have mounted, or opened in GNOME Files, are listed too. System partitions (`/boot` and the like) are not.
- **Open as root**: a folder you may not read offers it. Your desktop asks for the password (`pkexec`, part of polkit), and the folder opens in a second window marked with a red Root. That window can change or delete any file, the system's too. It has settings and a trash of its own (root's), and opens no files, programs or terminals, as they would run as root. It is not opened when Crowbar is installed where other users can change it. Some desktops do not allow root windows.
- **Icons**: with View → Material icons off, folders and file types show your desktop's icon theme (Breeze, Adwaita and others); after changing the theme, restart Crowbar. They go by the file's extension, or its whole name for `README`, `Makefile` and the like. The buttons' icons are the app's own (Fluent UI System Icons), as Windows' icon font is not there.
- **Thumbnails**: pictures (JPEG, PNG, GIF, WebP, BMP, TIFF, ICO) are made by the app, turned upright. Videos, PDFs and documents are done by your desktop's own thumbnailers, or by `ffmpeg` (videos) and `pdftoppm` (PDFs, in `poppler-utils`) if installed; in a sandbox when `bubblewrap` is there, for at most 10 seconds each, and never from a network folder or in a root window. An office file has a picture only if one was saved in it. All are kept in the shared `~/.cache/thumbnails`, which other file managers use too. Its own cache is `~/.cache/crowbar-explorer`.

- **Look**: dates follow your language setting (`LC_TIME`); Ctrl+P → "Accent: As the desktop" follows KDE's or GNOME's accent colour. The window's size is remembered; where it was is up to the desktop.

Missing there: Windows' Share and Windows' fonts. Settings, tabs and saved searches are kept in `~/.local/share/crowbar-explorer`.
