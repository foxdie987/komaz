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

pub const APP_ICON_PNG: &[u8] = include_bytes!("../assets/komaz.png");

fn load_app_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(APP_ICON_PNG).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn main() -> eframe::Result {
    // Support opening a comic or book via CLI or Windows "Open with" / drag-onto-exe.
    let initial_file = std::env::args_os().nth(1).map(PathBuf::from);

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Komaz")
        .with_inner_size([1200.0, 900.0])
        .with_drag_and_drop(true);

    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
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
