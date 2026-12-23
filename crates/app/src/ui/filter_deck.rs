//! The search filters, to click: shown under the search box when it is
//! clicked, or by its filter button. Each click writes the filter into the
//! box, so the next one can be typed; the line below says in words what the
//! box asks for, or what a filter under the pointer would write.

use egui::{Align, Layout, RichText, Sense, Stroke, TextStyle, Ui, Vec2};

/// The panel's width at least, in points.
pub const WIDTH: f32 = 480.0;

/// What a click in the panel asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeckAsk {
    /// This search text.
    Text(String),
    /// Every result in the list.
    Results,
    /// The quick filter instead.
    QuickFilter,
}

struct Group {
    name: &'static str,
    key: &'static str,
    /// Several values can hold at once (with commas).
    many: bool,
    /// What a chip says, and the value it writes.
    chips: &'static [(&'static str, &'static str)],
}

const GROUPS: &[Group] = &[
    Group {
        name: "Kind",
        key: "type",
        many: true,
        chips: &[
            ("Pictures", "image"),
            ("Videos", "video"),
            ("Music", "audio"),
            ("Documents", "document"),
            ("Archives", "archive"),
            ("Code", "code"),
            ("Folders", "folder"),
        ],
    },
    Group {
        name: "Size",
        key: "size",
        many: false,
        chips: &[
            ("Empty", "0"),
            ("Under 1 MB", "<1mb"),
            ("Over 100 MB", ">100mb"),
            ("Over 1 GB", ">1gb"),
        ],
    },
    Group {
        name: "Changed",
        key: "modified",
        many: false,
        chips: &[
            ("Today", "today"),
            ("Last 7 days", "<7d"),
            ("Last 30 days", "<30d"),
            ("Over a year ago", ">1y"),
        ],
    },
    Group {
        name: "Ending",
        key: "ext",
        many: true,
        chips: &[
            (".pdf", "pdf"),
            (".jpg", "jpg"),
            (".png", "png"),
            (".mp4", "mp4"),
            (".zip", "zip"),
            (".txt", "txt"),
        ],
    },
];

/// The value of `word` if it is a filter `key`.
fn value_of<'w>(word: &'w str, key: &str) -> Option<&'w str> {
    let (k, value) = word.split_once(':')?;
    k.eq_ignore_ascii_case(key).then_some(value)
}

/// The values `text` holds for `group`, as its chips write them.
fn values(text: &str, group: &Group) -> Vec<String> {
    let mut found = Vec::new();
    for value in text
        .split_whitespace()
        .filter_map(|w| value_of(w, group.key))
    {
        let value = value.to_lowercase();
        if !group.many {
            found.push(value);
            continue;
        }
        for one in value.split(',').filter(|v| !v.is_empty()) {
            // "images" is as good as "image".
            let one = match group.key {
                "type" => one.strip_suffix('s').unwrap_or(one),
                _ => one.strip_prefix('.').unwrap_or(one),
            };
            if !found.iter().any(|f| f == one) {
                found.push(one.to_owned());
            }
        }
    }
    found
}

/// `text` with `value` of `group` put in, or taken out if it was there. The
/// other words stay; it ends with a space, to be typed on.
fn toggled(text: &str, group: &Group, value: &str) -> String {
    let mut now = values(text, group);
    let was = now.iter().any(|v| v == value);
    now.retain(|v| group.many && v != value);
    if !was {
        now.push(value.to_owned());
    }
    let filter = (!now.is_empty()).then(|| format!("{}:{}", group.key, now.join(",")));
    // In the place of the first one there, else at the end.
    let mut filter = Some(filter);
    let mut words: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        if value_of(word, group.key).is_none() {
            words.push(word.to_owned());
        } else if let Some(new) = filter.take() {
            words.extend(new);
        }
    }
    words.extend(filter.flatten());
    let mut out = words.join(" ");
    if !out.is_empty() {
        out.push(' ');
    }
    out
}

/// "a", "a or b", "a, b or c".
fn either(list: &[String]) -> String {
    match list {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} or {last}", first.join(", ")),
    }
}

