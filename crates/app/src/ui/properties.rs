//! The Properties window (Linux), laid out as Dolphin's: four tabs, labels
//! on the left of what they name, OK and Cancel at the bottom. Edits are
//! written on OK; Esc, Cancel, and a click outside with nothing edited,
//! close it.

use crate::properties::{
    bytes_text, count_text, full_date, relative_date, Access, Level, NotesEdit, Of, Properties,
    SumState, Tab, Verdict, CLASSES,
};
use crowbar_fs_engine::properties::{Account, Sum};
use egui::{Color32, RichText, Sense, Ui};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

const WIDTH: f32 = 460.0;
/// The tabs' content: the same for all, so the window keeps its size.
const HEIGHT: f32 = 400.0;
const MARGIN: f32 = 20.0;
/// The column of labels.
const LABELS: f32 = 112.0;
const GAP: f32 = 14.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Ok,
    Cancel,
}

/// Draws the window, with `icon` for its items; what was pressed, if
/// anything.
pub fn show(
    ctx: &egui::Context,
    props: &mut Properties,
    icon: Option<egui::TextureId>,
) -> Option<Answer> {
    let mut answer = None;
    let frame = crate::ui::dialog_frame(&ctx.global_style()).inner_margin(0);
    let edges = frame.total_margin().sum().y;
    let modal = egui::Modal::new(egui::Id::unique("properties"))
        .frame(frame)
        .show(ctx, |ui| {
            crate::ui::dialog_style(ui);
            let screen = ctx.content_rect().size();
            let width = WIDTH.min(screen.x - 32.0);
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(MARGIN as i8, 12))
                .show(ui, |ui| {
                    let title = format!("Properties for {}", props.title);
                    let title = RichText::new(title).font(crate::ui::semibold(15.0));
                    ui.add(egui::Label::new(title).truncate());
                });
            tabs(ui, props, width);
            let list = crate::ui::dialog_list(ui, edges, HEIGHT);
            ui.add_enabled_ui(!props.applying(), |ui| {
                crate::ui::list_area(list.height)
                    .id_salt(("properties tab", props.tab.name()))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Inside: the scroll bar keeps to the margin.
                        egui::Frame::new()
                            .inner_margin(egui::Margin::symmetric(MARGIN as i8, 16))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 8.0;
                                if content(ui, props, icon) {
                                    answer = Some(Answer::Ok);
                                }
                            });
                    });
            });
            let list_end = ui.min_rect().height();
            line(ui, width);
            if let Some(e) = &props.error {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(MARGIN as i8, 8))
                    .show(ui, |ui| {
                        ui.set_max_height(80.0);
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    });
            }
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(MARGIN as i8, 12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if props.applying() {
                            crate::ui::spinner(ui);
                            ui.label("Applying\u{2026}");
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let stop = if props.applying() { "Stop" } else { "Cancel" };
                            let cancel = egui::Button::new(stop).min_size(egui::vec2(96.0, 32.0));
                            if ui.add(cancel).clicked() {
                                answer = Some(Answer::Cancel);
                            }
                            if crate::ui::primary_button(ui, "OK", !props.applying()).clicked() {
                                answer = Some(Answer::Ok);
                            }
                        });
                    });
                });
            list.end(ui, list_end);
        });
    if modal.should_close() && answer.is_none() {
        let outside = modal.backdrop_response.clicked();
        if !(props.applying() || outside && props.edited()) {
            answer = Some(Answer::Cancel);
        }
    }
    answer
}

/// The chosen tab. True when Enter in it asks for OK.
fn content(ui: &mut Ui, props: &mut Properties, icon: Option<egui::TextureId>) -> bool {
    match props.tab {
        Tab::General if props.chooser.open => chooser(ui, props),
        Tab::General => return general(ui, props, icon),
        Tab::Permissions => match &mut props.access {
            Some(access) => permissions(ui, access),
            None => waiting(ui, props.error.is_none()),
        },
        Tab::Checksums => checksums(ui, props),
        Tab::Details => details(ui, props),
    }
    false
}

