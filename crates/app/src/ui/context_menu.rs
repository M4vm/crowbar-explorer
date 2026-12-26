//! The right-click menu the app draws itself, where the system has none to
//! show (everywhere but Windows, whose shell menu is in
//! [`crate::shell::context_menu`]).
//!
//! It lists the app's own file commands, with "Open with" and "New file"
//! submenus that open when the pointer rests on them. It stays open across frames until an
//! item is picked, Escape is pressed or the mouse is pressed outside it.

use egui::{Area, Context, Frame, Id, Order, Pos2, Rect, RichText, Ui};

/// The "Open with" submenu's programs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum OpenWith {
    /// Not offered (the background menu).
    #[default]
    None,
    /// Being looked up.
    Loading,
    /// Each program's name, and whether it is the default.
    Ready(Vec<(String, bool)>),
}

/// The submenus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    OpenWith,
    NewFile,
}

impl Sub {
    fn name(self) -> &'static str {
        match self {
            Sub::OpenWith => "Open with",
            Sub::NewFile => "New file",
        }
    }
}

/// The files "New file" makes by itself: what the menu says, and the name.
pub const NEW_FILES: [(&str, &str); 3] = [
    ("Text document", "New text document.txt"),
    ("Markdown document", "New document.md"),
    ("Empty file", "New file"),
];

/// A menu to show, and what it is for.
#[derive(Debug, Clone, PartialEq)]
pub struct Menu {
    /// Where it opens, in points.
    pub at: Pos2,
    /// For the selection; otherwise for the folder background.
    pub items: bool,
    /// Shift was held: include "Delete permanently".
    pub extended: bool,
    /// The clipboard holds files (enables Paste).
    pub can_paste: bool,
    /// Folders are among the items: "Open in new tab".
    pub new_tab: bool,
    /// The view is split: "Copy to other pane" and "Move to other pane".
    pub other_pane: bool,
    /// The folders it is for: none (no pin item), not all pinned (false:
    /// "Pin to Quick access") or all pinned (true: "Unpin").
    pub pinned: Option<bool>,
    /// "Open terminal here" (background) or "Open in terminal" (a folder).
    pub terminal: bool,
    /// "Compress to ZIP".
    pub compress: bool,
    /// Archives are selected: "Extract here" and "Extract to folder".
    pub archives: bool,
    /// "Who's using it": items on the disk, not in an archive.
    pub who_uses: bool,
    pub open_with: OpenWith,
    /// The user's templates, by name: more kinds of new file.
    pub templates: Vec<String>,
    /// The submenu showing.
    pub submenu: Option<Sub>,
    /// For a trash, or a folder in one: what can be done there.
    pub trash: bool,
    /// The items are directly in the trash: "Restore".
    pub put_back: bool,
    /// Drawn before: scrolled, it stays where it is.
    pub drawn: bool,
}

impl Menu {
    /// A menu at `at` with nothing optional in it.
    pub fn new(at: Pos2, items: bool) -> Menu {
        Menu {
            at,
            items,
            extended: false,
            can_paste: false,
            new_tab: false,
            other_pane: false,
            pinned: None,
            terminal: false,
            compress: false,
            archives: false,
            who_uses: false,
            open_with: OpenWith::None,
            templates: Vec::new(),
            submenu: None,
            trash: false,
            put_back: false,
            drawn: false,
        }
    }
}

/// What the user picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Open,
    /// The program at this place in the "Open with" list.
    OpenWith(usize),
    OpenInNewTab,
    Terminal,
    Cut,
    Copy,
    Paste,
    /// The selected items' paths, or the folder's on the background menu.
    CopyPath,
    Rename,
    /// To the trash.
    Delete,
    DeleteForever,
    /// Out of the trash, to where it was.
    PutBack,
    EmptyTrash,
    ToOtherPane {
        moving: bool,
    },
    NewFolder,
    /// The one at this place in [`NEW_FILES`].
    NewFile(usize),
    /// From the template at this place in the menu's list.
    FromTemplate(usize),
    Refresh,
    Pin,
    Unpin,
    Compress,
    ExtractHere,
    ExtractToFolder,
    WhoUses,
    Properties,
}

