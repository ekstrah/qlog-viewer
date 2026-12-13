//! qlog-viewer binary: parses arguments and starts the app.

// Release builds on Windows open no console window next to the app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use qlog_viewer::app::App;

fn main() -> eframe::Result {
    // Paths are kept as OsString: non-UTF-8 names open exactly (spec §3.5).
    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("qlog-viewer")
            .with_inner_size([1400.0, 850.0]),
        ..Default::default()
    };
    eframe::run_native(
        "qlog-viewer",
        options,
        Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx, paths)))),
    )
}
