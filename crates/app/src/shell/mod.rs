//! Windows shell pieces that must run on the window's own (UI) thread: the
//! clipboard, the right-click menu, and drag and drop.
//!
//! The deliberate exception to "never block the UI thread": these calls are
//! user-initiated. The clipboard never touches the disk. The menu reads item
//! attributes and loads shell extensions, as Explorer's does; its build time
//! is measured and shown in the F12 overlay.

pub mod clipboard;
pub mod context_menu;
pub mod dark;
pub mod dragdrop;
pub mod elevate;
pub mod placement;
pub mod program;
#[cfg(windows)]
mod win;
