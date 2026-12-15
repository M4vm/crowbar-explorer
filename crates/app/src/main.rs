//! Crowbar Explorer: a GPU-rendered file explorer.
//!
//! Usage: `crowbar [folder] [--no-vsync] [--scroll-bench] [--grid] [--wait-sizes]
//! [--split] [--theme light|dark] [--windows-icons]`
//!
//! Without a folder, the tabs open when the app last closed come back
//! (session.rs), and are kept again; with one, just that folder opens, and
//! the tabs kept are left alone.
//!
//! `--split` opens with two panes on the folder (F3); with `--scroll-bench`,
//! the left one scrolls while the right one is drawn too.
//!
//! `--scroll-bench` lists and sorts the folder, scrolls it from top to bottom
//! one page per frame in a fixed-size window, prints frame-time percentiles and
//! exits. Use it with `--no-vsync` so frames are not paced by the display.
//!
//! The UI thread only reads snapshots and channels; every filesystem call runs on
//! an engine thread (`crates/app/clippy.toml` enforces this).
//!
//! A Windows GUI program: no console window opens with it. Started from a
//! terminal, it writes there (`--help`, `--version`, `--scroll-bench`).

#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod app;
mod archives;
mod atlas;
mod batch_rename;
mod explorer_default;
mod folder;
mod format;
mod icons;
mod keep;
mod locks;
mod material;
mod nav;
mod palette;
mod perf;
mod places;
mod recent;
mod refresh;
mod saved;
mod search;
mod selection;
mod session;
mod settings;
mod shell;
mod sizes;
mod sort;
mod text_preview;
mod theme;
mod thumbs;
mod ui;
mod undo;
mod updates;
mod window_icon;

use anyhow::{bail, Context as _};
use eframe::egui_wgpu::wgpu;
use std::ffi::OsString;
use std::path::PathBuf;

/// Counts Rust's heap for the `--scroll-bench` memory line (perf.rs).
#[global_allocator]
static ALLOC: perf::CountingAlloc = perf::CountingAlloc;

struct Args {
    start: PathBuf,
    /// No folder was given: the last tabs come back, and are kept again
    /// (not for `--scroll-bench`).
    restore: bool,
    no_vsync: bool,
    scroll_bench: bool,
    /// Start in the thumbnail grid (`--grid`).
    grid: bool,
    /// The scroll benchmark starts once folder sizes are shown (`--wait-sizes`).
    wait_sizes: bool,
    /// Light or dark whatever Windows uses (`--theme light|dark`).
    theme: Option<egui::Theme>,
    /// Windows' icons instead of the Material ones (`--windows-icons`).
    windows_icons: bool,
    /// Two panes from the start (`--split`).
    split: bool,
}

fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    use_parent_console();
    // First: it reads while the window opens.
    let accent = theme::AccentWatch::spawn();
    let args = parse_args(std::env::args_os().skip(1))?;
    let keep_tabs = args.restore;
    // The settings: read unless benchmarking (runs stay comparable), kept
    // unless a flag set one for this run only.
    let settings_load = (!args.scroll_bench)
        .then(settings::default_file)
        .flatten()
        .map(settings::SettingsLoad::spawn);
    let keep_settings = !args.scroll_bench && args.theme.is_none() && !args.windows_icons;
    // Read while the window opens, too.
    let restore = args
        .restore
        .then(session::default_file)
        .flatten()
        .map(session::SessionLoad::spawn);
    let fonts = load_fonts();
    let options = native_options(&args);
    let (start, bench, grid, wait_sizes, theme, windows_icons, split) = (
        args.start,
        args.scroll_bench,
        args.grid,
        args.wait_sizes,
        args.theme,
        args.windows_icons,
        args.split,
    );
    eframe::run_native(
        "Crowbar Explorer",
        options,
        Box::new(move |cc| {
            let restored = restore.and_then(|r| r.take(std::time::Duration::from_millis(50)));
            // The first pane opens where the restored tabs had the keys.
            let start = restored
                .as_ref()
                .and_then(|s| s.focused_folder())
                .map(|p| p.to_path_buf())
                .unwrap_or(start);
            let mut app = app::CrowbarApp::new(cc, start, fonts, bench, grid, wait_sizes, accent)?;
            let settings = settings_load.and_then(|s| s.take(std::time::Duration::from_millis(50)));
            if let Some(settings) = &settings {
                app.apply_settings(&cc.egui_ctx, settings);
            }
            if keep_settings {
                app.keep_settings(&cc.egui_ctx);
            }
            // Flags win over what was kept, for this run.
            if let Some(theme) = theme {
                cc.egui_ctx.set_theme(theme);
            }
            if let Some(session) = restored {
                app.restore_tabs(&cc.egui_ctx, session);
            }
            if keep_tabs {
                app.keep_tabs();
            }
            if windows_icons {
                app.use_windows_icons();
            }
            if split {
                app.start_split(&cc.egui_ctx);
            }
            // After the settings: they say whether, and when it last ran.
            if !bench {
                app.check_updates(&cc.egui_ctx);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("cannot open the window: {e}"))
}

fn parse_args(args: impl Iterator<Item = OsString>) -> anyhow::Result<Args> {
    let mut start = None;
    let mut no_vsync = false;
    let mut scroll_bench = false;
    let mut grid = false;
    let mut wait_sizes = false;
    let mut theme = None;
    let mut windows_icons = false;
    let mut split = false;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--theme") => {
                theme = Some(match args.next().as_deref().and_then(|t| t.to_str()) {
                    Some("light") => egui::Theme::Light,
                    Some("dark") => egui::Theme::Dark,
                    _ => bail!("--theme takes light or dark"),
                })
            }
            Some("--no-vsync") => no_vsync = true,
            Some("--scroll-bench") => scroll_bench = true,
            Some("--grid") => grid = true,
            Some("--wait-sizes") => wait_sizes = true,
            Some("--windows-icons") => windows_icons = true,
            Some("--split") => split = true,
            Some("--version" | "-V") => {
                println!("Crowbar Explorer {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            Some("--help" | "-h") => {
                bail!(
                    "usage: crowbar [folder] [--no-vsync] [--scroll-bench] [--grid] \
                     [--wait-sizes] [--split] [--theme light|dark] [--windows-icons]"
                )
            }
            Some(flag) if flag.starts_with("--") => bail!("unknown option {flag}"),
            _ if start.is_none() => start = Some(PathBuf::from(arg)),
            _ => bail!("only one folder can be given"),
        }
    }
    let restore = start.is_none() && !scroll_bench;
    let start = match start {
        Some(path) => path,
        None => std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .context("no folder given and no home folder known")?,
    };
    // String-only on Windows (GetFullPathNameW): no disk access.
    let start = std::path::absolute(nav::drive_root_if_bare(&start))
        .with_context(|| format!("bad path {}", start.display()))?;
    Ok(Args {
        start,
        restore,
        no_vsync,
        scroll_bench,
        grid,
        wait_sizes,
        theme,
        windows_icons,
        split,
    })
}

