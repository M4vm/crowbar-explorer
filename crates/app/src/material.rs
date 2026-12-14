//! Material icons (Material Icon Theme, MIT: `assets/material-icons`): an
//! icon for each file type by name or extension, and for each folder by its
//! name or by the project it holds.
//!
//! The SVGs are built into the exe; each (icon, size) is drawn once with
//! resvg on a thread of its own and kept for the session. Until it is
//! ready, and for types the theme does not know or files with their own
//! icon (programs, shortcuts), the shell's icon is shown.

use crossbeam_channel::{Receiver, Sender};
use crowbar_index::Badge;
use egui::{ColorImage, TextureHandle, TextureId, TextureOptions};
use std::collections::HashMap;
use std::sync::OnceLock;

include!(concat!(env!("OUT_DIR"), "/material_icons.rs"));

/// The theme's name table (see `tools/vendor_material_icons.py`).
const MAP: &str = include_str!("../../../assets/material-icons/map.tsv");

/// Extensions whose files have an icon of their own: the shell's is better.
const OWN: [&str; 7] = ["exe", "lnk", "ico", "cur", "url", "cpl", "scr"];

/// How big a corner mark is next to the folder it sits on.
const CORNER: f32 = 0.62;

/// An icon to draw: a theme icon, and maybe a smaller one in its bottom
/// right corner (a project with no folder icon of its own, as Iconizer
/// draws them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Look {
    pub base: &'static str,
    pub corner: Option<&'static str>,
}

impl Look {
    fn plain(base: &'static str) -> Look {
        Look { base, corner: None }
    }
}

#[derive(Default)]
struct Table {
    extensions: HashMap<&'static str, &'static str>,
    names: HashMap<&'static str, &'static str>,
    folders: HashMap<&'static str, &'static str>,
    light_extensions: HashMap<&'static str, &'static str>,
    light_names: HashMap<&'static str, &'static str>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = Table::default();
        for line in MAP.lines().filter(|l| !l.starts_with('#')) {
            let mut parts = line.split('\t');
            let (Some(kind), Some(key), Some(icon)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let map = match kind {
                "e" => &mut t.extensions,
                "n" => &mut t.names,
                "d" => &mut t.folders,
                "E" => &mut t.light_extensions,
                "N" => &mut t.light_names,
                _ => continue,
            };
            map.insert(key, icon);
        }
        t
    })
}

/// The SVG of theme icon `name`.
fn svg(name: &str) -> Option<&'static [u8]> {
    SVGS.binary_search_by(|(n, _)| (*n).cmp(name))
        .ok()
        .map(|i| SVGS[i].1)
}

/// The folder look for a project: the theme's own folder icon where it has
/// one, else a plain folder with the language's icon in the corner.
fn project(badge: Badge) -> Option<Look> {
    let folder = |base| Some(Look::plain(base));
    let corner = |icon| {
        Some(Look {
            base: "folder",
            corner: Some(icon),
        })
    };
    match badge {
        Badge::Rust => folder("folder-rust"),
        Badge::Node => folder("folder-node"),
        Badge::Python => folder("folder-python"),
        Badge::Java => folder("folder-java"),
        Badge::Go => folder("folder-go"),
        Badge::Unity => folder("folder-unity"),
        Badge::Godot => folder("folder-godot"),
        Badge::Git => folder("folder-git"),
        Badge::DotNet => corner("csharp"),
        Badge::Cpp => corner("cpp"),
        Badge::VisualStudio => corner("visualstudio"),
        Badge::Rojo => corner("roblox"),
        Badge::Unreal => None,
    }
}