/// A hairline across the window.
fn line(ui: &mut Ui, width: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 1.0), Sense::hover());
    let color = crate::theme::hairline(ui.visuals());
    ui.painter().rect_filled(rect, 0.0, color);
}

/// The row of tabs, equally wide, the chosen one marked on top.
fn tabs(ui: &mut Ui, props: &mut Properties, width: f32) {
    let tabs = props.tabs();
    let each = width / tabs.len() as f32;
    let (row, _) = ui.allocate_exact_size(egui::vec2(width, 38.0), Sense::hover());
    let visuals = ui.visuals().clone();
    let edge = egui::Stroke::new(1.0, crate::theme::hairline(&visuals));
    ui.painter()
        .rect_filled(row, 0.0, crate::theme::chrome_fill(&visuals));
    ui.painter().hline(row.x_range(), row.top(), edge);
    ui.painter().hline(row.x_range(), row.bottom(), edge);
    for (i, tab) in tabs.into_iter().enumerate() {
        let left = row.left() + each * i as f32;
        let rect =
            egui::Rect::from_min_size(egui::pos2(left, row.top()), egui::vec2(each, row.height()));
        let id = ui.scope_id().with(("properties tab", tab.name()));
        let r = ui.interact(rect, id, Sense::click());
        let chosen = props.tab == tab;
        r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, chosen, tab.name()));
        if r.clicked() {
            props.tab = tab;
        }
        let painter = ui.painter();
        if chosen {
            painter.rect_filled(rect, 0.0, crate::theme::pick_fill(&visuals));
            let mark = egui::Rect::from_min_size(rect.min, egui::vec2(each, 3.0));
            painter.rect_filled(mark, 0.0, crate::theme::accent(&visuals));
        } else if r.hovered() || r.has_focus() {
            painter.rect_filled(rect, 0.0, crate::theme::raised(&visuals));
        }
        let color = if chosen {
            visuals.strong_text_color()
        } else {
            visuals.text_color()
        };
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            tab.name(),
            egui::TextStyle::Body.resolve(ui.style()),
            color,
        );
    }
}

/// `label:` at the right edge of its column, then what it names.
fn row<R>(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    // The label sits on the first line of controls and of text alike.
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        let height = ui.spacing().interact_size.y;
        ui.allocate_ui_with_layout(
            egui::vec2(LABELS, height),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.set_min_size(egui::vec2(LABELS, height));
                if !label.is_empty() {
                    let weak = ui.visuals().weak_text_color();
                    ui.label(RichText::new(format!("{label}:")).color(weak));
                }
            },
        );
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
            add(ui)
        })
        .inner
    })
    .inner
}

/// A row of plain text, which can be selected and copied.
fn fact(ui: &mut Ui, label: &str, value: &str) {
    text_rows(ui);
    row(ui, label, |ui| {
        ui.add(egui::Label::new(value).wrap().selectable(true))
    });
}

/// Rows of text need less room than rows of controls.
fn text_rows(ui: &mut Ui) {
    let body = ui.text_style_height(&egui::TextStyle::Body);
    ui.spacing_mut().interact_size.y = body;
}

/// A spinner where something is still being read.
fn waiting(ui: &mut Ui, on: bool) {
    if on {
        ui.vertical_centered(crate::ui::spinner);
    }
}