/// What the text asks for, in words: "Pictures over 1 GB, changed today".
/// None without a filter, or with one that cannot be read.
fn sentence(text: &str) -> Option<String> {
    let parsed = crate::search::parse(text);
    if parsed.filter.is_empty() || !parsed.problems.is_empty() {
        return None;
    }
    let [kind, size, changed, ending] = GROUPS else {
        return None;
    };
    let label = |group: &Group, value: &str| {
        let chip = group.chips.iter().find(|(_, v)| *v == value);
        chip.map(|(label, _)| (*label).to_owned())
    };
    let kinds: Vec<String> = values(text, kind)
        .iter()
        .filter_map(|v| label(kind, v).or_else(|| (v == "file").then(|| "Files".into())))
        .enumerate()
        .map(|(i, l)| if i == 0 { l } else { l.to_lowercase() })
        .collect();
    let mut out = if kinds.is_empty() {
        "Files".to_owned()
    } else {
        either(&kinds)
    };
    let endings: Vec<String> = values(text, ending)
        .iter()
        .map(|v| format!(".{v}"))
        .collect();
    if !endings.is_empty() {
        out.push_str(&format!(" ending in {}", either(&endings)));
    }
    if !parsed.words.is_empty() {
        out.push_str(&format!(" named \u{201C}{}\u{201D}", parsed.words));
    }
    for v in values(text, size).iter().filter(|v| is_whole(size, v)) {
        out.push_str(&match (label(size, v), v.split_once("..")) {
            (Some(l), _) if v == "0" => format!(", {}", l.to_lowercase()),
            (Some(l), _) => format!(", {}{}", l[..1].to_lowercase(), &l[1..]),
            (None, Some((a, b))) => {
                format!(", {} to {}", a.to_uppercase(), b.to_uppercase())
            }
            (None, None) => format!(", size {}", v.to_uppercase()),
        });
    }
    for v in values(text, changed)
        .iter()
        .filter(|v| is_whole(changed, v))
    {
        out.push_str(&match (label(changed, v), v.strip_prefix(['<', '>'])) {
            (Some(l), _) if v.starts_with('<') => {
                format!(", changed in the {}", l.to_lowercase())
            }
            (Some(l), _) => format!(", changed {}", l.to_lowercase()),
            // A date, not an age.
            (None, Some(d)) if d.contains('-') && v.starts_with('<') => {
                format!(", changed before {d}")
            }
            (None, Some(d)) if d.contains('-') => format!(", changed after {d}"),
            (None, Some(d)) if v.starts_with('<') => format!(", changed in the last {d}"),
            (None, Some(d)) => format!(", changed over {d} ago"),
            (None, None) => format!(", changed: {}", v.replace("..", " to ")),
        });
    }
    Some(out)
}

/// Whether `value` is one the search uses, not one still being typed.
fn is_whole(group: &Group, value: &str) -> bool {
    !crate::search::parse(&format!("{}:{value}", group.key))
        .filter
        .is_empty()
}

/// Draws the panel's inside; `text` is what the search box holds.
pub fn show(ui: &mut Ui, text: &str) -> Option<DeckAsk> {
    let mut ask = None;
    let visuals = ui.visuals().clone();
    let muted = crate::theme::muted(&visuals);
    let mut pointed = None;
    ui.add_space(6.0);
    for group in GROUPS {
        let on = values(text, group);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            ui.add_space(12.0);
            // Its name, and under it what to type for it.
            ui.allocate_ui_with_layout(Vec2::new(76.0, 38.0), Layout::top_down(Align::Min), |ui| {
                ui.set_min_width(76.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(crate::ui::strong(ui, group.name));
                let key = format!("{}:", group.key);
                ui.label(RichText::new(key).monospace().size(11.0).color(muted));
            });
            ui.vertical(|ui| {
                ui.horizontal_wrapped(|ui| {
                    for (label, value) in group.chips {
                        let lit = on.iter().any(|v| v == value);
                        let chip = chip(ui, label, lit);
                        // One just clicked is in the words below already.
                        if chip.hovered() && !lit {
                            pointed = Some(format!("{}:{value}", group.key));
                        }
                        if chip.clicked() {
                            ask = Some(DeckAsk::Text(toggled(text, group, value)));
                        }
                    }
                });
            });
        });
        ui.add_space(8.0);
    }

    // What it comes to, in words; a line of its own height, so nothing
    // below moves with the pointer.
    let (line, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 34.0), Sense::hover());
    let body = TextStyle::Body.resolve(ui.style());
    let mono = egui::FontId::monospace(12.0);
    let strong = visuals.strong_text_color();
    let accent = crate::theme::accent(&visuals);
    let (lead, rest, font, color) = match (pointed, sentence(text)) {
        (Some(filter), _) => ("Same as typing ", filter, mono, accent),
        (None, Some(words)) => ("Finds ", words, body.clone(), strong),
        (None, None) => (
            "Or type them: ",
            "holiday type:image size:>5mb".to_owned(),
            mono,
            muted,
        ),
    };
    ui.painter().rect_filled(
        line.shrink2(Vec2::new(6.0, 1.0)),
        6.0,
        crate::theme::raised(&visuals),
    );
    let mut job = egui::text::LayoutJob::default();
    let format = |font_id, color| egui::TextFormat {
        font_id,
        color,
        valign: Align::Center,
        ..Default::default()
    };
    job.append(lead, 0.0, format(body, muted));
    job.append(&rest, 0.0, format(font, color));
    job.wrap = egui::text::TextWrapping::truncate_at_width(line.width() - 36.0);
    let galley = ui.painter().layout_job(job);
    let at = egui::pos2(line.left() + 18.0, line.center().y - galley.size().y / 2.0);
    ui.painter().galley(at, galley, strong);

    ui.add_space(4.0);
    let (foot, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), Sense::hover());
    // The other filter, for the list that is open.
    let quick = foot.with_max_x(foot.right() - 130.0);
    if link(ui, quick, "/", "Filter only the open list", false) {
        ask = Some(DeckAsk::QuickFilter);
    }
    if !text.trim().is_empty() {
        let all = foot.with_min_x(quick.right());
        if link(ui, all, "Enter", "Show all", true) {
            ask = Some(DeckAsk::Results);
        }
    }
    ask
}

