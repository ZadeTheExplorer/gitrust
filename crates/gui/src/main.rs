//! gitrust: a fast desktop git client.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod theme;

use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup};
use eframe::wgpu;

fn main() -> eframe::Result<()> {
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
        Box::new(|cc| Ok(Box::new(app::GitrustApp::new(cc)))),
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
