# Crowbar Explorer

A fast, GPU-rendered file explorer for Windows, written in Rust.
Status: Phase 4 (index and search) is next. Done: Phase 1 (listing), Phase 2 (GPU UI,
p99 frame time 2.4–2.7 ms scrolling 100k rows) and Phase 3 (file operations, drag and
drop, the shell's right-click menu, live updates). Numbers: docs/BENCHMARKS.md.
Roadmap: docs/PLAN.md.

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
without one). It works like Explorer's details view:

| | |
|---|---|
| Open | double-click or Enter (folders open in place, files in their program) |
| Navigate | Alt+Left / Backspace, Alt+Right, Alt+Up, mouse back/forward buttons; Ctrl+L or Alt+D to type a path |
| Select | click, Ctrl/Shift+click, arrows, PgUp/PgDn, Home/End, Ctrl+A, type a name |
| Files | F2 rename, Del to Recycle Bin, Shift+Del permanently, Ctrl+Shift+N new folder |
| Clipboard | Ctrl+C / Ctrl+X / Ctrl+V, working with Explorer both ways |
| Right-click | Windows' own menu (Open with, Send to, Properties, your extensions); Shift for more; Shift+F10 or the menu key from the keyboard |
| Drag and drop | to and from Explorer, the desktop and other programs; onto a folder row to drop inside it; Ctrl copies, Shift moves |
| Refresh | automatic when the folder changes; F5 by hand |
| F12 | frame times and the last right-click menu's build time |

## Layout

```
CLAUDE.md          project guide Claude Code reads every session
docs/PLAN.md       architecture, roadmap, UI, pitfalls
docs/PROMPTS.md    prompts to paste into Claude Code, phase by phase
crates/fs-engine   listing backends, background streaming, folder sizes, file operations
crates/bench       benchmark CLI
crates/app         GPU UI (eframe/egui on wgpu, DirectX 12)
assets/            app icon sources and the .ico built into crowbar.exe
```
