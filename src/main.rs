mod app;
mod backend;
mod model;
mod profiles;
mod worker;

use app::CpupowerApp;
use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("CPU Power")
            .with_inner_size([420.0, 820.0])
            .with_min_inner_size([320.0, 480.0]),
        ..Default::default()
    };

    eframe::run_native(
        "cpupower-mobile",
        options,
        Box::new(|cc| Ok(Box::new(CpupowerApp::new(cc)))),
    )
}