/// One row of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    Item {
        pick: Pick,
        name: String,
        keys: &'static str,
        enabled: bool,
    },
    /// Opens a submenu.
    Sub(Sub),
    Line,
}

/// What the menu did this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// Still open.
    Open,
    /// Closed without a choice.
    Closed,
    Picked(Pick),
}

fn item(pick: Pick, name: &str, keys: &'static str) -> Row {
    Row::Item {
        pick,
        name: name.to_owned(),
        keys,
        enabled: true,
    }
}

/// The menu's rows, top to bottom.
pub fn rows(menu: &Menu) -> Vec<Row> {
    if menu.trash {
        return trash_rows(menu);
    }
    let mut rows = Vec::new();
    if menu.items {
        rows.push(item(Pick::Open, "Open", "Enter"));
        if menu.open_with != OpenWith::None {
            rows.push(Row::Sub(Sub::OpenWith));
        }
        if menu.new_tab {
            rows.push(item(Pick::OpenInNewTab, "Open in new tab", "Ctrl+Enter"));
        }
        if menu.terminal {
            rows.push(item(Pick::Terminal, "Open in terminal", ""));
        }
        push_pin(&mut rows, menu.pinned);
        rows.push(Row::Line);
        rows.push(item(Pick::Cut, "Cut", "Ctrl+X"));
        rows.push(item(Pick::Copy, "Copy", "Ctrl+C"));
        rows.push(item(Pick::CopyPath, "Copy path", "Ctrl+Shift+C"));
        if menu.other_pane {
            rows.push(Row::Line);
            rows.push(item(
                Pick::ToOtherPane { moving: false },
                "Copy to other pane",
                "Shift+F5",
            ));
            rows.push(item(
                Pick::ToOtherPane { moving: true },
                "Move to other pane",
                "Shift+F6",
            ));
        }
        if menu.compress || menu.archives {
            rows.push(Row::Line);
        }
        if menu.compress {
            rows.push(item(Pick::Compress, "Compress to ZIP", ""));
        }
        if menu.archives {
            rows.push(item(Pick::ExtractHere, "Extract here", ""));
            rows.push(item(Pick::ExtractToFolder, "Extract to folder", ""));
        }
        rows.push(Row::Line);
        rows.push(item(Pick::Rename, "Rename", "F2"));
        rows.push(item(Pick::Delete, "Move to Trash", "Del"));
        if menu.extended {
            rows.push(item(Pick::DeleteForever, "Delete permanently", "Shift+Del"));
        }
    } else {
        rows.push(Row::Item {
            pick: Pick::Paste,
            name: "Paste".to_owned(),
            keys: "Ctrl+V",
            enabled: menu.can_paste,
        });
        rows.push(Row::Line);
        rows.push(item(Pick::NewFolder, "New folder", "Ctrl+Shift+N"));
        rows.push(Row::Sub(Sub::NewFile));
        rows.push(item(Pick::Refresh, "Refresh", "F5"));
        rows.push(Row::Line);
        if menu.terminal {
            rows.push(item(Pick::Terminal, "Open terminal here", ""));
        }
        rows.push(item(Pick::CopyPath, "Copy folder path", ""));
        push_pin(&mut rows, menu.pinned);
    }
    rows.push(Row::Line);
    if menu.items && menu.who_uses {
        rows.push(item(Pick::WhoUses, "Who's using it", ""));
    }
    rows.push(item(Pick::Properties, "Properties", "Alt+Enter"));
    rows
}

