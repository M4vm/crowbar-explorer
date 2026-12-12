//! Windows shell pieces that must run on the window's own (UI) thread: the
//! clipboard and the right-click menu now; drag and drop later in Phase 3.
//!
//! The deliberate exception to "never block the UI thread": these calls are
//! user-initiated. The clipboard never touches the disk. The menu reads item
//! attributes and loads shell extensions, as Explorer's does; its build time
//! is measured and shown in the F12 overlay.

pub mod clipboard;
pub mod context_menu;
