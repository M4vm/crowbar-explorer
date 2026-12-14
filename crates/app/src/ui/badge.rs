//! Project badges: a small pill after a folder's name ("● Rust") saying
//! what kind of project it holds. Short names and GitHub's language colours
//! (linguist), no logos.

use crowbar_index::Badge;
use egui::{Color32, FontId, Galley, Pos2, Rect, Sense, TextStyle, Ui, Vec2};
use std::sync::Arc;

/// The pill's text.
pub fn label(badge: Badge) -> &'static str {
    match badge {
        Badge::Git => "Git",
        Badge::VisualStudio => "VS",
        Badge::Cpp => "C++",
        Badge::Node => "Node",
        Badge::Python => "Python",
        Badge::Java => "Java",
        Badge::Go => "Go",
        Badge::DotNet => ".NET",
        Badge::Rust => "Rust",
        Badge::Unreal => "Unreal",
        Badge::Godot => "Godot",
        Badge::Unity => "Unity",
        Badge::Rojo => "Roblox",
    }
}

/// What the pill says on hover.
pub fn tip(badge: Badge) -> &'static str {
    match badge {
        Badge::Git => "A git repository (.git)",
        Badge::VisualStudio => "A Visual Studio solution (.sln)",
        Badge::Cpp => "A C or C++ project (CMakeLists.txt, meson.build, .vcxproj)",
        Badge::Node => "A JavaScript or TypeScript project (package.json)",
        Badge::Python => "A Python project (pyproject.toml, requirements.txt, setup.py)",
        Badge::Java => "A Java or Kotlin project (pom.xml, build.gradle)",
        Badge::Go => "A Go module (go.mod)",
        Badge::DotNet => "A .NET project (.csproj, .fsproj)",
        Badge::Rust => "A Rust crate (Cargo.toml)",
        Badge::Unreal => "An Unreal Engine project (.uproject)",
        Badge::Godot => "A Godot project (project.godot)",
        Badge::Unity => "A Unity project (ProjectSettings)",
        Badge::Rojo => "A Roblox project for Rojo (default.project.json)",
    }
}

/// The dot's colour: the language's colour on GitHub where there is one.
pub fn color(badge: Badge) -> Color32 {
    let hex = match badge {
        Badge::Git => 0xF05032,
        Badge::VisualStudio => 0x9B4F96,
        Badge::Cpp => 0xF34B7D,
        Badge::Node => 0xF1E05A,
        Badge::Python => 0x3572A5,
        Badge::Java => 0xB07219,
        Badge::Go => 0x00ADD8,
        Badge::DotNet => 0x178600,
        Badge::Rust => 0xDEA584,
        Badge::Unreal => 0x8A8A8A,
        Badge::Godot => 0x478CBF,
        Badge::Unity => 0x8A8A8A,
        Badge::Rojo => 0x00A2FF,
    };
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const DOT: f32 = 6.0;
const PAD: f32 = 6.0;
const GAP: f32 = 4.0;

fn text(ui: &Ui, badge: Badge, color: Color32) -> Arc<Galley> {
    let size = ui.text_style_height(&TextStyle::Small).max(11.0);
    ui.painter()
        .layout_no_wrap(label(badge).to_owned(), FontId::proportional(size), color)
}

/// How wide the pill is.
pub fn width(ui: &Ui, badge: Badge) -> f32 {
    PAD + DOT + GAP + text(ui, badge, Color32::PLACEHOLDER).size().x + PAD
}

/// Paints the pill with its left edge at `left`, centred on `mid_y`.
/// `solid` puts it on the page's colour first, for a pill over a picture.
pub fn paint(ui: &Ui, left: f32, mid_y: f32, badge: Badge, dimmed: bool, solid: bool) -> Rect {
    let visuals = ui.visuals();
    let ink = if dimmed {
        visuals.weak_text_color()
    } else {
        visuals.text_color()
    };
    let galley = text(ui, badge, ink);
    let size = Vec2::new(
        PAD + DOT + GAP + galley.size().x + PAD,
        galley.size().y + 2.0,
    );
    let rect = Rect::from_min_size(Pos2::new(left, mid_y - size.y / 2.0), size);
    let dot = color(badge);
    let alpha = if visuals.dark_mode { 0.22 } else { 0.16 };
    if solid {
        ui.painter()
            .rect_filled(rect, size.y / 2.0, crate::theme::content_fill(visuals));
    }
    ui.painter()
        .rect_filled(rect, size.y / 2.0, dot.gamma_multiply(alpha));
    ui.painter().circle_filled(
        Pos2::new(rect.left() + PAD + DOT / 2.0, rect.center().y),
        DOT / 2.0,
        dot,
    );
    ui.painter().galley(
        Pos2::new(
            rect.left() + PAD + DOT + GAP,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        ink,
    );
    rect
}

/// The pill as a widget in a horizontal layout, with its tip on hover.
pub fn show(ui: &mut Ui, badge: Badge, dimmed: bool) {
    let height = ui.text_style_height(&TextStyle::Small).max(11.0) + 4.0;
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width(ui, badge), height), Sense::hover());
    paint(ui, rect.left(), rect.center().y, badge, dimmed, false);
    response.on_hover_text(tip(badge));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_badge_has_a_short_label_and_a_tip() {
        for b in Badge::ALL {
            assert!(!label(b).is_empty() && label(b).len() <= 6, "{b:?}");
            assert!(tip(b).len() > 10, "{b:?}");
        }
    }
}
