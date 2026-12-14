//! The memory floor: an empty egui window on wgpu with the app's GPU settings
//! (DirectX 12, small allocator blocks, 65,536 texture views, no vsync,
//! 1280x800) and nothing of ours. Prints the process's private bytes when
//! the window is made, at the first frame and after 300 frames, then quits.
//! docs/BENCHMARKS.md, "Process memory", has the numbers.
//!
//! `cargo run --release -p crowbar-app --example empty_window -- [flags]`
//! - `--wgpu-defaults`: wgpu's own allocator blocks and limits instead.
//! - `--text`: 40 labels a frame, so text layout and the font atlas are used.

use eframe::egui_wgpu::wgpu;
use std::sync::Arc;

fn main() -> eframe::Result {
    let has = |flag: &str| std::env::args().any(|a| a == flag);
    let (defaults, text) = (has("--wgpu-defaults"), has("--text"));
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 800.0]),
        ..Default::default()
    };
    options.wgpu_options.surface.present_mode = wgpu::PresentMode::AutoNoVsync;
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        #[cfg(windows)]
        {
            setup.instance_descriptor.backends =
                wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12);
        }
        if !defaults {
            // As in the app's main.rs.
            let base = Arc::clone(&setup.device_descriptor);
            setup.device_descriptor = Arc::new(move |adapter| {
                let mut descriptor = base(adapter);
                descriptor.memory_hints = wgpu::MemoryHints::MemoryUsage;
                descriptor.required_limits.max_non_sampler_bindings = 65_536;
                descriptor
            });
        }
    }
    eframe::run_native(
        "empty window",
        options,
        Box::new(move |_cc| {
            println!("window made:  {}", memory());
            Ok(Box::new(Empty { text, frames: 0 }))
        }),
    )
}

struct Empty {
    text: bool,
    frames: u32,
}

impl eframe::App for Empty {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.frames == 0 {
            println!("first frame:  {}", memory());
        }
        self.frames += 1;
        if self.text {
            for i in 0..40 {
                ui.label(format!("row {i} {} some file name.txt  12 KB", self.frames));
            }
        }
        if self.frames == 300 {
            println!("300 frames:   {}", memory());
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ui.ctx().request_repaint();
    }
}

#[cfg(windows)]
fn memory() -> String {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: the pseudo-handle of this process needs no closing; the
    // counters struct is the size given.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, size) };
    if ok.as_bool() {
        format!(
            "private {} MB, working set peak {} MB",
            c.PagefileUsage >> 20,
            c.PeakWorkingSetSize >> 20
        )
    } else {
        "not measured".into()
    }
}

#[cfg(not(windows))]
fn memory() -> String {
    "not measured off Windows".into()
}