/// The look of a file or folder called `name` (a leaf, not a path), or
/// `None` where the shell's icon is better.
pub fn look_of(name: &str, is_dir: bool, badge: Option<Badge>, light: bool) -> Option<Look> {
    let t = table();
    let lower = name.to_lowercase();
    if is_dir {
        if let Some(look) = badge.and_then(project) {
            return Some(look);
        }
        let base = t.folders.get(lower.as_str()).copied().unwrap_or("folder");
        return Some(Look::plain(base));
    }
    let pick = |light_map: &HashMap<&'static str, &'static str>,
                map: &HashMap<&'static str, &'static str>,
                key: &str| {
        light
            .then(|| light_map.get(key))
            .flatten()
            .or_else(|| map.get(key))
            .copied()
    };
    if let Some(icon) = pick(&t.light_names, &t.names, &lower) {
        return Some(Look::plain(icon));
    }
    let ext = lower.rsplit('.').next().filter(|e| e.len() < lower.len())?;
    if OWN.contains(&ext) {
        return None;
    }
    // Longest suffix first: "a.spec.ts" tries "spec.ts", then "ts".
    lower
        .match_indices('.')
        .map(|(i, _)| &lower[i + 1..])
        .find_map(|suffix| pick(&t.light_extensions, &t.extensions, suffix))
        .map(Look::plain)
}

/// Draws `look` at `px` square: RGBA, premultiplied.
fn draw(look: Look, px: u32) -> Option<ColorImage> {
    use resvg::{tiny_skia, usvg};
    let mut pixmap = tiny_skia::Pixmap::new(px, px)?;
    let mut paint = |name: &str, size: f32, at: (f32, f32)| -> Option<()> {
        let tree = usvg::Tree::from_data(
            svg(name)?,
            &usvg::Options::default(),
            &usvg::Resolvers::default(),
        )
        .ok()?;
        let s = tree.size();
        let scale = size / s.width().max(s.height());
        let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(at.0, at.1);
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        Some(())
    };
    let full = px as f32;
    paint(look.base, full, (0.0, 0.0))?;
    if let Some(corner) = look.corner {
        let size = full * CORNER;
        paint(corner, size, (full - size, full - size))?;
    }
    Some(ColorImage::from_rgba_premultiplied(
        [px as usize, px as usize],
        pixmap.data(),
    ))
}

enum Slot {
    Pending,
    Ready(TextureHandle),
    Failed,
}

/// Theme icons as textures, drawn on a thread of their own.
pub struct Material {
    ctx: egui::Context,
    textures: HashMap<(Look, u32), Slot>,
    asks: Sender<(Look, u32)>,
    answers: Receiver<(Look, u32, Option<ColorImage>)>,
}

impl Material {
    pub fn new(ctx: &egui::Context) -> Self {
        let (asks, work) = crossbeam_channel::unbounded::<(Look, u32)>();
        let (send, answers) = crossbeam_channel::unbounded();
        let repaint = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("crowbar-material".into())
            .spawn(move || {
                table(); // ready before the first frame asks
                for (look, px) in work {
                    if send.send((look, px, draw(look, px))).is_err() {
                        return;
                    }
                    repaint.request_repaint();
                }
            });
        Self {
            ctx: ctx.clone(),
            textures: HashMap::new(),
            asks,
            answers,
        }
    }

    /// Takes finished icons; call once per frame.
    pub fn poll(&mut self) {
        for (look, px, image) in self.answers.try_iter() {
            let slot = match image {
                Some(image) => {
                    let name = format!("material:{}:{px}", look.base);
                    Slot::Ready(self.ctx.load_texture(name, image, TextureOptions::LINEAR))
                }
                None => Slot::Failed,
            };
            self.textures.insert((look, px), slot);
        }
    }

