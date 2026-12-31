//! Crowbar Explorer: a GPU-rendered file explorer.
//!
//! Usage: `crowbar [folder] [--no-vsync] [--scroll-bench] [--grid] [--wait-sizes]
//! [--split] [--theme light|dark] [--windows-icons] [--new-window]`, or
//! `crowbar --select <item>...`: the folder they are in, with them selected.
//!
//! Without a folder, the tabs open when the app last closed come back
//! (session.rs), and are kept again; with one, just that folder opens, and
//! the tabs kept are left alone.
//!
//! With a Crowbar already running, the folder opens there, as a tab, and no
//! second window opens (one_window.rs). `--new-window` opens one anyway, as
//! do the flags for how the window looks.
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
mod asking;
mod atlas;
mod batch_rename;
mod disk_map;
mod explorer_default;
mod explorer_switch;
#[cfg(target_os = "linux")]
mod file_manager;
mod folder;
mod format;
mod icons;
mod keep;
mod locks;
mod material;
mod nav;
mod one_window;
mod palette;
mod perf;
mod places;
#[cfg(target_os = "linux")]
mod properties;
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
    /// Names in it to select (`--select`).
    select: Vec<OsString>,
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
    /// A window of its own, though one is running (`--new-window`).
    new_window: bool,
    /// What only File Explorer can show (`::{CLSID}`, `shell:Downloads`,
    /// `/select,...`): handed to it, and Crowbar exits. Empty normally.
    explorer: Vec<OsString>,
    /// `--set-explorer` (true) or `--unset-explorer` (false): change the
    /// registry (explorer_default.rs) and exit, no window.
    set_explorer: Option<bool>,
    /// Run as the desktop's service, no window (file_manager.rs).
    #[cfg(target_os = "linux")]
    file_manager: bool,
    /// The user's display, for a window opened as root (shell/elevate.rs).
    #[cfg(target_os = "linux")]
    root_env: Vec<(&'static str, OsString)>,
}

fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    use_parent_console();
    let args = parse_args(std::env::args_os().skip(1))?;
    // Before any thread starts: the environment is not safe to change later.
    #[cfg(target_os = "linux")]
    for (name, value) in &args.root_env {
        std::env::set_var(name, value);
    }
    #[cfg(target_os = "linux")]
    let leave = one_window::take_leave();
    #[cfg(not(target_os = "linux"))]
    let leave: Option<OsString> = None;
    #[cfg(target_os = "linux")]
    if args.file_manager {
        return file_manager::serve();
    }
    // Reads the time zone's and language's files now, so that no frame does.
    #[cfg(target_os = "linux")]
    let _ = crowbar_fs_engine::local_date_time(std::time::SystemTime::now());
    // First: it reads while the window opens.
    let accent = theme::AccentWatch::spawn();
    if !args.explorer.is_empty() {
        return hand_to_explorer(&args.explorer);
    }
    if let Some(on) = args.set_explorer {
        return explorer_default::run_flag(on);
    }
    let mut listener = None;
    if !args.scroll_bench && !crowbar_fs_engine::is_root() && !search::is_elevated() {
        if let Some(place) = one_window::place() {
            let knock = args.can_join().then(|| one_window::Knock {
                folder: (!args.restore).then(|| args.start.clone()),
                select: args.select.clone(),
                token: leave.clone(),
            });
            if knock.is_some() {
                one_window::let_others_in_front();
            }
            match one_window::start(knock.as_ref(), place, one_window::Rules::kept()) {
                one_window::Start::HandedOver => return Ok(()),
                one_window::Start::Open(l) => listener = Some(l),
            }
        }
    }
    #[cfg(windows)]
    tell_uninstaller();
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
    let (start, select, bench, grid, wait_sizes, theme, windows_icons, split) = (
        args.start,
        args.select,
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
            let restored = restore.map(|r| r.take(std::time::Duration::from_millis(50)));
            // Tabs that are there but not read (in time) are left as they are.
            let keep_tabs = matches!(restored, Some(Ok(_)));
            let restored = restored.and_then(|r| r.ok().flatten());
            // The first pane opens where the restored tabs had the keys.
            let start = restored
                .as_ref()
                .and_then(|s| s.focused_folder())
                .map(|p| p.to_path_buf())
                .unwrap_or(start);
            let mut app = app::CrowbarApp::new(cc, start, fonts, bench, grid, wait_sizes, accent)?;
            let settings =
                settings_load.and_then(|s| s.take(std::time::Duration::from_millis(50)).ok()?);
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
            if !select.is_empty() {
                app.select_here(select);
            }
            if windows_icons {
                app.use_windows_icons();
            }
            if split {
                app.start_split(&cc.egui_ctx);
            }
            if let Some(listener) = listener {
                app.listen(&cc.egui_ctx, listener);
            }
            #[cfg(target_os = "linux")]
            app.started_with(leave);
            // After the settings: they say whether, and when it last ran.
            // Not as root: nothing goes online or starts programs there.
            if !bench && !crowbar_fs_engine::is_root() {
                app.check_updates(&cc.egui_ctx);
                app.read_explorer_switch(&cc.egui_ctx);
                #[cfg(target_os = "linux")]
                app.start_index();
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("cannot open the window: {e}"))
}

