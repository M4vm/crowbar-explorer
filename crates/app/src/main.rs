//! Crowbar Explorer UI. Placeholder until Phase 2.
//!
//! For now it lists a folder in the terminal through the engine, so the
//! app -> engine wiring exists from day one. Phase 2 replaces this with a
//! wgpu/egui window that receives entries over a channel.

use crowbar_fs_engine::{Lister, StdLister};
use std::path::PathBuf;

fn main() {
    let dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    match StdLister.list_all(&dir) {
        Ok(mut entries) => {
            entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
            for e in entries.iter().take(50) {
                let kind = if e.is_dir { "<DIR>" } else { "" };
                println!("{:>6} {:>12} {}", kind, e.size, e.name.to_string_lossy());
            }
            if entries.len() > 50 {
                println!("... and {} more", entries.len() - 50);
            }
        }
        Err(e) => eprintln!("cannot list {}: {e}", dir.display()),
    }
}