    /// `look` at `px`, once drawn; asks for it the first time.
    pub fn get(&mut self, look: Look, px: u32) -> Option<TextureId> {
        match self.textures.get(&(look, px)) {
            Some(Slot::Ready(t)) => Some(t.id()),
            Some(Slot::Pending | Slot::Failed) => None,
            None => {
                self.textures.insert((look, px), Slot::Pending);
                let _ = self.asks.send((look, px));
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(name: &str, is_dir: bool) -> Option<&'static str> {
        look_of(name, is_dir, None, false).map(|l| l.base)
    }

    #[test]
    fn files_get_their_type_icon() {
        assert_eq!(base("main.rs", false), Some("rust"));
        assert_eq!(base("Cargo.toml", false), Some("toml"));
        assert_eq!(base("package.json", false), Some("nodejs"));
        assert_eq!(base("REPORT.PDF", false), Some("pdf"));
        assert_eq!(base("song.flac", false), Some("audio"));
        assert_eq!(base("place.rbxl", false), Some("roblox"));
        assert_eq!(base("app.spec.ts", false), base("x.spec.ts", false));
    }

    #[test]
    fn programs_and_unknown_types_keep_the_shell_icon() {
        assert_eq!(base("setup.exe", false), None);
        assert_eq!(base("Firefox.lnk", false), None);
        assert_eq!(base("data.zzqq", false), None);
        assert_eq!(base("noextension", false), None);
    }

    #[test]
    fn folders_by_name_and_by_project() {
        assert_eq!(base("src", true), Some("folder-src"));
        assert_eq!(base("Downloads", true), base("downloads", true));
        assert_eq!(base("holiday 2026", true), Some("folder"));
        let rust = look_of("anything", true, Some(Badge::Rust), false).unwrap();
        assert_eq!(rust, Look::plain("folder-rust"));
        let roblox = look_of("mobstorm", true, Some(Badge::Rojo), false).unwrap();
        assert_eq!(roblox.corner, Some("roblox"));
        // No folder icon and no corner for Unreal: the name decides.
        assert_eq!(
            look_of("src", true, Some(Badge::Unreal), false).unwrap(),
            Look::plain("folder-src")
        );
    }

    #[test]
    fn light_mode_takes_the_light_variant() {
        assert_eq!(base("a.toml", false), Some("toml"));
        assert_eq!(
            look_of("a.toml", false, None, true).map(|l| l.base),
            Some("toml_light")
        );
    }

    /// `cargo test --release -p crowbar-app material_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn material_timing() {
        let t = std::time::Instant::now();
        let n = table().extensions.len() + table().names.len() + table().folders.len();
        println!(
            "table: {n} names in {:.2} ms",
            t.elapsed().as_secs_f64() * 1e3
        );
        let t = std::time::Instant::now();
        for _ in 0..100_000 {
            std::hint::black_box(look_of("Some File.spec.ts", false, None, false));
        }
        println!("look_of: {:.0} ns", t.elapsed().as_secs_f64() * 1e9 / 1e5);
        for px in [16, 32, 48, 256] {
            let t = std::time::Instant::now();
            for (name, _) in SVGS {
                std::hint::black_box(draw(Look::plain(name), px));
            }
            let each = t.elapsed().as_secs_f64() * 1e6 / SVGS.len() as f64;
            println!("draw {px} px: {each:.0} us an icon ({} icons)", SVGS.len());
        }
    }

    #[test]
    fn every_icon_in_the_table_is_built_in_and_draws() {
        let t = table();
        let all = t
            .extensions
            .values()
            .chain(t.names.values())
            .chain(t.folders.values())
            .chain(t.light_extensions.values())
            .chain(t.light_names.values());
        for icon in all {
            assert!(svg(icon).is_some(), "{icon}");
        }
        for b in Badge::ALL {
            for name in project(b)
                .into_iter()
                .flat_map(|l| [Some(l.base), l.corner])
                .flatten()
            {
                assert!(svg(name).is_some(), "{b:?}: {name}");
            }
        }
        for (name, _) in SVGS {
            let image = draw(Look::plain(name), 32).unwrap_or_else(|| panic!("{name}"));
            assert!(image.pixels().iter().any(|p| p.a() > 0), "{name} is empty");
        }
    }
}