/// The menu in a trash: nothing that would make or rename items there.
fn trash_rows(menu: &Menu) -> Vec<Row> {
    let mut rows = Vec::new();
    if menu.items {
        if menu.put_back {
            rows.push(item(Pick::PutBack, "Restore", ""));
            rows.push(Row::Line);
        }
        // Windows' bin gives its files out only by restoring them.
        if cfg!(not(windows)) {
            rows.push(item(Pick::Open, "Open", "Enter"));
            rows.push(item(Pick::Copy, "Copy", "Ctrl+C"));
            rows.push(item(Pick::CopyPath, "Copy path", "Ctrl+Shift+C"));
            rows.push(Row::Line);
        }
        rows.push(item(Pick::DeleteForever, "Delete permanently", "Del"));
    } else {
        rows.push(item(Pick::EmptyTrash, crate::ui::trash::EMPTY, ""));
        rows.push(Row::Line);
        rows.push(item(Pick::Refresh, "Refresh", "F5"));
        rows.push(item(Pick::CopyPath, "Copy folder path", ""));
    }
    if cfg!(not(windows)) {
        rows.push(Row::Line);
        rows.push(item(Pick::Properties, "Properties", "Alt+Enter"));
    }
    rows
}

/// "Pin to Quick access", or "Unpin" when all of them are pinned.
fn push_pin(rows: &mut Vec<Row>, pinned: Option<bool>) {
    match pinned {
        Some(false) => rows.push(item(Pick::Pin, "Pin to Quick access", "")),
        Some(true) => rows.push(item(Pick::Unpin, "Unpin from Quick access", "")),
        None => {}
    }
}

/// Draws `menu` for this frame.
pub fn show(ctx: &Context, menu: &mut Menu) -> Shown {
    let rows = rows(menu);
    let mut drawn = Drawn::default();
    // Higher than the window, a menu scrolls.
    let room =
        ctx.content_rect().height() - Frame::menu(&ctx.global_style()).total_margin().sum().y;
    let opened = !std::mem::replace(&mut menu.drawn, true);
    let area = Area::new(Id::unique("crowbar context menu"))
        .order(Order::Foreground)
        .fixed_pos(menu.at)
        .constrain(true)
        .show(ctx, |ui| {
            Frame::menu(ui.style()).show(ui, |ui| {
                scrolled(ui, room, opened, |ui| draw_rows(ui, &rows, &mut drawn));
            });
        });
    let before = menu.submenu;
    if drawn.sub_hovered.is_some() {
        menu.submenu = drawn.sub_hovered;
    } else if drawn.other_hovered {
        menu.submenu = None;
    }
    let mut rects = vec![area.response.rect];
    let mut picked = drawn.picked;
    let open = menu.submenu;
    let row = drawn.sub_rows.iter().find(|(sub, _)| Some(*sub) == open);
    if let Some(&(which, row)) = row {
        let sub = Area::new(Id::unique(("crowbar submenu", which.name())))
            .order(Order::Foreground)
            .fixed_pos(row.right_top() + egui::vec2(4.0, -6.0))
            .constrain(true)
            .show(ctx, |ui| {
                Frame::menu(ui.style())
                    .show(ui, |ui| {
                        let height = room.min(SUB_HEIGHT);
                        scrolled(ui, height, before != open, |ui| match which {
                            Sub::OpenWith => draw_apps(ui, &menu.open_with),
                            Sub::NewFile => draw_new_files(ui, &menu.templates),
                        })
                    })
                    .inner
            });
        rects.push(sub.response.rect);
        picked = picked.or(sub.inner);
    }
    if let Some(pick) = picked {
        return Shown::Picked(pick);
    }
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        return Shown::Closed;
    }
    let outside = ctx.input(|i| {
        i.pointer.any_pressed()
            && i.pointer
                .interact_pos()
                .is_some_and(|p| !rects.iter().any(|r| r.contains(p)))
    });
    if outside {
        Shown::Closed
    } else {
        Shown::Open
    }
}