/// A key and what it does, to click as well.
fn link(ui: &mut Ui, area: egui::Rect, key: &str, text: &str, right: bool) -> bool {
    let font = TextStyle::Body.resolve(ui.style());
    let color = ui.visuals().text_color();
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, color);
    let key_width = crate::ui::keycap_width(ui, key);
    let width = key_width + 8.0 + galley.size().x + 12.0;
    let left = if right {
        area.right() - 6.0 - width
    } else {
        area.left() + 12.0 - 6.0
    };
    let rect = egui::Rect::from_min_size(
        egui::pos2(left, area.top() + 2.0),
        Vec2::new(width, area.height() - 4.0),
    );
    let response = ui.interact(rect, ui.scope_id().with(("deck", text)), Sense::click());
    if response.hovered() {
        let fill = ui.visuals().widgets.hovered.weak_bg_fill;
        ui.painter().rect_filled(rect, 4.0, fill);
    }
    let y = rect.center().y;
    crate::ui::keycap(ui, rect.left() + 6.0, y, key);
    let at = egui::pos2(
        rect.left() + 6.0 + key_width + 8.0,
        y - galley.size().y / 2.0,
    );
    ui.painter().galley(at, galley, color);
    response.clicked()
}

/// One filter to click; `lit` while the box holds it.
fn chip(ui: &mut Ui, label: &str, lit: bool) -> egui::Response {
    let font = TextStyle::Body.resolve(ui.style());
    let visuals = ui.visuals().clone();
    let color = if lit {
        visuals.strong_text_color()
    } else {
        visuals.text_color()
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, color);
    let size = Vec2::new(galley.size().x + 20.0, 28.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let fill = if lit {
        crate::theme::pick_fill(&visuals)
    } else if response.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        egui::Color32::TRANSPARENT
    };
    let line = if lit {
        Stroke::new(1.5, crate::theme::accent(&visuals))
    } else {
        Stroke::new(1.0, crate::theme::control_line(&visuals))
    };
    ui.painter()
        .rect(rect, 6.0, fill, line, egui::StrokeKind::Inside);
    let at = rect.center() - galley.size() / 2.0;
    ui.painter().galley(at, galley, color);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(key: &str) -> &'static Group {
        GROUPS.iter().find(|g| g.key == key).unwrap()
    }

    #[test]
    fn a_click_puts_a_filter_in_and_the_next_takes_it_out() {
        let kind = group("type");
        let one = toggled("holiday", kind, "image");
        assert_eq!(one, "holiday type:image ");
        let two = toggled(&one, kind, "video");
        assert_eq!(two, "holiday type:image,video ");
        assert_eq!(toggled(&two, kind, "image"), "holiday type:video ");
        assert_eq!(toggled("type:image", kind, "image"), "");
        // As people type it, and in several words.
        assert_eq!(
            toggled("Type:Images a type:code", kind, "video"),
            "type:image,code,video a "
        );
        let size = group("size");
        assert_eq!(toggled("size:>1gb a", size, "<1mb"), "size:<1mb a ");
        assert_eq!(toggled("a size:>1gb", size, ">1gb"), "a ");
        assert_eq!(toggled("size: ", size, "0"), "size:0 ");
    }

    /// Each chip writes a filter the search can read, and shows as on after.
    #[test]
    fn every_chip_works() {
        for group in GROUPS {
            for (label, value) in group.chips {
                let text = toggled("", group, value);
                let parsed = crate::search::parse(&text);
                assert!(parsed.problems.is_empty(), "{text}");
                assert!(!parsed.filter.is_empty(), "{label}: {text}");
                assert_eq!(values(&text, group), [*value]);
                assert!(sentence(&text).is_some(), "{text}");
            }
        }
    }

    #[test]
    fn the_search_in_words() {
        let words = |t: &str| sentence(t).unwrap_or_default();
        assert_eq!(
            words("type:image,video size:>100mb modified:<7d"),
            "Pictures or videos, over 100 MB, changed in the last 7 days"
        );
        assert_eq!(
            words("trip ext:jpg modified:>2026-01-01"),
            "Files ending in .jpg named \u{201C}trip\u{201D}, changed after 2026-01-01"
        );
        assert_eq!(words("size:1mb..5mb"), "Files, 1MB to 5MB");
        assert_eq!(words("type:code size:>"), "Code");
        assert_eq!(words("size:0"), "Files, empty");
        assert_eq!(words("report"), "");
        assert_eq!(words("size:abc type:image"), "", "the problem is shown");
    }
}