fn native_options(args: &Args) -> eframe::NativeOptions {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Crowbar Explorer")
        // Linux: matches crowbar-explorer.desktop, for the dock's icon.
        .with_app_id("crowbar-explorer")
        // The benchmark uses a fixed size so runs are comparable.
        .with_inner_size(if args.scroll_bench {
            [1280.0, 800.0]
        } else {
            [1100.0, 720.0]
        })
        .with_min_inner_size([480.0, 320.0])
        // The app draws its own title row (ui/title_bar.rs).
        .with_decorations(false)
        // Our own drop target replaces winit's (shell/dragdrop.rs).
        .with_drag_and_drop(false);
    if let Some(icon) = window_icon::icon_data() {
        viewport = viewport.with_icon(icon);
    }
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    // egui's clipboard shortcuts turn Shift+Del into Cut and skip a clipboard
    // that holds files; the app handles those keys itself (app/commands.rs).
    options.clipboard_shortcuts = false;
    options.wgpu_options.surface.present_mode = if args.no_vsync {
        wgpu::PresentMode::AutoNoVsync
    } else {
        wgpu::PresentMode::AutoVsync
    };
    // DirectX 12 on Windows (WGPU_BACKEND=vulkan etc. still overrides it).
    #[cfg(windows)]
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.instance_descriptor.backends =
            wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12);
    }
    // BC7 textures for thumbnails (docs/BENCHMARKS.md, "Thumbnails"): every
    // DirectX 12 GPU has them; without them thumbnails are uploaded as RGBA.
    // Less private memory (BENCHMARKS.md, "Process memory"): small allocator
    // blocks (8-64 MB, not 128-256 MB) save 180 MB, and a descriptor heap for
    // 65,536 texture views, not 1,000,000, saves 30 MB. Thumbnails share
    // atlas pages and one staging buffer a frame (atlas.rs), so a screen of
    // them does not grow the small blocks.
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        let base = std::sync::Arc::clone(&setup.device_descriptor);
        setup.device_descriptor = std::sync::Arc::new(move |adapter| {
            let mut descriptor = base(adapter);
            descriptor.required_features |=
                adapter.features() & wgpu::Features::TEXTURE_COMPRESSION_BC;
            descriptor.memory_hints = wgpu::MemoryHints::MemoryUsage;
            descriptor.required_limits.max_non_sampler_bindings = thumbs::GPU_TEXTURE_VIEWS;
            descriptor
        });
    }
    options
}

/// Writes to the terminal this was started from, if any: a GUI program gets
/// no console of its own. Output already sent somewhere (a pipe, a file)
/// stays there.
#[cfg(windows)]
fn use_parent_console() {
    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };
    // SAFETY: GetStdHandle only reads this process's standard handle.
    let given = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.is_ok_and(|h| !h.is_invalid());
    if !given {
        // SAFETY: no pointers; fails harmlessly without a parent console.
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
}

