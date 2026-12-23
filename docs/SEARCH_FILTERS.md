# Search filters: plan

Status: built, not released. Left to do: test and measure on Windows, where the code
type-checks but has not run yet.

Type filters into the search box, with or without words:

    report type:document modified:<30d
    *.mp4 size:>1gb
    type:image modified:2026-11

## What the user can type

| Filter | Examples | Meaning |
|---|---|---|
| `size:` | `>1gb`, `<10kb`, `1mb..50mb`, `0` | file size, in the units the Size column uses |
| `modified:` | `today`, `yesterday`, `<7d`, `>1y`, `2026-11`, `>2026-01-01`, `2026-01..2026-03` | `<7d` is "less than 7 days ago"; dates are in local time |
| `type:` | `image`, `video`, `audio`, `document`, `archive`, `code`, `folder`, `file` | by extension, never by reading the file |
| `ext:` | `jpg,png` | exact extensions |

- Different filters must all match. Commas mean "or" within `type:` and `ext:`.
- `size:` and `modified:` match files only: otherwise every folder above a large file
  would match too. `type:folder size:>10gb` compares folder totals.
  `type:folder modified:` is refused with a message, as folder dates are not kept.
- `size:1gb` is as exact as it was typed: 1 GB up to 2 GB; `size:1.5gb` up to 1.6 GB.
- `modified:7d` is the last 7 days, as `<7d`. Units: `min`, `h`, `d`, `w`, `m` (months), `y`.
- The same `type:` or `ext:` twice means "or"; `size:` or `modified:` twice narrows the
  range.
- An unfinished filter (`size:`, `size:>`) is ignored while typing. A wrong one
  (`size:abc`) says so instead of showing "no results".
- An unknown word before a colon (`foo:bar`) is searched for as text, as today.

## What is there, and what is missing

| | Windows index | Linux index | Walking a folder |
|---|---|---|---|
| Size | yes | yes | yes, from the listing |
| Attributes, extension | yes | yes | yes |
| Modified date | **no** | read by the scan, then **dropped** | yes, from the listing |

Four things in today's code shape the design:

1. **A search with no words matches nothing** (`Query::is_empty`, `index/src/search.rs`),
   so `size:>1gb` alone needs a path of its own.
2. **Only the best 10,000 results come back, ranked by name.** For `type:image` alone that
   would be the 10,000 shortest names, and sorting them by size would not show the
   largest images. Filter-only searches need another order.
3. **The journal follower ignores date-only changes** (`USN_REASON_BASIC_INFO_CHANGE`).
   Copying keeps a file's old date by setting it afterwards, so without this copied
   files would have the wrong date.
4. **The service runs as SYSTEM** and does not know the user's time zone, so it cannot
   work out "today".

## Design

**Parsing happens in the app.** It turns the text into words plus a small `Filter`: size
range, time range, extensions, files or folders. The service gets that structure, not the
filter text. That solves the time zone, and keeps the SYSTEM service's input simple. The
parser and `Filter` live in a new `crates/index/src/filter.rs`, shared by the Windows
index, the Linux index and the walker.

**Dates in the index** are a separate `Vec<u32>` beside the nodes: seconds since 1970, 0
for unknown. A field in `Node` would cost 8 bytes a file because of alignment. Expected
cost: about 9.5 MB for C: (2.37M records) and 4.2 MB for E: (1.06M).

- First read: from `$STANDARD_INFORMATION`, in the MFT record already fetched for the
  size, so no extra requests to the volume.
- Afterwards: `size_by_id` becomes `facts_by_id` and returns size and date from the one
  open it already does. It also runs for new files and date-only changes.

**Matching** checks the filter before the name is case-folded, so a narrow filter should
make a search faster, not slower.

**Order without words**: largest first if there is a `size:` filter, otherwise newest
first. With words, the ranking stays as it is.

**Saved searches need no change.** They keep the text, so `modified:<7d` stays relative to
the day it is opened.

## Steps

One branch each. The formats change once, in step 3, and everything ships in one release.

1. **Parser and `Filter`** (`filter.rs`): **done**. Pure code with tests: units, ranges,
   local dates and daylight saving, unfinished and wrong input. It is handed the time and
   the time zone (`Clock`); reading the system's comes with step 2, in the app.
2. **`size:`, `type:` and `ext:` in every search**: **done**. `search()`, the walker, the Linux
   index and the in-process engine; without a plain word, `size:` puts the largest first
   and the others the newest. A folder that is walked has no folder totals, so
   `type:folder size:` says it needs the index.
3. **Dates and formats**: **done**. The date column on both systems, the journal changes, and:
   - pipe protocol 4 → 5 (`Search` carries the filter)
   - index file version 3 → 4 (drives are read again once: 5.7 s for both, measured in
     docs/BENCHMARKS.md)
   - the Linux index's saved file, version 1 → 2 (read again once); it now also watches
     for date-only changes (`IN_ATTRIB`)
4. **The UI**: **done** (`app/src/ui/filter_hints.rs`). The drop-down uses filters for this folder and for all drives, suggests
   filters as you type (`si` offers `size:`), and shows wrong ones. Palette entries such
   as "Search: large files".
5. **Measure and document**: **done on Linux** (docs/BENCHMARKS.md, "Search filters"):
   filters take 3-20 ms over 1.22M items and 5 MB more memory. A search without one takes
   about 1 ms longer, so the first target below was missed. Windows is not measured.

## How we know it works

- The index and the walker give the same results for the same query on a test folder.
- A file copied with an old date is found under that date, on both systems.
- A request from the app that is damaged or oversized is still refused by the service.
- `crowbar-bench --search` before and after, on C: and E::

| Check | Target |
|---|---|
| `explorer` (no filter) | no slower than now (11.6 ms on C:) |
| `size:>1gb`, `type:image`, `modified:<7d` | under 35 ms on C:, about what `*.dll` takes now |
| Index memory | at most 15 MB more for C: and E: together |
| First read of C: | no more than 5% slower |

These need the Windows machine; Linux gets the same checks with `--local-index`.

## Risks

- **The service must be updated together with the app.** Until it is, the app falls back
  to walking folders. The status bar already offers the update; check that the installer
  does it too.
- **More opens by ID**: following date changes adds work when many files are touched at
  once (unpacking, `git checkout`). Measure one such burst before and after step 3.
- **On Linux names may contain colons**: a file named `size:10` can no longer be found by
  typing exactly that. Accepted.

## Not in this plan

Searching inside files, `or`/`not`, created and accessed dates, a filter-building dialog.
The disk usage view and duplicate finder can reuse `Filter` later.
