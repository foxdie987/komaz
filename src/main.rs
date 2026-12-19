#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod archive;
mod cache;
mod decode;
mod epub;
mod hotkeys;
mod loader;
mod pdf;
mod state;

use std::path::PathBuf;

fn main() -> eframe::Result {
    // Support opening a CBZ via CLI or Windows "Open with" / drag-onto-exe.
    let initial_file = std::env::args_os().nth(1).map(PathBuf::from);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Komaz")
            .with_inner_size([1200.0, 900.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "Komaz",
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::CbzApp::new(
                cc.egui_ctx.clone(),
                initial_file,
            )))
        }),
    )
}