fn parse_args(args: impl Iterator<Item = OsString>) -> anyhow::Result<Args> {
    let mut given: Vec<OsString> = Vec::new();
    let mut no_vsync = false;
    let mut scroll_bench = false;
    let mut grid = false;
    let mut wait_sizes = false;
    let mut theme = None;
    let mut windows_icons = false;
    let mut split = false;
    let mut new_window = false;
    let mut selects = false;
    let mut set_explorer = None;
    #[cfg(target_os = "linux")]
    let mut root_env = Vec::new();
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
            #[cfg(target_os = "linux")]
            Some(shell::elevate::root::FLAG) => {
                let pair = args.next();
                let pair = pair.as_deref().and_then(shell::elevate::root::parse);
                root_env.push(pair.context("--root-env takes one of the display's variables")?);
            }
            Some("--no-vsync") => no_vsync = true,
            Some("--scroll-bench") => scroll_bench = true,
            Some("--grid") => grid = true,
            Some("--wait-sizes") => wait_sizes = true,
            Some("--windows-icons") => windows_icons = true,
            Some("--split") => split = true,
            Some("--new-window") => new_window = true,
            Some("--select") => selects = true,
            #[cfg(target_os = "linux")]
            Some(file_manager::FLAG) => {
                return Ok(Args {
                    file_manager: true,
                    ..Args::empty()
                })
            }
            Some("--set-explorer") => set_explorer = Some(true),
            Some("--unset-explorer") => set_explorer = Some(false),
            Some("--version" | "-V") => {
                println!("Crowbar Explorer {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            Some("--help" | "-h") => {
                bail!(
                    "usage: crowbar [folder] [--no-vsync] [--scroll-bench] [--grid] \
                     [--wait-sizes] [--split] [--theme light|dark] [--windows-icons] \
                     [--new-window]\n       \
                     crowbar --select item...   (their folder, with them selected)\n       \
                     crowbar --set-explorer | --unset-explorer   ({})",
                    if cfg!(windows) {
                        "open folders, drives and Win+E in Crowbar, or in File Explorer again"
                    } else {
                        "open folders from other programs in Crowbar, or in the desktop's \
                         file manager again"
                    }
                )
            }
            Some(flag) if flag.starts_with("--") => bail!("unknown option {flag}"),
            _ => given.push(arg),
        }
    }
    // Windows starts us this way for Win+E and opened folders and drives
    // (explorer_default.rs); anything only Explorer can show goes back to it.
    if let Some(on) = set_explorer {
        if !given.is_empty() {
            bail!("--set-explorer and --unset-explorer take no folder");
        }
        return Ok(Args {
            set_explorer: Some(on),
            ..Args::empty()
        });
    }
    if given.first().is_some_and(|a| for_explorer(a)) {
        return Ok(Args {
            explorer: given,
            ..Args::empty()
        });
    }
    let mut select = Vec::new();
    if selects {
        let (folder, names) = to_select(given)?;
        (given, select) = (vec![folder.into_os_string()], names);
    }
    if given.len() > 1 {
        bail!("only one folder can be given");
    }
    let start = given.pop().map(|a| PathBuf::from(repair_quote(a)));
    // A second window leaves the kept tabs to the first.
    let restore = start.is_none() && !scroll_bench && !new_window;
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
        select,
        restore,
        no_vsync,
        scroll_bench,
        grid,
        wait_sizes,
        theme,
        windows_icons,
        split,
        new_window,
        explorer: Vec::new(),
        set_explorer: None,
        #[cfg(target_os = "linux")]
        file_manager: false,
        #[cfg(target_os = "linux")]
        root_env,
    })
}

/// The folder `items` are in, and their names there.
fn to_select(items: Vec<OsString>) -> anyhow::Result<(PathBuf, Vec<OsString>)> {
    let mut folder = None;
    let mut names = Vec::new();
    for item in items {
        // String-only on Windows: no disk access.
        let item = std::path::absolute(repair_quote(item)).context("bad path to select")?;
        let (Some(parent), Some(name)) = (item.parent(), item.file_name()) else {
            bail!("{} is in no folder", item.display());
        };
        if folder.get_or_insert_with(|| parent.to_path_buf()) != parent {
            bail!("--select takes items of one folder");
        }
        names.push(name.to_owned());
    }
    Ok((folder.context("--select takes the items to select")?, names))
}