/// What drawing the main rows found.
#[derive(Default)]
struct Drawn {
    picked: Option<Pick>,
    /// The rows that open a submenu, and where they are.
    sub_rows: Vec<(Sub, Rect)>,
    /// The one of them the pointer is on.
    sub_hovered: Option<Sub>,
    /// The pointer is on another row.
    other_hovered: bool,
}

/// The most a submenu is high, however many programs it lists.
const SUB_HEIGHT: f32 = 460.0;

/// A menu's rows: at most `height` of them seen at once, from the top when
/// just `opened`, and every one over the menu's whole width (a submenu opens
/// beside it).
fn scrolled<R>(ui: &mut Ui, height: f32, opened: bool, add: impl FnOnce(&mut Ui) -> R) -> R {
    let wide = egui::Layout::top_down_justified(egui::Align::LEFT);
    let mut area = crate::ui::list_area(height);
    if opened {
        area = area.vertical_scroll_offset(0.0);
    }
    area.show(ui, |ui| ui.with_layout(wide, add).inner).inner
}

fn menu_spacing(ui: &mut Ui) {
    let spacing = ui.spacing_mut();
    spacing.button_padding = egui::vec2(12.0, 6.0);
    spacing.item_spacing.y = 2.0;
}

fn keys_text(keys: &str) -> RichText {
    RichText::new(keys).font(egui::FontId::monospace(11.0))
}

fn draw_rows(ui: &mut Ui, rows: &[Row], drawn: &mut Drawn) {
    menu_spacing(ui);
    ui.set_min_width(220.0);
    for row in rows {
        match row {
            Row::Line => {
                ui.add(egui::Separator::default().spacing(10.0));
            }
            Row::Sub(sub) => {
                let button = egui::Button::new(sub.name()).shortcut_text(keys_text("\u{25B8}"));
                let response = ui.add(button);
                drawn.sub_rows.push((*sub, response.rect));
                if response.hovered() || response.clicked() {
                    drawn.sub_hovered = Some(*sub);
                }
            }
            Row::Item {
                pick,
                name,
                keys,
                enabled,
            } => {
                let button = egui::Button::new(name.as_str()).shortcut_text(keys_text(keys));
                let response = ui.add_enabled(*enabled, button);
                if response.hovered() {
                    drawn.other_hovered = true;
                }
                if response.clicked() {
                    drawn.picked = Some(*pick);
                }
            }
        }
    }
}

fn draw_apps(ui: &mut Ui, open_with: &OpenWith) -> Option<Pick> {
    menu_spacing(ui);
    ui.set_min_width(200.0);
    let weak = ui.visuals().weak_text_color();
    match open_with {
        OpenWith::None => None,
        OpenWith::Loading => {
            ui.horizontal(|ui| {
                crate::ui::spinner(ui);
                ui.label(RichText::new("Looking for programs\u{2026}").color(weak));
            });
            None
        }
        OpenWith::Ready(apps) if apps.is_empty() => {
            ui.label(RichText::new("No programs found").color(weak));
            None
        }
        OpenWith::Ready(apps) => {
            let mut picked = None;
            for (i, (name, default)) in apps.iter().enumerate() {
                let keys = if *default { "default" } else { "" };
                let button = egui::Button::new(name.as_str()).shortcut_text(keys_text(keys));
                if ui.add(button).clicked() {
                    picked = Some(Pick::OpenWith(i));
                }
            }
            picked
        }
    }
}

