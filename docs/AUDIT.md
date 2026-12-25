# Audit of v1.14.0 (2026-12-25)

The whole app was read, one reviewer per area, for bugs and for ways to make it faster and
lighter. All 565 tests, clippy and the format check passed before any fix, so the tests of
that day catch none of this. Line numbers are those of commit `3354d8b`.

**Evidence.** *Tested*: reproduced on Linux. *Read*: traced in the code. Nothing was run on
Windows, so everything that is only on Windows is *read*. Timings were taken on a laptop
(i7 of the 11th generation, Iris Xe) that was often busy with builds: take ratios, not
absolute times.

**State.** A is fixed on the branch `fix/file-safety`, B on `fix/freezes` and C on
`fix/search-service`, each on top of the one before, one commit each. O1-O5, O7, O8 and O10 are
done on `perf/less-work`, on top of those (measured: BENCHMARKS.md, "Less work"). D, with its
smaller ones, is fixed on `fix/display`, on top of that. The other optimizations are open. What is only on Windows was type-checked, not run. Fixed with A: extracting and compressing
left half files on closing as copies did (A1); Retry on Linux copies just the files that failed
(from the smaller ones in D). Decided on the way:

- **B4**: the limit is 600 MiB, not 512 MB: a 200 megapixel photo needs 572 MiB.
- **B5**: a rename whose field is scrolled away is cancelled, not carried out: the name may be
  half typed.
- **C2**: saved indexes of 1.14 and before are not used, as they can hold files without a path:
  each drive is read once more after the update.
- **C9**: USB disks that come later are indexed too, on the branch `fix/usb-disks`. Following a
  volume keeps it open, and Windows then refuses to remove the disk safely, so the index lets go
  of it when Windows asks (`index/src/removal.rs`), also of those there at the start. To try on
  Windows: that a volume's handle gets that notice in a service.
- **O2**: a window in sight but not in use keeps the sizes and recent changes it has until it is
  used again. A folder whose listing changes is still sized.
- **O3**: every 4 hours, or after 10 minutes once 8 MB of journal passed: Windows' own journals
  hold 32 MB, and falling out of one means reading the drive again.
- **O4**: a folder that never stops changing takes 16-18% of a core, not 10%: the wait is 10
  times what a refresh took, and sorting uses several cores. The wait is 5 s at most. On Windows
  the watching thread still wakes for each batch of changes; the window no longer does.
- **O7**: copies within one btrfs or XFS disk share their blocks with the original, so they are
  no second copy on the disk, and "Verify copies" then only says that those blocks can be read.
- Fixed with O4 and O5: on Linux a file deleted while its folder was listed ended the listing;
  Undo skipped a copy job that ended and was dismissed at once.
- **D1**: what a link leads to is looked up only for the folder shown, never in walks (folder
  sizes, the size map, searches), and `type:folder` finds no links. One that leads to a network
  share is asked for 1 s at most. Only links cost more: `/usr/lib64` with 1,927 of them lists in
  12.7 ms instead of 6.5, a folder without any as before.
- **D3**: a default program that does not name the file's type is offered all the same, which is
  more than the standard asks for.
- **D7**: a new folder in a pane left meanwhile is selected, not opened for a name: the keys
  stay where they are.
- **D9**: one window writes the thumbnail cache, the others only read it until that one is closed.
- **Archives**: links that lead out of the folder, those of a RAR and devices are left out, and
  the status bar says so. No setuid, setgid or sticky. Extracted folders do not get their date.
- **Open as root** refuses a Crowbar that other users can change.
- **Size map**: btrfs subvolumes and ZFS datasets of the same disk count, other disks do not; on
  image-based systems, where `/` is an overlay, all local disks still do.
- **Rows past 262,000**: slow scrolling did stick, now measured: 0 points of 40 at 500,000 rows.

Seen while trying D in the app on a virtual display, and fixed: at the smallest window size the
side panes left no room for the list. Also fixed with D: a copy job with very many failed
sources was slow, and thumbnails of a share that timed out once stayed off until a restart.

Found on the way, open (all *read*):

- Windows: a tab that shows a folder of a USB disk keeps that folder open
  (`fs-engine/src/watch.rs:205`), so Windows probably refuses to remove the disk safely until
  the tab is elsewhere. The notice of `index/src/removal.rs` would do here as well.
- Linux: a folder deleted and made again within 0.3 s (`rm -rf target && cargo build`) is not
  watched or read again, so what is in it can be up to 20 min old (`local/mod.rs`, `follow`).