/// The General tab. True when Enter in the name asks for OK.
fn general(ui: &mut Ui, props: &mut Properties, icon: Option<egui::TextureId>) -> bool {
    let mut ok = false;
    row(ui, "", |ui| {
        let top = ui.max_rect().min;
        if let Some(icon) = icon {
            let at = egui::pos2(top.x - GAP - LABELS / 2.0, top.y + 24.0);
            let rect = egui::Rect::from_center_size(at, egui::vec2(48.0, 48.0));
            egui::Image::new((icon, rect.size())).paint_at(ui, rect);
        }
        ui.set_min_height(48.0);
        ui.add_space(8.0);
        match &mut props.name {
            Some(name) => {
                let r = ui.add(crate::ui::field(name).desired_width(f32::INFINITY));
                ok = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            }
            None => {
                let title = match &props.facts {
                    Some(f) if props.item().is_none() => count_text(f.files, f.folders),
                    _ => props.title.clone(),
                };
                ui.add_space(6.0);
                ui.add(egui::Label::new(title).wrap());
            }
        }
    });
    ui.add_space(4.0);
    let width = ui.available_width();
    line(ui, width);
    ui.add_space(4.0);
    let Some(facts) = props.facts.clone() else {
        waiting(ui, props.error.is_none());
        return ok;
    };
    if let Some(kind) = props.kind.as_ref().filter(|k| !k.mime.is_empty()) {
        ui.scope(|ui| fact(ui, "Type", &kind.name));
        let default = props.default.as_ref();
        let app = default.or_else(|| kind.apps.iter().find(|a| a.default).or(kind.apps.first()));
        let name = app.map(|a| a.name.clone());
        let open = row(ui, "Open with", |ui| {
            // In a row: on its own this layout takes all the height left.
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let open = ui.button("Change\u{2026}").clicked();
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let text = match name {
                            Some(name) => RichText::new(name),
                            None => RichText::new("No associated application")
                                .color(crate::theme::muted(ui.visuals())),
                        };
                        ui.add(egui::Label::new(text).truncate());
                    });
                    open
                })
                .inner
            })
            .inner
        });
        if open {
            props.chooser.open = true;
            props.chooser.filter.clear();
        }
    }
    ui.scope(|ui| {
        if let Some(target) = &facts.target {
            fact(ui, "Points to", target);
        }
        if let Some(location) = &facts.location {
            fact(ui, "Location", location);
        }
        match (&props.folders, facts.folders) {
            (_, 0) => {
                fact(ui, "Size", &bytes_text(facts.bytes));
                fact(ui, "Size on disk", &bytes_text(facts.on_disk));
            }
            (Some(inside), _) => {
                fact(ui, "Size", &bytes_text(facts.bytes + inside.bytes));
                let mut contents = count_text(inside.files, inside.dirs);
                if inside.errors > 0 {
                    let n = crate::format::thousands(inside.errors);
                    contents.push_str(&format!(" ({n} could not be read)"));
                }
                fact(ui, "Contents", &contents);
            }
            (None, _) => {
                text_rows(ui);
                row(ui, "Size", |ui| {
                    ui.horizontal(|ui| {
                        crate::ui::spinner_of(ui, 14.0);
                        let muted = crate::theme::muted(ui.visuals());
                        ui.label(RichText::new("Adding up\u{2026}").color(muted));
                    });
                });
            }
        }
        for (label, time) in [
            ("Created", facts.created),
            ("Modified", facts.modified),
            ("Accessed", facts.accessed),
        ] {
            if let Some(time) = time {
                fact(ui, label, &full_date(time));
            }
        }
        if let Some((total, free)) = props.space {
            row(ui, "Free space", |ui| {
                let used = total.saturating_sub(free);
                let part = used as f32 / total.max(1) as f32;
                ui.label(format!(
                    "{} free of {} ({:.0}% used)",
                    crate::format::total(free),
                    crate::format::total(total),
                    part * 100.0
                ));
                ui.add_space(2.0);
                let size = egui::vec2(ui.available_width(), 6.0);
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                let v = ui.visuals();
                crate::ui::gauge(
                    ui.painter(),
                    rect,
                    part,
                    crate::theme::bar_fill(v),
                    crate::theme::control_line(v),
                    v.window_fill,
                );
            });
        }
    });
    ok
}