fn draw_new_files(ui: &mut Ui, templates: &[String]) -> Option<Pick> {
    menu_spacing(ui);
    ui.set_min_width(200.0);
    let mut picked = None;
    for (i, (name, _)) in NEW_FILES.iter().enumerate() {
        if ui.button(*name).clicked() {
            picked = Some(Pick::NewFile(i));
        }
    }
    if !templates.is_empty() {
        ui.add(egui::Separator::default().spacing(10.0));
        for (i, name) in templates.iter().enumerate() {
            if ui.button(name.as_str()).clicked() {
                picked = Some(Pick::FromTemplate(i));
            }
        }
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(items: bool) -> Menu {
        Menu::new(Pos2::ZERO, items)
    }

    fn picks(menu: &Menu) -> Vec<Pick> {
        rows(menu)
            .into_iter()
            .filter_map(|row| match row {
                Row::Item { pick, .. } => Some(pick),
                Row::Sub(_) | Row::Line => None,
            })
            .collect()
    }

    #[test]
    fn items_menu_has_the_file_commands() {
        let picks = picks(&menu(true));
        assert_eq!(
            picks,
            [
                Pick::Open,
                Pick::Cut,
                Pick::Copy,
                Pick::CopyPath,
                Pick::Rename,
                Pick::Delete,
                Pick::Properties
            ]
        );
    }

    #[test]
    fn the_trash_offers_restore_and_empty_only_there() {
        let trash = |items| Menu {
            trash: true,
            put_back: items,
            ..menu(items)
        };
        let items = picks(&trash(true));
        assert_eq!(items.first(), Some(&Pick::PutBack));
        assert!(items.contains(&Pick::DeleteForever));
        for no in [Pick::Delete, Pick::Cut, Pick::Rename] {
            assert!(!items.contains(&no), "{no:?}");
        }
        let background = picks(&trash(false));
        assert_eq!(background.first(), Some(&Pick::EmptyTrash));
        assert!(!background.contains(&Pick::Paste));
        assert!(!background.contains(&Pick::NewFolder));
        assert!(!picks(&menu(false)).contains(&Pick::EmptyTrash));
        assert!(!picks(&menu(true)).contains(&Pick::PutBack));
    }

    #[test]
    fn folders_split_view_and_shift_add_items() {
        let m = Menu {
            extended: true,
            new_tab: true,
            other_pane: true,
            ..menu(true)
        };
        let picks = picks(&m);
        assert!(picks.contains(&Pick::OpenInNewTab));
        assert!(picks.contains(&Pick::ToOtherPane { moving: false }));
        assert!(picks.contains(&Pick::ToOtherPane { moving: true }));
        assert!(picks.contains(&Pick::DeleteForever));
    }

    #[test]
    fn background_menu_paste_follows_the_clipboard() {
        let paste_enabled = |m: &Menu| {
            rows(m).into_iter().any(|row| {
                matches!(
                    row,
                    Row::Item {
                        pick: Pick::Paste,
                        enabled: true,
                        ..
                    }
                )
            })
        };
        assert!(!paste_enabled(&menu(false)));
        assert!(paste_enabled(&Menu {
            can_paste: true,
            ..menu(false)
        }));
        let picks = picks(&menu(false));
        assert!(picks.contains(&Pick::NewFolder));
        assert!(picks.contains(&Pick::Refresh));
        assert!(!picks.contains(&Pick::Delete));
    }

    #[test]
    fn folders_offer_pin_or_unpin() {
        for items in [true, false] {
            assert!(!picks(&menu(items)).contains(&Pick::Pin));
            let unpinned = picks(&Menu {
                pinned: Some(false),
                ..menu(items)
            });
            assert!(unpinned.contains(&Pick::Pin) && !unpinned.contains(&Pick::Unpin));
            let pinned = picks(&Menu {
                pinned: Some(true),
                ..menu(items)
            });
            assert!(pinned.contains(&Pick::Unpin) && !pinned.contains(&Pick::Pin));
        }
    }

    #[test]
    fn terminal_archives_and_open_with_show_when_asked() {
        let m = Menu {
            terminal: true,
            compress: true,
            archives: true,
            who_uses: true,
            open_with: OpenWith::Loading,
            ..menu(true)
        };
        let picks = picks(&m);
        for p in [
            Pick::Terminal,
            Pick::Compress,
            Pick::ExtractHere,
            Pick::ExtractToFolder,
            Pick::WhoUses,
        ] {
            assert!(picks.contains(&p), "{p:?}");
        }
        assert!(rows(&m).contains(&Row::Sub(Sub::OpenWith)));
        assert!(!super::tests::picks(&menu(true)).contains(&Pick::WhoUses));
        assert!(!rows(&menu(true)).contains(&Row::Sub(Sub::OpenWith)));
        // New files are made in a folder, not in the trash.
        let new = Row::Sub(Sub::NewFile);
        assert!(rows(&menu(false)).contains(&new));
        assert!(!rows(&menu(true)).contains(&new));
        let trash = Menu {
            trash: true,
            ..menu(false)
        };
        assert!(!rows(&trash).contains(&new));
        let background = Menu {
            terminal: true,
            ..menu(false)
        };
        let background = super::tests::picks(&background);
        assert!(background.contains(&Pick::Terminal));
        assert!(background.contains(&Pick::Properties));
    }

    /// The pointer rests on "New file", goes over to the submenu and clicks
    /// each row, the user's template last.
    #[test]
    fn the_new_file_submenu_opens_and_is_picked_from() {
        for (row, want) in [(0, Pick::NewFile(0)), (3, Pick::FromTemplate(0))] {
            let ctx = Context::default();
            let mut m = Menu {
                templates: vec!["letter.odt".into()],
                ..menu(false)
            };
            let frame = |events: Vec<egui::Event>, m: &mut Menu| {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 700.0))),
                    events,
                    ..Default::default()
                };
                let mut shown = Shown::Open;
                let mut out = ctx.run_ui(input, |ui| shown = show(ui.ctx(), m));
                out.textures_delta.clear();
                shown
            };
            for _ in 0..3 {
                frame(Vec::new(), &mut m);
            }
            // Down the menu until the submenu opens.
            let mut y = 0.0;
            while m.submenu.is_none() && y < 400.0 {
                y += 4.0;
                frame(vec![egui::Event::PointerMoved(Pos2::new(40.0, y))], &mut m);
            }
            assert_eq!(m.submenu, Some(Sub::NewFile));
            for _ in 0..3 {
                frame(Vec::new(), &mut m);
            }
            let sub = Id::unique(("crowbar submenu", Sub::NewFile.name()));
            let area = ctx.memory(|mem| mem.area_rect(sub)).expect("drawn");
            let main = Id::unique("crowbar context menu");
            let main = ctx.memory(|mem| mem.area_rect(main)).expect("drawn");
            assert!(
                area.left() >= main.right() - 8.0,
                "{area:?} beside {main:?}"
            );
            // Its first row, or its last.
            let y = if row == 0 {
                area.top() + 20.0
            } else {
                area.bottom() - 20.0
            };
            let at = Pos2::new(area.center().x, y);
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            assert_eq!(
                frame(vec![egui::Event::PointerMoved(at)], &mut m),
                Shown::Open
            );
            assert_eq!(frame(vec![button(true)], &mut m), Shown::Open);
            assert_eq!(frame(vec![button(false)], &mut m), Shown::Picked(want));
        }
    }

    /// Draws `m` in a window `height` high, frame by frame.
    fn frames(height: f32) -> impl FnMut(&mut Menu, Vec<egui::Event>) -> (Shown, Context) {
        let ctx = Context::default();
        let mut time = 0.0;
        move |m, events| {
            time += 0.1;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, height))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut shown = Shown::Open;
            let mut out = ctx.run_ui(input, |ui| shown = show(ui.ctx(), m));
            out.textures_delta.clear();
            (shown, ctx.clone())
        }
    }

    fn wheel_down() -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -2_000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn click(at: Pos2) -> [Vec<egui::Event>; 3] {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let over = vec![egui::Event::PointerMoved(at)];
        [over, vec![button(true)], vec![button(false)]]
    }

    #[test]
    fn a_menu_higher_than_the_window_scrolls_to_its_last_row() {
        let main = Id::unique("crowbar context menu");
        // Rows, opened again: from the top each time.
        for height in [320.0, 1_000.0] {
            let mut frame = frames(height);
            for _ in 0..2 {
                let mut m = Menu {
                    at: Pos2::new(50.0, 200.0),
                    extended: true,
                    other_pane: true,
                    who_uses: true,
                    compress: true,
                    archives: true,
                    ..menu(true)
                };
                let mut area = Rect::NOTHING;
                for _ in 0..4 {
                    let (_, ctx) = frame(&mut m, Vec::new());
                    area = ctx.memory(|mem| mem.area_rect(main)).expect("drawn");
                }
                assert!(area.top() >= 0.0 && area.bottom() <= height, "{area:?}");
                if height > 500.0 {
                    assert!(area.height() > 430.0, "all of it fits: {area:?}");
                }
                let first = area.left_top() + egui::vec2(60.0, 20.0);
                let last = area.left_bottom() + egui::vec2(60.0, -20.0);
                frame(&mut m, vec![egui::Event::PointerMoved(last), wheel_down()]);
                for _ in 0..40 {
                    frame(&mut m, Vec::new());
                }
                let picked = click(last).map(|events| frame(&mut m, events).0);
                assert_eq!(picked[2], Shown::Picked(Pick::Properties), "{height}");
                m.drawn = false;
                for _ in 0..3 {
                    frame(&mut m, Vec::new());
                }
                let picked = click(first).map(|events| frame(&mut m, events).0);
                assert_eq!(picked[2], Shown::Picked(Pick::Open), "{height}");
            }
        }
    }

    /// The programs come in while the submenu is open: it grows with them,
    /// and the last of many is reached.
    #[test]
    fn open_with_fits_the_window_and_scrolls() {
        for height in [320.0, 700.0] {
            let mut frame = frames(height);
            let mut m = Menu {
                open_with: OpenWith::Loading,
                ..menu(true)
            };
            frame(&mut m, Vec::new());
            frame(&mut m, Vec::new());
            // Down the menu until the submenu opens.
            let mut y = 0.0;
            while m.submenu.is_none() && y < height {
                y += 4.0;
                frame(&mut m, vec![egui::Event::PointerMoved(Pos2::new(40.0, y))]);
            }
            assert_eq!(m.submenu, Some(Sub::OpenWith));
            frame(&mut m, Vec::new());
            m.open_with = OpenWith::Ready((0..40).map(|i| (format!("App {i}"), i == 0)).collect());
            let sub = Id::unique(("crowbar submenu", Sub::OpenWith.name()));
            let mut area = Rect::NOTHING;
            for _ in 0..4 {
                let (_, ctx) = frame(&mut m, Vec::new());
                area = ctx.memory(|mem| mem.area_rect(sub)).expect("drawn");
            }
            assert!(area.top() >= 0.0 && area.bottom() <= height, "{area:?}");
            assert!(area.height() > 300.0, "{area:?}");
            let last = area.left_bottom() + egui::vec2(60.0, -20.0);
            frame(&mut m, vec![egui::Event::PointerMoved(last), wheel_down()]);
            for _ in 0..40 {
                frame(&mut m, Vec::new());
            }
            let picked = click(last).map(|events| frame(&mut m, events).0);
            assert_eq!(picked[2], Shown::Picked(Pick::OpenWith(39)), "{height}");
        }
    }

    #[test]
    fn no_line_starts_ends_or_doubles() {
        for items in [true, false] {
            for extended in [true, false] {
                for other_pane in [true, false] {
                    let m = Menu {
                        extended,
                        other_pane,
                        new_tab: true,
                        pinned: Some(false),
                        terminal: true,
                        compress: items,
                        archives: items,
                        ..menu(items)
                    };
                    let rows = rows(&m);
                    assert_ne!(rows.first(), Some(&Row::Line));
                    assert_ne!(rows.last(), Some(&Row::Line));
                    assert!(!rows.windows(2).any(|w| w == [Row::Line, Row::Line]));
                }
            }
        }
    }
}