- Linux: a search by walking has no time limit on a dead share, nor has a folder opened through
  a link that leads to one.
- Cut items stay dimmed in the other panes after the paste; files dropped on the half of a split
  without the keys are not selected there.
- Linux: the navigation pane marks both `~/docs` and `~/Docs`; on a disk where case does not
  count (FAT, exFAT) a rename that changes only the case is refused.

**Order of work**: A and the Shift+Del question; B and C; O1-O5, O7, O8, O10; D (all done);
O6, O9, O11, O12 (done, numbers in docs/BENCHMARKS.md, "More speed"); trying it all on
Windows. One branch a step; bugs get tests, speed changes get before and after numbers.

## A. Can lose or damage files

| # | Problem | Where | Evidence | State |
|---|---|---|---|---|
| A1 | Closing the app during a copy leaves a cut-off file under its final name (10 of 10 tries, 35-83 MB of a 600 MB file): the queue is told to cancel, but the process ends before the copy thread can delete the file | `fs-engine/src/queue.rs:267`, `app/src/app.rs:1162` | tested | fixed |
| A2 | Split view: a press on a menu, the palette or a dialog lying over the other pane gives that pane the keys first, so the command (Move to Trash, Cut, Paste) runs on the wrong pane's selection | `app/src/app.rs:2117` | read | fixed |
| A3 | With no anchor left (its file was deleted, or hidden by the filter; also after Ctrl+A), Shift+Down or Shift+click selects from the top of the list | `app/src/selection.rs:281` | tested | fixed |
| A4 | When a copy ends, its files replace the selection made since; Del at that moment deletes them. A Ctrl or Shift selection box also keeps old row numbers when the folder refreshes under it (`app.rs:2045`) | `app/src/app/commands.rs:1636` | read | fixed |
| A5 | Windows: Del, Enter and Ctrl+V still work behind the "Open folders in Crowbar?" dialog | `app/src/app/commands.rs:95` | read | fixed |
| A6 | Linux: "Verify copies" compares with the page cache, not the disk; a move to another disk deletes the originals without flushing the copies | `fs-engine/src/queue.rs:992`, `:1035`, `:766` | read | fixed |
| A7 | Archives: a `.tar.gz` of several gzip members loses all but the first, silently; a tar holding a path twice (`tar -r`, `tar -u`) gives the old version, or stops with "File exists" and skips the rest | `fs-engine/src/archive.rs:621`, `:203`, `:818` | tested | fixed |
| A8 | Linux: copies, and moves to another disk, lose the modified date, folder permissions and extended attributes; links to files become full copies, broken links fail | `fs-engine/src/queue.rs:938`, `:1020` | tested (attributes: read) | fixed |
| A9 | Two items of the same name in one job (from search results) get the same target and are merged | `fs-engine/src/queue.rs:551` | tested | fixed |
| A10 | Undo can trash a file the job never made: targets are recorded while planning. Linux: undoing a move between disks always fails, and the failed step blocks the older ones | `fs-engine/src/queue.rs:573`, `ops.rs:866`, `app/src/undo.rs:276` | read / tested | fixed |
| A11 | Two windows overwrite each other's settings and saved searches, share one `.tmp` file, and a read error counts as an empty list that the next save writes | `app/src/keep.rs:219`, `saved.rs:104`, `:190` | read | fixed |
| A12 | Linux: Shift+Del deletes for good without a question (known, but it makes A2-A4 final) | `app/src/app/commands.rs:1348` | read | fixed |

## B. Freezes and hangs

