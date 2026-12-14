//! Panels and widgets. Each module draws one part of the window.

pub mod address;
pub mod batch_rename;
pub mod command_bar;
pub mod grid;
pub mod locks;
pub mod marquee;
pub mod nav_pane;
pub mod palette;
pub mod preview;
pub mod queue;
pub mod rename;
pub mod search_box;
pub mod status;
pub mod table;
pub mod title_bar;

/// What draws a file's picture: its thumbnail, else its type's icon.
pub struct Art<'a> {
    pub thumbs: &'a mut crate::thumbs::Thumbs,
    pub icons: &'a mut crate::icons::Icons,
}
