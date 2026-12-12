//! Windows shell pieces that must run on the window's own (UI) thread: the
//! clipboard now; the context menu and drag and drop later in Phase 3.
//!
//! The deliberate exception to "never block the UI thread": these calls are
//! user-initiated, and none of them touches the disk.

pub mod clipboard;
