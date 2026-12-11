# Prompts for Claude Code, phase by phase

Paste these into Claude Code one at a time, from the project folder. Each one is sized
to end in a reviewable commit. Start each phase in **plan mode** (Shift+Tab until it
says plan mode) so you can approve the approach before any code is written.

---

## 0. First session: get oriented

> Read CLAUDE.md and docs/PLAN.md. Then run `cargo build`, `cargo test --workspace` and
> `cargo clippy --workspace --all-targets -- -D warnings`, and fix anything that fails
> on this machine. Initialise a git repository and make the first commit.

## Phase 1: listing benchmark

**1a. FindFirstFileExW backend**

> Add a `FindFirstLister` backend to crates/fs-engine behind `#[cfg(windows)]`, using
> the `windows` crate with `FindFirstFileExW`, `FindExInfoBasic` and
> `FIND_FIRST_EX_LARGE_FETCH`. Fill every `Entry` field from `WIN32_FIND_DATAW` alone,
> with no extra metadata calls. Skip `.` and `..`. Add it to `listers()`. The existing
> tests must pass for it too. Keep unsafe blocks small, with SAFETY comments.

**1b. NtQueryDirectoryFile backend**

> Add an `NtQueryLister` backend that opens the folder with `CreateFileW`
> (`FILE_FLAG_BACKUP_SEMANTICS`) and calls `NtQueryDirectoryFile` with
> `FileDirectoryInformation` (or `FileIdBothDirectoryInformation` if you think it's
> better, and say why), with a reusable buffer. Make the buffer size a parameter and
> benchmark 64 KB, 256 KB and 1 MB. Same `Entry` rules and tests as 1a.

**1c. Measure and decide**

> Create a 100,000-file fixture with `crowbar-bench --make-fixture`, run the benchmark
> on it and on C:\Windows\System32, and write the results table plus a recommendation
> to docs/BENCHMARKS.md. Make the winner the first entry in `listers()`.

**1d. Streaming and parallel walk**

> Add a function that lists a folder on a background thread and sends `Vec<Entry>`
> batches over a channel, with cancellation when the user navigates away. Then add a
> parallel recursive walker (work-stealing, one task per subfolder) that computes total
> folder sizes. Benchmark the walker on a large folder tree.

## Phase 2: minimal GPU UI

> Plan Phase 2: an eframe/egui window (wgpu backend) in crates/app with a virtualized
> details list (Name, Date modified, Type, Size) that only builds visible rows, fed by
> the streaming lister from 1d. Add back/forward/up, a breadcrumb address bar you can
> click or type into, column sorting done on a background thread, and keyboard
> navigation. The UI thread must never call the filesystem. Show me the plan first.

Then: "Implement the plan." After it works: "Measure frame time while scrolling a
100k-entry folder and make sure it stays under 7 ms (144 Hz)."

## Phase 3: file operations

> Plan Phase 3: copy, move, delete to the Recycle Bin and rename through
> `IFileOperation` (COM), with progress reported over a channel; drag and drop in and
> out of the window (OLE); and the real Windows shell context menu through
> `IContextMenu`. Put COM in its own module with an STA thread. Plan first: this part
> is fiddly.

## Phase 4: index, search and the elevated helper

> Plan Phase 4: (1) an `index` crate that reads the MFT with `FSCTL_ENUM_USN_DATA` and
> keeps itself current with `FSCTL_READ_USN_JOURNAL`, saved to disk with rkyv; (2) a
> `helper` crate, an elevated Windows service that owns the index and answers searches
> over a named pipe secured to the current user; (3) installing the helper after one
> UAC prompt, with "Restart as administrator" (ShellExecuteW "runas") as the fallback
> and plain listing when neither is available; (4) search-as-you-type in the app.

## Phase 5: GPU thumbnails

> Plan Phase 5: a thumbnail pipeline that decodes and downscales images on the GPU
> (wgpu compute) with WIC as the fallback, grabs video frames with Media Foundation, and
> caches results as BC7 textures on disk keyed by path + size + modified time. Only
> visible rows request thumbnails, and requests are cancelled when they scroll away.

---

## Tips

- Run `/init` only if CLAUDE.md goes missing. It already describes the project.
- When a phase is done, ask Claude to update "Current phase" in CLAUDE.md.
- Use `/clear` between unrelated tasks to keep the context focused.
- If something gets too clever, ask "simplify this; what can we remove?"