| # | Problem | Where | Evidence | State |
|---|---|---|---|---|
| B1 | Folder Properties, walking searches and "Who's using it?" (Windows) run on rayon's global pool, which the quick filter (UI thread) and the sorting also use: they wait for the whole walk (1.07-1.37 s for 837,000 files). Use `size_pool` or a pool of its own | `fs-engine/src/walk.rs:67`, `app/src/properties.rs:831`, `search.rs:1264`, `fs-engine/src/locks.rs:183` | blocking tested, UI path read | fixed |
| B2 | Linux: a named pipe blocks the copy queue (Cancel does not help; fixed with A8), a thumbnail worker (and the exit), and the preview. Open regular files only | `queue.rs:1023`, `thumbs/src/freedesktop.rs:610`, `programs.rs:247`, `app/src/text_preview.rs:195` | tested | fixed |
| B3 | Linux: dead network shares. The 15 s give-up never applies (`is_remote_root` is always false), F5 does nothing until the folder is left; the size map and thumbnails have no limit either; Properties enters network and FUSE mounts and `/proc` (`kcore` adds 128 TiB) | `thumbs/src/lib.rs:376`, `app/src/folder.rs:756`, `walk.rs:67`, `:145` | read | fixed |
| B4 | Linux: only the pixel count of a picture is limited, so a 9.8 MB PNG took 2.9 GB, by being listed. Check `total_bytes()` against about 512 MB | `thumbs/src/freedesktop.rs:607` | tested | fixed |
| B5 | F2, then scrolling the row out of view: the field is gone but the rename goes on, so file keys are dead; scrolling back commits the half-typed name | `app/src/ui/table.rs:400`, `ui/rename.rs:87` | read | fixed |
| B6 | The UI thread can wait for the thumbnail cache's disk reads, writes and compaction (one mutex) | `thumbs/src/cache.rs:335`, `:395`, `:505` | read | fixed |
| B7 | Windows: unpinning lists Quick access through COM on the UI thread | `commands.rs:209`, `places.rs:581` | read | fixed |

## C. Search and the Windows service

| # | Problem | Where | Evidence | State |
|---|---|---|---|---|
| C1 | The index never frees deleted files while the service runs: 1M files made and deleted took a 100,000-file index from 5.6 to 57.7 MB, searches from 2.1 to 3.8 ms. Compact above 10,000 dead and 25% of the slots, as on Linux; keep `recent` and `resized` | `index/src/engine.rs:439`, `store.rs:556` | tested | fixed |
| C2 | A folder changed while the drive is first read is skipped (`HighUsn: NextUsn`), and what is directly in it never gets a path. Use `i64::MAX` | `index/src/mft.rs:66` | orphans tested, filter read | fixed |
| C3 | A new search cancels the running one of another pane or the drop-down; that one never gets an answer and stays pending. Cancel by id only | `index/src/remote.rs:124`, `app/src/search.rs:1561` | read | fixed |
| C4 | The app never connects again after the service restarts. The 16th connection at once ends the service, and Windows does not restart it (no failure-actions flag, no Hello timeout) | `app/src/search.rs:1536`, `index/src/pipe.rs:388`, `remote.rs:31`, `helper/src/install.rs:409` | read | fixed |
| C5 | Installing or updating with another account's administrator password ties the service to that account (no `--user`) | `packaging/windows/crowbar.iss:129`, `helper/src/main.rs:78` | read | fixed |
| C6 | Uninstall, install again, then restart: the scheduled deletion takes the new `crowbar-helper.exe` | `helper/src/install.rs:168` | read | fixed |
| C7 | The installer neither brings nor checks for the Visual C++ runtime. `+crt-static` would do. Check with `dumpbin /dependents crowbar.exe` | no `.cargo/config.toml`, `crowbar.iss` | read, to check | fixed |
| C8 | Stopping the service while it reads a drive waits for the whole read (up to 74 s; the stop gives up after 60) | `engine.rs:380`, `journal.rs:201`, `helper/src/run.rs:60` | read | fixed |
| C9 | A drive whose journal fails once is not followed again until a restart; drives plugged in or unlocked later are never indexed | `engine.rs:424`, `run.rs:36` | read | fixed |
| C10 | A failed size reading is saved as it is, so sizes never come; the "could not save" note repeats and stays, and a failed save is not tried again | `mft.rs:36`, `engine.rs:453` | read | fixed |
| C11 | Deleting the indexed name of a hard-linked file leaves a ghost result | `store.rs:323` | read | fixed |
| C12 | Linux: a disk mounted after the start is indexed but not watched (up to 20 min late) | `index/src/local/mod.rs:638`, `:936` | read | fixed |
| C13 | Linux: an older folder listing can undo a newer inotify change until the next rescan | `local/mod.rs:598`, `:759` | read | fixed |
| C14 | The elevated helper takes Program Files and ProgramData from environment variables; use `SHGetKnownFolderPath` | `helper/src/install.rs:52` | read | fixed |

## D. Wrong display or behaviour