/// The programs to choose the default from, in place of the General tab.
fn chooser(ui: &mut Ui, props: &mut Properties) {
    let Some(kind) = &props.kind else {
        return;
    };
    let mut close = false;
    ui.horizontal(|ui| {
        close = ui.button("Back").clicked();
        ui.add(
            crate::ui::field(&mut props.chooser.filter)
                .desired_width(f32::INFINITY)
                .hint_text("Find a program"),
        );
    });
    let weak = ui.visuals().weak_text_color();
    let what = format!("Default program for this type ({}):", kind.name);
    ui.label(RichText::new(what).color(weak));
    let filter = props.chooser.filter.trim().to_lowercase();
    let now = props
        .default
        .as_ref()
        .or_else(|| kind.apps.iter().find(|a| a.default))
        .map(|a| a.id.clone());
    let mut picked = None;
    let mut found = false;
    ui.spacing_mut().item_spacing.y = 2.0;
    for (heading, apps) in [
        ("Made for it", &kind.apps),
        ("Other programs", &kind.others),
    ] {
        let mut shown = apps
            .iter()
            .filter(|a| a.name.to_lowercase().contains(&filter))
            .peekable();
        if shown.peek().is_none() {
            continue;
        }
        found = true;
        ui.add_space(8.0);
        let muted = crate::theme::muted(ui.visuals());
        ui.label(RichText::new(heading).small().color(muted));
        for app in shown {
            let size = egui::vec2(ui.available_width(), 28.0);
            let chosen = now.as_deref() == Some(app.id.as_str());
            let button = egui::Button::new((app.name.as_str(), egui::Atom::grow()))
                .selected(chosen)
                .stroke(egui::Stroke::NONE)
                .min_size(size);
            let r = ui.push_id(&app.id, |ui| ui.add(button)).inner;
            if chosen {
                crate::ui::row_mark(ui.painter(), r.rect, ui.visuals());
            }
            if r.clicked() {
                picked = Some(app.clone());
            }
        }
    }
    if !found {
        ui.add_space(8.0);
        ui.label("No program has this name.");
    }
    if let Some(app) = picked {
        // The one it is already: nothing to write.
        props.default = (!app.default).then_some(app);
        close = true;
    }
    if close {
        props.chooser.open = false;
    }
}

fn heading(ui: &mut Ui, text: &str) {
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(text).font(crate::ui::semibold(15.0)));
    });
    ui.add_space(4.0);
}

fn level_name(level: Level, of: Of) -> &'static str {
    match (level, of) {
        (Level::Forbidden, _) => "Forbidden",
        (Level::View, Of::Folders) => "Can Only View Content",
        (Level::Modify, Of::Folders) => "Can View & Modify Content",
        (Level::View, _) => "Can Only View",
        (Level::Modify, _) => "Can View & Modify",
    }
}

fn permissions(ui: &mut Ui, access: &mut Access) {
    heading(ui, "Access Permissions");
    if access.only_links {
        ui.vertical_centered(|ui| {
            ui.label("A link has no permissions of its own: they are those of what it leads to.");
        });
        return;
    }
    let can = access.rights.mode;
    ui.add_enabled_ui(can, |ui| {
        for (name, shift) in CLASSES {
            row(ui, name, |ui| {
                let now = access.level(shift);
                let text = match now {
                    Some(level) => level_name(level, access.of),
                    None if access.bit(0o4 << shift).is_none()
                        || access.bit(0o2 << shift).is_none() =>
                    {
                        "Varying (No Change)"
                    }
                    None => "Special",
                };
                egui::ComboBox::from_id_salt(("access", name))
                    .width(210.0)
                    .selected_text(text)
                    .show_ui(ui, |ui| {
                        for level in [Level::Forbidden, Level::View, Level::Modify] {
                            let text = level_name(level, access.of);
                            if ui.selectable_label(now == Some(level), text).clicked() {
                                access.set_level(shift, level);
                            }
                        }
                    });
            });
        }
        match access.of {
            Of::Files => {
                row(ui, "Execute", |ui| {
                    let now = access.runs();
                    if let Some(on) = tick(ui, now, "Allow executing file as program") {
                        access.set_runs(on);
                    }
                });
            }
            Of::Folders => {
                const STICKY: u32 = 0o1000;
                row(ui, "Delete", |ui| {
                    let now = access.bit(STICKY);
                    let text = "Only the owner of an item can rename and delete it";
                    if let Some(on) = tick(ui, now, text) {
                        access.set_bit(STICKY, on);
                    }
                });
            }
            Of::Both => {}
        }
        if access.of != Of::Files {
            row(ui, "", |ui| {
                ui.checkbox(
                    &mut access.inside,
                    "Apply to all subfolders and their contents",
                );
            });
        }
    });
    // Files and folders mean different things by "execute".
    if access.of != Of::Both {
        row(ui, "", |ui| {
            let button = egui::Button::new("Advanced Permissions").selected(access.advanced);
            if ui.add(button).clicked() {
                access.advanced = !access.advanced;
            }
        });
        if access.advanced {
            ui.add_enabled_ui(can, |ui| advanced(ui, access));
        }
    }
    let weak = ui.visuals().weak_text_color();
    if access.acl {
        let text = "Access rules (ACL) also apply here. Group is the most those may allow.";
        row(ui, "", |ui| ui.label(RichText::new(text).color(weak)));
    }
    if !can {
        let text = "Only the owner can change permissions.";
        row(ui, "", |ui| ui.label(RichText::new(text).color(weak)));
    }
    ui.add_space(12.0);
    heading(ui, "Ownership");
    account(ui, "User", &mut access.user, &access.rights.users);
    account(ui, "Group", &mut access.group, &access.rights.groups);
}