impl Args {
    /// Nothing asks for a window of its own: the one running may take it.
    fn can_join(&self) -> bool {
        !(self.new_window
            || self.no_vsync
            || self.scroll_bench
            || self.grid
            || self.wait_sizes
            || self.windows_icons
            || self.split
            || self.theme.is_some())
    }

    /// Nothing set: the base for a run that hands over to Explorer.
    fn empty() -> Self {
        Self {
            start: PathBuf::new(),
            select: Vec::new(),
            restore: false,
            no_vsync: false,
            scroll_bench: false,
            grid: false,
            wait_sizes: false,
            theme: None,
            windows_icons: false,
            split: false,
            new_window: false,
            explorer: Vec::new(),
            set_explorer: None,
            #[cfg(target_os = "linux")]
            file_manager: false,
            #[cfg(target_os = "linux")]
            root_env: Vec::new(),
        }
    }
}

/// A path as Windows hands it over. A quoted path ending in a backslash
/// loses it: `"C:\"` arrives as `C:"` (the backslash escapes the quote).
/// No Windows path holds a quote, so a trailing one was that backslash.
fn repair_quote(arg: OsString) -> OsString {
    #[cfg(windows)]
    if let Some(text) = arg.to_str() {
        if let Some(path) = text.strip_suffix('"') {
            if !path.is_empty() && !path.contains('"') {
                return format!(r"{path}\").into();
            }
        }
    }
    arg
}

/// Whether only File Explorer can show `arg`: a shell namespace path
/// (`::{20D04FE0-...}`, `shell:Downloads`) or one of Explorer's own
/// switches (`/select,C:\x`, `/e,C:\`, `/root,...`, `/n`).
fn for_explorer(arg: &std::ffi::OsStr) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let Some(text) = arg.to_str() else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    lower.starts_with("::")
        || lower.starts_with("shell:")
        || ["/select,", "/e,", "/n,", "/root,"]
            .iter()
            .any(|s| lower.starts_with(s))
        || lower == "/e"
        || lower == "/n"
}

/// `args` as Explorer reads them: a switch's path after the comma is
/// quoted on its own (`/select,"C:\a b\x"`), other words whole.
#[cfg_attr(not(windows), allow(dead_code))] // Tested everywhere, used on Windows.
fn explorer_command_line(args: &[OsString]) -> Vec<OsString> {
    let quote = |s: &str| {
        // Explorer splits its line at commas too; more switches may follow
        // one (`/root,C:\,/select,C:\x`).
        let comma = s.contains(',') && !s.contains(",/");
        if (s.contains(' ') || comma) && !s.starts_with('"') {
            format!("\"{s}\"")
        } else {
            s.to_owned()
        }
    };
    args.iter()
        .map(|a| match a.to_str() {
            Some(text) if text.starts_with('/') => match text.split_once(',') {
                Some((switch, path)) => format!("{switch},{}", quote(path)).into(),
                None => a.clone(),
            },
            Some(text) => quote(text).into(),
            // Not Unicode: passed as it is.
            None => a.clone(),
        })
        .collect()
}

/// Starts File Explorer (the real one: `explorer.exe` itself never comes
/// back to us) with `args`.
#[cfg(windows)]
fn hand_to_explorer(args: &[OsString]) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new(explorer_default::explorer_exe());
    for arg in explorer_command_line(args) {
        command.raw_arg(arg);
    }
    command.spawn().context("cannot start File Explorer")?;
    Ok(())
}