| # | Problem | Where | Evidence |
|---|---|---|---|
| D1 | Linux: links to folders are files: icon, sorting, and a double-click opens another file manager | `fs-engine/src/lib.rs:221` | tested |
| D2 | Linux: a file vanishing during a listing ends it (17 of 500 lists cut short); a folder with mode `r--` lists nothing | `fs-engine/src/lib.rs:218` | tested |
| D3 | "Open with" leaves out programs with `NoDisplay`, and the default when it does not name the type (Okular for PDFs) | `fs-engine/src/apps.rs:717`, `:904` | read |
| D4 | 8 files that a slow share or missing permission refused turn off thumbnails for that type until a restart | `app/src/thumbs.rs:228`, `thumbs/src/timed.rs:92` | read |
| D5 | The search drop-down keeps row numbers: after a refresh a click can select the neighbour | `app.rs:1793`, `:1833`, `ui/suggest.rs:77` | read |
| D6 | "Extract all" takes whichever tab has the keys to the new folder when it ends | `commands.rs:470`, `app.rs:1573` | read |
| D7 | Finished operations refresh and select in the focused pane, not the one they changed | `commands.rs:1621`, `:1793`, `:1858` | read |
| D8 | Search results ask for thumbnails before their date is known: decoded twice, junk in the cache | `app/src/search.rs:1080`, `thumbs/src/cache.rs:66` | read |
| D9 | Two windows overwrite each other's records in the thumbnail cache | `thumbs/src/cache.rs:292`, `:555` | tested |
| D10 | A search ended before its first result does not refresh the folder, so changes meanwhile are missed | `app.rs:656`, `:802` | read |

Smaller ones, all *read* unless noted:

- **Windows and dialogs**: batch rename's buttons are cut off in short windows
  (`ui/batch_rename.rs:159`); the Linux right-click menu cannot scroll
  (`ui/context_menu.rs:277`); "/" is marked in the nav pane while results show and the Home
  icon never appears (`ui/nav_pane.rs:66`, `:284`); past about 262,000 rows slow scrolling
  probably sticks (`f32` offset).
- **Addresses**: `~/Docs` is taken as below the current folder (`nav.rs:131`); the palette's
  "Go to typed path" knows no `/home/...` (`palette.rs:224`).
- **Linux file operations**: a rename onto a broken link replaces it, the check is not atomic (`ops.rs:871`, tested);
  one unreadable entry skips its whole folder (`queue.rs:923`); extraction drops the execute
  bit and skips tar links silently (`archive.rs:444`, tested); the archive temp folder is
  shared between users (`archive.rs:1208`); the shared thumbnail cache can keep a stale
  picture (`freedesktop.rs:308`).
- **Linux programs and dragging**: New window and Open as root fail after a package upgrade
  (`pane.rs:485`, `elevate.rs:181`); on X11 a drop uses the pointer's place after the release
  (`dragdrop/x11.rs:688`); no `StartupNotify=true` in the desktop file; `install.sh` breaks
  with a relative prefix (tested) or one with a space; `uninstall.sh --purge` keeps the cache.
- **Windows**: items too big for the Recycle Bin may be deleted without a clear warning
  (`ops.rs:328`, to check); Show in File Explorer with a comma and no space in the path
  (`explorer_default.rs:252`, to check); uninstalling with the app open leaves files (no
  `AppMutex`); Who's using it can keep showing an ended program (`app/src/locks.rs:153`).
- **CI**: the Windows job runs no tests or clippy; nothing checks the tag against the version.
- **Size map**: crosses into other local disks though its doc says not (`walk.rs:145`).

## Optimizations

Measured idle on Linux (release build, `/usr/lib64`, saved index, focused window): 347 ms of
CPU in 25 s (1.4% of a core), 80 wake-ups a second, 124-129 MB private, 32 MB program
(stripped).