/// A tick box that can also be neither; the new value if clicked.
fn tick(ui: &mut Ui, now: Option<bool>, text: &str) -> Option<bool> {
    let mut on = now.unwrap_or(false);
    let r = ui.add(egui::Checkbox::new(&mut on, text).indeterminate(now.is_none()));
    r.clicked().then_some(on)
}

/// Every single permission, as `chmod` has them.
fn advanced(ui: &mut Ui, access: &mut Access) {
    let of = access.of;
    ui.vertical(|ui| {
        let muted = crate::theme::muted(ui.visuals());
        egui::Grid::new("advanced permissions")
            .num_columns(5)
            .min_col_width(56.0)
            .spacing([16.0, 4.0])
            .show(ui, |ui| {
                ui.label("");
                let open = if of == Of::Folders {
                    "Enter"
                } else {
                    "Execute"
                };
                for name in ["Read", "Write", open, "Special"] {
                    ui.label(RichText::new(name).color(muted));
                }
                ui.end_row();
                let special = [("Set UID", 0o4000), ("Set GID", 0o2000), ("Sticky", 0o1000)];
                for ((name, shift), (extra, extra_bit)) in CLASSES.into_iter().zip(special) {
                    ui.label(name);
                    for bit in [0o4 << shift, 0o2 << shift, 0o1 << shift] {
                        if let Some(on) = tick(ui, access.bit(bit), "") {
                            access.set_bit(bit, on);
                        }
                    }
                    if let Some(on) = tick(ui, access.bit(extra_bit), extra) {
                        access.set_bit(extra_bit, on);
                    }
                    ui.end_row();
                }
            });
        if let Some(text) = access.text() {
            ui.label(RichText::new(text).monospace().color(muted));
        }
    });
}

/// The user or the group: a choice where it can be changed.
fn account(ui: &mut Ui, label: &str, now: &mut Option<Account>, choices: &[Account]) {
    let name = now
        .as_ref()
        .map_or_else(|| "Varying (No Change)".to_owned(), |a| a.name.clone());
    row(ui, label, |ui| {
        if choices.is_empty() {
            let height = ui.spacing().interact_size.y;
            ui.horizontal(|ui| {
                ui.set_min_height(height);
                ui.label(name);
            });
            return;
        }
        let mut picked = None;
        egui::ComboBox::from_id_salt(("account", label))
            .width(140.0)
            .selected_text(name)
            .show_ui(ui, |ui| {
                for a in choices {
                    let chosen = now.as_ref().is_some_and(|n| n.id == a.id);
                    if ui.selectable_label(chosen, &a.name).clicked() {
                        picked = Some(a.clone());
                    }
                }
            });
        if picked.is_some() {
            *now = picked;
        }
    });
}

