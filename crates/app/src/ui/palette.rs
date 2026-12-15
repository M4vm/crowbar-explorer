//! The command palette's window: a text field and the matching entries,
//! over the top of the window. Arrows move, Enter runs, Esc or a click
//! elsewhere closes.

use crate::palette::{rank, Entry, Palette};
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{Align2, Color32, Key, Modifiers, Pos2, Rect, Sense, TextStyle, Vec2};

/// The window's width, at most.
const WIDTH: f32 = 600.0;
/// Rows shown before the list scrolls.
const ROWS: usize = 12;

/// Draws the palette; the entry picked, if any. Closes it on Esc or a
/// click elsewhere.
pub fn show(ctx: &egui::Context, palette: &mut Palette, entries: &[Entry]) -> Option<Entry> {
    let mut all: Vec<Entry> = Vec::with_capacity(entries.len() + 1);
    all.extend(crate::palette::path_entry(&palette.query));
    all.extend_from_slice(entries);
    let found = rank(&all, &palette.query, palette.used());
    palette.chosen = palette.chosen.min(found.len().saturating_sub(1));

    let key = |k: Key| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k));
    let mut picked = None;
    let mut moved = false;
    if key(Key::Escape) {
        palette.close();
        return None;
    }
    if key(Key::ArrowDown) && !found.is_empty() {
        palette.chosen = (palette.chosen + 1) % found.len();
        moved = true;
    }
    if key(Key::ArrowUp) && !found.is_empty() {
        palette.chosen = (palette.chosen + found.len() - 1) % found.len();
        moved = true;
    }
    if key(Key::PageDown) {
        palette.chosen = (palette.chosen + ROWS).min(found.len().saturating_sub(1));
        moved = true;
    }
    if key(Key::PageUp) {
        palette.chosen = palette.chosen.saturating_sub(ROWS);
        moved = true;
    }
    if key(Key::Enter) {
        picked = found.get(palette.chosen).map(|f| f.index);
    }

    let width = WIDTH.min(ctx.content_rect().width() - 40.0);
    let area = egui::Area::new(egui::Id::unique("command palette"))
        .order(egui::Order::Foreground)
        .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 56.0))
        .show(ctx, |ui| {
            let frame = crate::ui::dialog_frame(ui.style()).inner_margin(8);
            frame.show(ui, |ui| {
                ui.set_width(width);
                let before = palette.query.clone();
                // The query: a search glyph and a bare field over a hairline.
                let response = ui
                    .horizontal(|ui| {
                        ui.add_space(10.0);
                        let muted = crate::theme::muted(ui.visuals());
                        if crate::ui::command_bar::have_icons() {
                            ui.label(
                                egui::RichText::new(
                                    crate::ui::command_bar::glyph::SEARCH.to_string(),
                                )
                                .font(egui::FontId::new(
                                    15.0,
                                    egui::FontFamily::Name(
                                        crate::ui::command_bar::ICON_FAMILY.into(),
                                    ),
                                ))
                                .color(muted),
                            );
                        }
                        let field = egui::TextEdit::singleline(&mut palette.query)
                            .hint_text("Type a command, a place or a path")
                            .desired_width(f32::INFINITY)
                            .frame(egui::Frame::NONE)
                            .font(egui::FontId::proportional(15.0))
                            .margin(Vec2::new(4.0, 10.0));
                        ui.add(field)
                    })
                    .inner;
                let line = ui.cursor().top();
                ui.painter().hline(
                    ui.max_rect().x_range(),
                    line,
                    egui::Stroke::new(1.0, crate::theme::hairline(ui.visuals())),
                );
                if palette.focus {
                    response.request_focus();
                    palette.focus = false;
                }
                if palette.query != before {
                    palette.chosen = 0;
                    moved = true;
                }
                ui.add_space(6.0);
                if found.is_empty() {
                    let muted = crate::theme::muted(ui.visuals());
                    ui.horizontal(|ui| {
                        ui.add_space(14.0);
                        ui.label(egui::RichText::new("No matches").color(muted));
                    });
                    ui.add_space(6.0);
                    return;
                }
                let row_height = 36.0;
                egui::ScrollArea::vertical()
                    .max_height(row_height * ROWS as f32)
                    .auto_shrink([false, true])
                    .show_rows(ui, row_height, found.len(), |ui, range| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for n in range {
                            let f = &found[n];
                            let entry = &all[f.index];
                            let chosen = n == palette.chosen;
                            let (rect, r) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), row_height),
                                Sense::click(),
                            );
                            if chosen && moved {
                                ui.scroll_to_rect(rect, None);
                            }
                            if r.hovered() && ui.input(|i| i.pointer.delta() != Vec2::ZERO) {
                                palette.chosen = n;
                            }
                            if r.clicked() {
                                picked = Some(f.index);
                            }
                            row(ui, rect, entry, &f.hits, chosen);
                        }
                    });
            });
        });
    if area.response.clicked_elsewhere() && picked.is_none() {
        palette.close();
    }
    let entry = all.get(picked?)?.clone();
    if !entry.enabled {
        return None;
    }
    palette.ran(&entry.title);
    palette.close();
    Some(entry)
}

/// One entry: the title with its matched letters in the accent's ink, the
/// detail muted after it, the shortcut as a keycap on the right.
fn row(ui: &egui::Ui, rect: Rect, entry: &Entry, hits: &[usize], chosen: bool) {
    let v = ui.visuals();
    let inner = rect.shrink2(Vec2::new(0.0, 1.0));
    if chosen {
        ui.painter().rect_filled(inner, 6.0, v.selection.bg_fill);
        crate::ui::row_mark(ui.painter(), inner, v);
    }
    let (text, weak) = if entry.enabled {
        (v.text_color(), v.weak_text_color())
    } else {
        (v.weak_text_color(), v.weak_text_color().gamma_multiply(0.7))
    };
    let ink = if entry.enabled {
        crate::theme::accent(v)
    } else {
        text
    };
    let font = TextStyle::Body.resolve(ui.style());
    let small = TextStyle::Small.resolve(ui.style());
    let mut right = inner.right() - 10.0;
    if !entry.keys.is_empty() {
        let width = crate::ui::keycap_width(ui, entry.keys);
        crate::ui::keycap(ui, right - width, inner.center().y, entry.keys);
        right -= width + 12.0;
    }
    let mut job = LayoutJob::default();
    for (i, c) in entry.title.chars().enumerate() {
        let hit = hits.contains(&i);
        let format = TextFormat {
            font_id: font.clone(),
            color: if hit { ink } else { text },
            ..Default::default()
        };
        job.append(&c.to_string(), 0.0, format);
    }
    if !entry.detail.is_empty() {
        job.append(
            &entry.detail,
            10.0,
            TextFormat {
                font_id: small,
                color: if entry.enabled {
                    crate::theme::muted(v)
                } else {
                    weak
                },
                valign: egui::Align::Center,
                ..Default::default()
            },
        );
    }
    let left = inner.left() + 14.0;
    job.wrap = TextWrapping::truncate_at_width((right - left).max(20.0));
    let galley = ui.painter().layout_job(job);
    let at = Pos2::new(left, inner.center().y - galley.size().y / 2.0);
    ui.painter().galley(at, galley, Color32::PLACEHOLDER);
}