/// Reads Segoe UI from the Windows fonts folder (not bundled: it is a system font).
///
/// The one filesystem read in this crate: it runs once in `main`, before the
/// event loop and the first frame, so it never stalls a frame.
#[cfg(windows)]
#[allow(clippy::disallowed_methods)]
fn load_fonts() -> Fonts {
    let dir = std::env::var_os("WINDIR").map(|w| PathBuf::from(w).join("Fonts"));
    let read = |name: &str| dir.as_ref().and_then(|d| std::fs::read(d.join(name)).ok());
    Fonts {
        ui: read("segoeui.ttf"),
        semibold: read("seguisb.ttf"),
        // Cascadia Mono (Windows 11), else Consolas: figures and keys.
        mono: read("CascadiaMono.ttf").or_else(|| read("consola.ttf")),
        // Segoe Fluent Icons (Windows 11), else Segoe MDL2 Assets (Windows 10),
        // else ours.
        icons: read("SegoeIcons.ttf")
            .or_else(|| read("segmdl2.ttf"))
            .or_else(|| Some(BUNDLED_ICONS.to_vec())),
    }
}

/// The icons the app draws, from Fluent UI System Icons (MIT), at Segoe's
/// code points: for where Windows' icon font is missing. Also the last
/// fallback for text (▾ ▴ in the menus). Built by `tools/make_icon_font.py`
/// (about 5 KB).
pub(crate) const BUNDLED_ICONS: &[u8] = include_bytes!("../../../assets/fonts/crowbar-icons.ttf");

#[cfg(not(windows))]
fn load_fonts() -> Fonts {
    Fonts {
        ui: None,
        semibold: None,
        mono: None,
        icons: Some(BUNDLED_ICONS.to_vec()),
    }
}

/// Windows' fonts, read before the window opens (about 2.8 MB, cached).
pub struct Fonts {
    pub ui: Option<Vec<u8>>,
    /// Segoe UI Semibold: tab names, the folder shown, search matches.
    pub semibold: Option<Vec<u8>>,
    /// Sizes, dates, counts and keycaps: figures that line up.
    pub mono: Option<Vec<u8>>,
    pub icons: Option<Vec<u8>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every glyph the UI draws is in the bundled icon font (Linux has no
    /// other). Keep in step with `tools/make_icon_font.py`.
    #[test]
    fn the_bundled_icons_cover_every_glyph() {
        let name = crate::ui::command_bar::ICON_FAMILY;
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            name.into(),
            std::sync::Arc::new(egui::FontData::from_static(BUNDLED_ICONS)),
        );
        fonts
            .families
            .insert(egui::FontFamily::Name(name.into()), vec![name.into()]);
        let ctx = egui::Context::default();
        ctx.set_fonts(fonts);
        let mut out = ctx.run_ui(Default::default(), |_| {});
        out.textures_delta.clear();
        let font = egui::FontId::new(16.0, egui::FontFamily::Name(name.into()));
        let used = "\u{E710}\u{E711}\u{E712}\u{E714}\u{E721}\u{E72A}\u{E72B}\u{E74A}\u{E756}\u{E768}\
                    \u{E769}\u{E7F4}\u{E80F}\u{E81C}\u{E88E}\u{E896}\u{E89A}\u{E8A5}\u{E8B7}\u{E8B9}\
                    \u{E8BB}\u{E8C6}\u{E8C8}\u{E8CE}\u{E8D6}\u{E921}\u{E922}\u{E923}\u{E958}\u{EDA2}\
                    \u{25B4}\u{25BE}";
        assert_eq!(used.chars().count(), 32);
        for c in used.chars() {
            assert!(
                ctx.fonts_mut(|f| f.has_glyph(&font, c)),
                "U+{:04X} is missing",
                c as u32
            );
        }
    }

    fn parse(args: &[&str]) -> anyhow::Result<Args> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn args() {
        let a = parse(&["some/dir", "--no-vsync"]).unwrap();
        assert!(a.no_vsync);
        assert!(!a.scroll_bench);
        assert!(parse(&["--scroll-bench", "x"]).unwrap().scroll_bench);
        assert!(parse(&["--wait-sizes"]).unwrap().wait_sizes);
        assert!(!a.wait_sizes);
        assert_eq!(a.theme, None);
        let light = parse(&["--theme", "light"]).unwrap();
        assert_eq!(light.theme, Some(egui::Theme::Light));
        assert!(parse(&["--theme"]).is_err());
        assert!(parse(&["--theme", "blue"]).is_err());
        assert!(!light.windows_icons);
        assert!(parse(&["--windows-icons"]).unwrap().windows_icons);
        assert!(a.start.is_absolute());
        assert!(a.start.ends_with("some/dir") || a.start.ends_with(r"some\dir"));
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["a", "b"]).is_err());
    }

    #[test]
    fn the_last_tabs_come_back_only_without_a_folder() {
        assert!(!parse(&["some/dir"]).unwrap().restore);
        assert!(parse(&["--split"]).unwrap().restore);
        assert!(!parse(&["--scroll-bench"]).unwrap().restore);
    }
}