fn checksums(ui: &mut Ui, props: &mut Properties) {
    /// How long the clipboard has to answer.
    const PASTE: Duration = Duration::from_secs(1);
    ui.label(
        "Copy and paste a checksum in the field below.\n\
         A checksum is usually provided by the website you downloaded this file from.",
    );
    ui.add_space(4.0);
    if props.sums.pasting.is_some_and(|at| at.elapsed() < PASTE) {
        let pasted = ui.input_mut(|i| {
            let at = i
                .events
                .iter()
                .position(|e| matches!(e, egui::Event::Paste(_)))?;
            match i.events.remove(at) {
                egui::Event::Paste(text) => Some(text),
                _ => None,
            }
        });
        if let Some(text) = pasted {
            props.sums.expected = text.trim().to_owned();
            props.sums.pasting = None;
        }
    }
    let verdict = props.sums.verdict();
    // The app's own green, as the update notes and warnings have theirs.
    let good = if ui.visuals().dark_mode {
        Color32::from_rgb(0x5F, 0xD0, 0x7A)
    } else {
        Color32::from_rgb(0x1A, 0x7F, 0x37)
    };
    let error = ui.visuals().error_fg_color;
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Paste").clicked() {
                props.sums.pasting = Some(Instant::now());
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            }
            let edge = match verdict {
                Verdict::Match => Some(good),
                Verdict::Differs | Verdict::Invalid | Verdict::Unread => Some(error),
                _ => None,
            };
            if let Some(color) = edge {
                let w = &mut ui.visuals_mut().widgets;
                w.inactive.bg_stroke.color = color;
                w.hovered.bg_stroke.color = color;
            }
            ui.add(
                crate::ui::field(&mut props.sums.expected)
                    .desired_width(f32::INFINITY)
                    .hint_text("Expected checksum (MD5, SHA1, SHA256 or SHA512)"),
            );
        });
    });
    match verdict {
        Verdict::None => {}
        Verdict::Invalid => {
            ui.colored_label(
                error,
                "This is not an MD5, SHA1, SHA256 or SHA512 checksum.",
            );
        }
        Verdict::Checking => {
            ui.label("Checking\u{2026}");
        }
        Verdict::Match => {
            ui.colored_label(good, "The checksums match.");
        }
        Verdict::Differs => {
            ui.colored_label(
                error,
                "The checksums do not match. The download may be damaged, or the file \
                 may have been changed.",
            );
        }
        Verdict::Unread => {
            ui.colored_label(error, "The file could not be read.");
        }
    }
    let mut make = props.sums.to_make();
    ui.add_space(4.0);
    let width = ui.available_width();
    line(ui, width);
    ui.add_space(4.0);
    let total = props.facts.as_ref().map_or(0, |f| f.bytes);
    for sum in Sum::ALL {
        row(ui, sum.name(), |ui| match props.sums.state(sum) {
            SumState::Idle => {
                if ui.button("Calculate").clicked() {
                    make = Some(sum);
                }
            }
            SumState::Running { read } => {
                let part = read.load(Ordering::Relaxed) as f32 / total.max(1) as f32;
                ui.add(
                    egui::ProgressBar::new(part.min(1.0))
                        .fill(crate::theme::accent(ui.visuals()).gamma_multiply(0.7))
                        .show_percentage(),
                );
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
            SumState::Done(text) => {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(text.clone());
                    }
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.add_space(6.0);
                        let text = RichText::new(text).monospace().size(11.0);
                        ui.add(egui::Label::new(text).wrap().selectable(true));
                    });
                });
            }
            SumState::Failed(e) => {
                ui.colored_label(error, e);
                if ui.button("Try again").clicked() {
                    make = Some(sum);
                }
            }
        });
    }
    if let Some(sum) = make {
        props.calculate(sum);
    }
}

fn details(ui: &mut Ui, props: &mut Properties) {
    let Some(facts) = &props.facts else {
        waiting(ui, props.error.is_none());
        return;
    };
    ui.scope(|ui| {
        if let Some(kind) = &props.kind {
            fact(ui, "Type", &kind.name);
        }
        if facts.folders == 0 {
            fact(ui, "Size", &crate::format::total(facts.bytes));
        } else if let Some(inside) = &props.folders {
            fact(ui, "Size", &crate::format::total(inside.bytes));
        }
        if let Some((w, h)) = props.pixels {
            fact(ui, "Dimensions", &format!("{w} \u{D7} {h} pixels"));
        }
        let now = SystemTime::now();
        for (label, time) in [
            ("Modified", facts.modified),
            ("Accessed", facts.accessed),
            ("Created", facts.created),
        ] {
            if let Some(time) = time {
                fact(ui, label, &relative_date(time, now));
            }
        }
    });
    match &mut props.notes {
        None => waiting(ui, props.error.is_none()),
        Some(None) => {
            let weak = ui.visuals().weak_text_color();
            let text = "Tags, ratings and comments cannot be kept on this disk.";
            row(ui, "", |ui| ui.label(RichText::new(text).color(weak)));
        }
        Some(Some(notes)) => notes_rows(ui, notes),
    }
}