| # | Change | Where | Gain | Effort |
|---|---|---|---|---|
| O1 | Thumbnail pools wait instead of asking every 50 ms, and start on first use | `thumbs/src/timed.rs:121` | half of the idle wake-ups (40 a second) and a fifth of the idle CPU on Linux (measured); 120 a second on Windows (calculated) | S |
| O2 | No folder-size or "Recent changes" polling for hidden tabs, a folded list or an unfocused window | `app/src/sizes.rs:178`, `recent.rs:41` | close to no idle work on Windows with many tabs (estimated) | S |
| O3 | Save the Windows index every few hours or by journal progress, not every 10 min; Linux every 4-6 h | `index/src/engine.rs:19` | about 7 GB less written in 8 hours (estimated) | S |
| O4 | Refresh hidden tabs when they are shown; wait about 10 times the last refresh's time in busy folders; gather change events for 100 ms | `app/src/refresh.rs:6`, `app.rs:1199`, `fs-engine/src/watch.rs:436` | background work capped near 10% of a core (estimated); about 600 wake-ups a second to 10 under constant writes (measured, estimated) | S |
| O5 | Do not copy the whole copy queue every frame | `app.rs:1314`, `commands.rs:1604`, `queue.rs:90` | 15 ms a frame with 20,000 files (measured) | S-M |
| O6 | One byte string as the name-sort key on Linux; free the sort cache | `app/src/sort.rs:248`, `:115` | 189 to 33 MB, 5-10 times faster for 500,000 names (measured, one thread) | S-M |
| O7 | One copy buffer a thread, or `copy_file_range` (also clones on btrfs and XFS) | `queue.rs:1028` | about 2 times for small files (estimated) | S |
| O8 | Compare the end first in `*.ext` searches | `index/src/search.rs`, `wildcard` | 2-5 times faster matching (measured) | S |
| O9 | BC7 thumbnails on Linux too | `thumbs/src/bc7.rs:21` | a quarter of the video memory and cache | S |
| O10 | Spinners and progress draw 10-15 times a second, not at the display's rate | `ui/status.rs:95`, `ui/disk_map.rs:935`, `archives.rs:85` | 4-10 times fewer frames in long jobs (estimated) | S |
| O11 | Read file details on several threads for large folders (Linux) | `fs-engine/src/lib.rs:221` | 1.5-2 times faster (measured) | M |
| O12 | Size and date with the search results (protocol 6) | `index/src/proto.rs:151`, `app/src/search.rs:667` | 131-142 ms warm, up to 32 s cold on a hard disk, for 10,000 results | M |
| O13 | Vulkan alone on Linux, OpenGL as the fallback | `app/src/main.rs:467` | about 5 MB (measured): low priority | S-M |
| O14 | Gather journal records for 100-250 ms; notify only when the state changes | `index/src/journal.rs:123`, `:254` | several times fewer wake-ups under load (estimated) | S |
| O15 | Search below a small folder by its subtree (Linux) | `index/src/search.rs`, `scan` | 12-40 ms to under 1 ms (estimated) | M |
| O16 | Write and load the index without whole copies in memory; 32-byte saved nodes, not 40 | `store.rs:565`, `persist.rs:42` | about half the peak, 19 MB less a save for C: (calculated) | M |
| O17 | The low-power GPU on laptops with two | `app/src/main.rs:469` | not measured; try the grid on one first | S |
| O18 | Windows: a drag over the window keeps its answer per folder | `app/src/shell/dragdrop.rs:390` | 7 ms a mouse move with 10,000 files (measured on a copy) | S |
| O19 | Open remembered tabs when first shown | `app/src/app/pane.rs:371` | less at the start with many tabs | M |
| O20 | Linux photos: decode once at 256 px, then scaled JPEG decoding; large ones must not hold all workers | `thumbs/src/freedesktop.rs:304`, `:585` | 0.55 s a 24 MP photo saved (measured) | S-M |
| O21 | Windows, hard disks: do not read whole files of types that are not pictures | `thumbs/src/lib.rs:918` | up to 500 MB of reading (calculated) | S |
| O22 | Icon textures: a limit in bytes, shared by the icon | `app/src/icons.rs:238` | up to 256 MB (calculated) | M |
| O23 | `lsblk` only when the mounts change; pause polling while unfocused | `app/src/places.rs:259` | about 2,900 fewer processes a day | S-M |
| O24 | ZIP: store files that are compressed already; `.tar.gz`: extract all in one pass | `archive.rs:1401`, `:761` | several times faster on media; up to 2 times (estimated) | S-M |
| O25 | Windows program without the Vulkan and OpenGL backends | `Cargo.toml` | 2-3 MB of the file (estimated) | M |

Smaller ones: a hash set for the mount check (`mounts.rs:50`, 0.26 s of CPU in a walk of
72,900 folders); `Selection::flats` skips empty words (`selection.rs:201`); sorting by type
makes a string per entry (`sort.rs:208`); `select_waiting` hashes every name each frame
(`commands.rs:1882`); a non-ASCII letter in the search box lowercases every name on the UI
thread (`ui/suggest.rs:281`); MIME data is loaded twice for Properties (`apps.rs:79`); the
20-minute rescan reads folders that are watched anyway (`local/mod.rs:546`); thumbnail
uploads have no limit per frame (`app/src/thumbs.rs:503`); one frame less delay with
`desired_maximum_frame_latency: Some(1)` (`main.rs:462`).

Not worth it: `panic = "abort"` (2.6 MB, but a panic in a worker would close the app),
`debug = 1` (costs users nothing), the per-row strings in the table.

## Not covered

Windows by running it, real dead network mounts, a full disk, high-DPI drawing, IME input,
cold disk caches.