#[cfg(not(windows))]
fn hand_to_explorer(_args: &[OsString]) -> anyhow::Result<()> {
    bail!("File Explorer is Windows only")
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
    // DirectX 12 GPU has them, and most on Linux; without them thumbnails are
    // kept and uploaded as RGBA.
    // Less private memory (BENCHMARKS.md, "Process memory"): small allocator
    // blocks (8-64 MB, not 128-256 MB) save 180 MB, and a descriptor heap for
    // 65,536 texture views, not 1,000,000, saves 30 MB. Thumbnails share
    // atlas pages and one staging buffer a frame (atlas.rs), so a screen of
    // them does not grow the small blocks.
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        let base = std::sync::Arc::clone(&setup.device_descriptor);
        setup.device_descriptor = std::sync::Arc::new(move |adapter| {
            let mut descriptor = base(adapter);
            descriptor.required_features |= thumbs::bc7_feature(adapter);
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

/// Lets the uninstaller know that a Crowbar is open, whose files it could not
/// remove (packaging/windows/crowbar.iss looks for this name).
#[cfg(windows)]
fn tell_uninstaller() {
    use windows::Win32::System::Threading::CreateMutexW;
    // SAFETY: a constant name and no attributes. The handle is left open:
    // Windows closes it with the process, which is what it tells of.
    let _ = unsafe { CreateMutexW(None, false, windows::core::w!("CrowbarExplorerIsOpen")) };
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
    fn items_to_select_open_their_folder() {
        let a = parse(&["--select", "some/dir/a b", "some/dir/c"]).unwrap();
        assert_eq!(a.start, parse(&["some/dir"]).unwrap().start);
        assert_eq!(a.select, ["a b", "c"]);
        assert!(!a.restore && a.can_join());
        assert!(parse(&["some/dir"]).unwrap().select.is_empty());
        for bad in [&["--select"][..], &["--select", "a/b", "c/d"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let root = if cfg!(windows) { r"C:\" } else { "/" };
        assert!(parse(&["--select", root]).is_err());
    }

    #[test]
    fn flags_for_the_window_open_one() {
        assert!(parse(&["some/dir"]).unwrap().can_join());
        assert!(parse(&[]).unwrap().can_join());
        for flags in [&["--new-window"][..], &["--split"], &["--theme", "dark"]] {
            assert!(!parse(flags).unwrap().can_join(), "{flags:?}");
        }
        // The first window's tabs are not opened a second time.
        assert!(!parse(&["--new-window"]).unwrap().restore);
    }

    /// What Windows passes for opened folders and drives, and what goes
    /// back to Explorer (docs/PLAN.md, v1.8 step 2).
    #[cfg(windows)]
    #[test]
    fn what_windows_hands_over() {
        // A quoted drive root loses its backslash: `"C:\"` arrives as `C:"`.
        assert_eq!(parse(&["C:\""]).unwrap().start, PathBuf::from(r"C:\"));
        assert_eq!(
            parse(&[r#"E:\a b""#]).unwrap().start,
            PathBuf::from(r"E:\a b")
        );
        assert_eq!(parse(&[r"C:\"]).unwrap().start, PathBuf::from(r"C:\"));
        let spaced = parse(&[r"C:\Program Files"]).unwrap();
        assert_eq!(spaced.start, PathBuf::from(r"C:\Program Files"));
        assert!(spaced.explorer.is_empty());
        assert!(!spaced.restore, "a folder given: the last tabs stay kept");
        // Win+E gives nothing: the last tabs, as before.
        assert!(parse(&[]).unwrap().restore);
        for a in [
            "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}",
            "shell:Downloads",
            "SHELL:RecycleBinFolder",
            r"/select,C:\Windows\notepad.exe",
            r"/e,C:\",
            "/n",
        ] {
            assert_eq!(
                parse(&[a]).unwrap().explorer,
                vec![OsString::from(a)],
                "{a}"
            );
        }
        // Explorer's switch with its path as a second word.
        assert_eq!(parse(&["/e,", r"C:\x"]).unwrap().explorer.len(), 2);
    }

    #[test]
    fn set_and_unset_explorer_take_no_folder() {
        assert_eq!(parse(&["--set-explorer"]).unwrap().set_explorer, Some(true));
        assert_eq!(
            parse(&["--unset-explorer"]).unwrap().set_explorer,
            Some(false)
        );
        assert_eq!(parse(&["some/dir"]).unwrap().set_explorer, None);
        assert!(parse(&["--set-explorer", "C:\\"]).is_err());
        let a = parse(&["--unset-explorer"]).unwrap();
        assert!(!a.restore && a.explorer.is_empty(), "no window, no tabs");
    }

    #[test]
    fn explorer_switch_paths_are_quoted_on_their_own() {
        let line = |a: &str| explorer_command_line(&[a.into()]);
        assert_eq!(
            line(r"/select,C:\a b\x.txt"),
            [OsString::from(r#"/select,"C:\a b\x.txt""#)]
        );
        assert_eq!(
            line(r"/select,C:\x.txt"),
            [OsString::from(r"/select,C:\x.txt")]
        );
        assert_eq!(
            line(r"/select,C:\a,b.txt"),
            [OsString::from(r#"/select,"C:\a,b.txt""#)]
        );
        assert_eq!(
            line(r"/root,C:\,/select,C:\x"),
            [OsString::from(r"/root,C:\,/select,C:\x")]
        );
        assert_eq!(
            line("shell:My Music"),
            [OsString::from(r#""shell:My Music""#)]
        );
        assert_eq!(line("::{x}"), [OsString::from("::{x}")]);
        assert_eq!(line("/n"), [OsString::from("/n")]);
    }

    #[test]
    fn the_last_tabs_come_back_only_without_a_folder() {
        assert!(!parse(&["some/dir"]).unwrap().restore);
        assert!(parse(&["--split"]).unwrap().restore);
        assert!(!parse(&["--scroll-bench"]).unwrap().restore);
    }
}