fn notes_rows(ui: &mut Ui, notes: &mut NotesEdit) {
    row(ui, "Tags", |ui| {
        let mut gone = None;
        if !notes.new.tags.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                ui.spacing_mut().interact_size.y = 24.0;
                for (i, tag) in notes.new.tags.iter().enumerate() {
                    let button = egui::Button::new(format!("{tag}  \u{D7}"));
                    if ui.add(button).on_hover_text("Remove this tag").clicked() {
                        gone = Some(i);
                    }
                }
            });
        }
        if let Some(i) = gone {
            notes.new.tags.remove(i);
        }
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let typed = !notes.tag.trim().is_empty();
                let add = ui.add_enabled(typed, egui::Button::new("Add")).clicked();
                let r = ui.add(
                    crate::ui::field(&mut notes.tag)
                        .desired_width(f32::INFINITY)
                        .hint_text("New tag"),
                );
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if add || enter {
                    notes.add_tag();
                    r.request_focus();
                }
            });
        });
    });
    row(ui, "Rating", |ui| stars(ui, &mut notes.new.rating));
    row(ui, "Comment", |ui| {
        ui.add(
            egui::TextEdit::multiline(&mut notes.new.comment)
                .margin(egui::vec2(10.0, 7.0))
                .desired_rows(3)
                .desired_width(f32::INFINITY),
        );
    });
}

/// Five stars; `rating` counts halves. A click on the last lit star clears
/// them.
fn stars(ui: &mut Ui, rating: &mut u8) {
    const STAR: f32 = 22.0;
    let height = ui.spacing().interact_size.y;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        let cells: Vec<_> = (1..=5u8)
            .map(|n| {
                let (rect, r) = ui.allocate_exact_size(egui::vec2(STAR, height), Sense::click());
                r.widget_info(|| {
                    let name = format!("{n} of 5 stars");
                    egui::WidgetInfo::labeled(egui::Role::Button, true, name)
                });
                (n, rect, r)
            })
            .collect();
        let hovered = cells
            .iter()
            .find(|(.., r)| r.hovered())
            .map(|(n, ..)| n * 2);
        for (n, rect, r) in &cells {
            if r.clicked() {
                *rating = if *rating == n * 2 { 0 } else { n * 2 };
            }
            let lit = hovered
                .unwrap_or(*rating)
                .saturating_sub((n - 1) * 2)
                .min(2);
            star(ui, rect.center(), STAR / 2.0 - 2.0, f32::from(lit) / 2.0);
        }
    });
}

/// A star of radius `r`, its left `part` filled.
fn star(ui: &Ui, center: egui::Pos2, r: f32, part: f32) {
    let points: Vec<egui::Pos2> = (0..10)
        .map(|i| {
            let angle = std::f32::consts::PI * (i as f32 / 5.0 - 0.5);
            let r = if i % 2 == 0 { r } else { r * 0.42 };
            center + r * egui::vec2(angle.cos(), angle.sin())
        })
        .collect();
    let accent = crate::theme::accent(ui.visuals());
    let edge = if part > 0.0 {
        accent
    } else {
        ui.visuals().weak_text_color()
    };
    if part > 0.0 {
        // A fan around the centre: a star is not convex.
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(center, accent);
        for p in &points {
            mesh.colored_vertex(*p, accent);
        }
        for i in 0..10u32 {
            mesh.add_triangle(0, 1 + i, 1 + (i + 1) % 10);
        }
        let mut clip = ui.clip_rect();
        if part < 1.0 {
            clip.max.x = clip.max.x.min(center.x - r + 2.0 * r * part);
        }
        ui.painter().with_clip_rect(clip).add(mesh);
    }
    let stroke = egui::Stroke::new(1.2, edge);
    ui.painter().add(egui::Shape::closed_line(points, stroke));
}
