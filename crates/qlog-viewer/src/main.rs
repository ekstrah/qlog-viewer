//! qlog-viewer: a desktop viewer for qlog files written to the current IETF
//! qlog drafts.

struct Placeholder;

impl eframe::App for Placeholder {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.label("qlog-viewer: nothing to show yet");
        });
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("qlog-viewer")
            .with_inner_size([1400.0, 850.0]),
        ..Default::default()
    };
    eframe::run_native(
        "qlog-viewer",
        options,
        Box::new(|_cc| Ok(Box::new(Placeholder))),
    )
}
