//! gitrust: a fast desktop git client.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod git_ops;
mod theme;
mod worker;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("gitrust")
            .with_inner_size([1200.0, 780.0])
            .with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "gitrust",
        options,
        Box::new(|cc| Ok(Box::new(app::GitrustApp::new(cc)))),
    )
}
