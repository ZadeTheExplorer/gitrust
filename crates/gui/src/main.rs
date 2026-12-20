//! gitrust: a fast desktop git client.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod theme;

use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup};
use eframe::wgpu;
use gitrust_core::logging;

fn main() -> eframe::Result<()> {
    // `gitrust [--log-dir DIR] [--no-log] [PATH]`
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let log_opts = logging::Options::from_args(&mut args);
    // Declared first so it is dropped (and flushed) after the app.
    let (_log, log_dir, log_err) = logging::init("gui", &log_opts);
    let launch = app::Launch {
        repo: args.into_iter().next(),
        log_dir,
        log_error: log_err.map(|e| e.to_string()),
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("gitrust")
            .with_inner_size([1200.0, 780.0])
            .with_min_inner_size([760.0, 480.0]),
        wgpu_options: wgpu_options(),
        ..Default::default()
    };
    eframe::run_native(
        "gitrust",
        options,
        Box::new(|cc| Ok(Box::new(app::GitrustApp::new(cc, launch)))),
    )
}

/// egui asks wgpu for the high-performance GPU by default. On laptops with
/// both an integrated and a discrete GPU, that wakes the discrete one at
/// launch, which is slow and can make the window blink while Windows hands
/// the display over. A git client draws flat 2D panels, so the integrated
/// GPU is plenty. `WGPU_POWER_PREF=high` (or `none`) still overrides this.
fn wgpu_options() -> WgpuConfiguration {
    let mut config = WgpuConfiguration::default();
    if let WgpuSetup::CreateNew(create) = &mut config.wgpu_setup
        && std::env::var_os("WGPU_POWER_PREF").is_none()
    {
        create.power_preference = wgpu::PowerPreference::LowPower;
    }
    config
}
