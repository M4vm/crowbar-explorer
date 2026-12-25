# Building Crowbar Explorer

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

## One-time setup (Linux)

1. **A C and a C++ compiler**: `sudo dnf install gcc gcc-c++` on Fedora, `sudo apt install build-essential` on Ubuntu and Debian. The C++ one builds UnRAR, which reads RAR archives; without it the build stops at `unrar-ng-sys`. The release workflow lists what else it installs on Ubuntu.
2. **Rust**: from [rustup.rs](https://rustup.rs) or the distribution.

The built program needs `libstdc++` at run time (`libstdc++6` on Ubuntu and Debian), which desktops have; the packages ask for it.

## Everyday commands

```powershell
cargo build --release                                  # target\release\crowbar.exe
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo run --release -p crowbar-app -- C:\Windows         # run it on a folder
cargo run --release -p crowbar-bench -- --make-fixture fixtures\100k 100000
cargo run --release -p crowbar-bench -- fixtures\100k   # the listing benchmark
```

On Windows the C runtime is built into the programs (`.cargo/config.toml`), so they run without the Visual C++ Redistributable. A `RUSTFLAGS` variable of your own replaces that setting.

Every performance claim needs a number from `crowbar-bench`; they are collected in [BENCHMARKS.md](BENCHMARKS.md). The project guide for Claude Code is [CLAUDE.md](../CLAUDE.md); [PROMPTS.md](PROMPTS.md) holds the prompts used phase by phase.

## Packages

`.github/workflows/release.yml` builds the Windows installer and the Linux `.deb`, `.rpm` and tarball, installs and uninstalls each on a clean machine (the `.rpm` and the tarball also in a Fedora container), and starts the app once; the tests run on both systems, and clippy on Windows. A push to a `release/**` branch checks them; pushing a `v*` tag (it must match the version in `Cargo.toml`) also publishes a GitHub release with the notes from `docs/releases/<tag>.md`.

```powershell
# the Windows installer by hand (Inno Setup 6)
cargo build --release -p crowbar-app -p crowbar-helper
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" /DAppVersion=1.14.0 packaging\windows\crowbar.iss
```

## Where things are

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
packaging/         the Windows installer (Inno Setup) and the Linux packages
.github/workflows  release.yml: build, install-test and publish the packages
assets/            app icon sources and the .ico built into crowbar.exe
```
