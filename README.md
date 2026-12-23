<div align="center">

<img src="assets/icon-256.png" width="88" alt="">

# Crowbar Explorer

**A file explorer for Windows that never makes you wait.**<br>
Drawn on the GPU, written in Rust, every drive searchable in about 20 ms.

[Download](https://github.com/M4vm/crowbar-explorer/releases/latest) ·
[Guide](docs/GUIDE.md) ·
[Benchmarks](docs/BENCHMARKS.md) ·
[Changelog](docs/CHANGELOG.md)

<br>

<img src="docs/images/crowbar.png" width="860" alt="Crowbar Explorer showing a folder with folder sizes and the preview pane">

</div>

<br>

## Measured, not promised

| | |
|--:|:--|
| **~20 ms** | to search 3.4 million file names across every drive |
| **2.7 ms** | for the slowest frames (p99) scrolling 100,000 files |
| **40 ms** | to list those 100,000 files |
| **0.1 s** | to show a folder's thumbnails the second time |

Every number comes from `crowbar-bench` and is written down, with how it was measured, in [BENCHMARKS.md](docs/BENCHMARKS.md).

## What it does

- **Tabs and two panes**, remembered between runs. <kbd>F3</kbd> splits, <kbd>Shift</kbd>+<kbd>F5</kbd> copies across.
- **Folder sizes** right in the list, kept current while you work.
- **Search as you type** on every drive. Fuzzy, so `crwexp` finds crowbar-explorer; save a search to the sidebar.
- **Search filters**: `size:>1gb`, `modified:<7d`, `type:image`, with or without words; click the search box to pick them.
- **Quick filter**: <kbd>/</kbd> narrows the open folder as you type.
- **"What's eating my disk?"**: right-click a drive for a map of its largest files and folders, coloured by kind.
- **Undo** for renames, moves, copies and deletes, which come back from the Recycle Bin.
- **A copy queue** with pause, resume and verify. Nothing is ever overwritten.
- **Archives as folders**: ZIP, 7z, RAR and TAR open in place.
- **Batch rename** with regex, counters and a live preview of every new name.
- **"Who's using this file?"** names the program holding it, and can close it.
- **Still Windows**: its right-click menu, drag and drop with Explorer, dark menus, your accent colour.
- **Win+E and folder double-clicks**, if you want them: View → Open folders in Crowbar. One click turns it back off, and uninstalling does too.

## Install

| | |
|---|---|
| **Windows 10 / 11** | Run `CrowbarExplorer-…-setup-x64.exe` from [Releases](https://github.com/M4vm/crowbar-explorer/releases/latest). Choose *For everyone* to add instant search on every drive. |
| **Ubuntu / Debian** | `sudo apt install ./crowbar-explorer_…_amd64.deb` |
| **Fedora** | `sudo dnf install ./crowbar-explorer-…x86_64.rpm` |
| **Other Linux** | Unpack the `.tar.gz` and run `./install.sh` |

To uninstall, use Settings → Apps on Windows. On Linux, run `sudo apt remove crowbar-explorer`, `sudo dnf remove crowbar-explorer` or `crowbar-explorer-uninstall`. The Linux build is younger, with a right-click menu and a search index of its own; see [the guide](docs/GUIDE.md#linux).

## Keys to start with

| | |
|---|---|
| <kbd>Ctrl</kbd>+<kbd>P</kbd> | every command, place and recent file |
| <kbd>Ctrl</kbd>+<kbd>F</kbd> | search |
| <kbd>/</kbd> | filter the open folder's list |
| <kbd>Ctrl</kbd>+<kbd>T</kbd> · <kbd>F3</kbd> | new tab · second pane |
| <kbd>Ctrl</kbd>+<kbd>Z</kbd> · <kbd>Ctrl</kbd>+<kbd>Y</kbd> | undo · redo |
| <kbd>F2</kbd> | rename; with several selected, batch rename |
| <kbd>Alt</kbd>+<kbd>P</kbd> | preview pane |

The rest is in [the guide](docs/GUIDE.md).

## Build it

```powershell
cargo build --release
target\release\crowbar.exe
```

You need Rust and the Visual Studio C++ build tools. [BUILDING.md](docs/BUILDING.md) covers the setup, tests, benchmarks, packaging and where things are.

## Credits

File and folder icons come from [Material Icon Theme](https://github.com/material-extensions/vscode-material-icon-theme) (MIT); where Windows' icon font is missing, the interface icons come from [Fluent UI System Icons](https://github.com/microsoft/fluentui-system-icons) (MIT).

## License

[MIT](LICENSE)
