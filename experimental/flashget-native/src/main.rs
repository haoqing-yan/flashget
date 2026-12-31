#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod fonts;
mod format;
mod prefs;

use std::sync::Arc;

fn main() -> eframe::Result {
    if let Err(error) = flashget_core::bt_metrics::init() {
        eprintln!("[flashget-native] {error}");
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "闪载原生桌面端启动");

    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to start Tokio runtime"),
    );

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("闪载 (FlashGet)")
        .with_inner_size([1080.0, 720.0])
        .with_min_inner_size([760.0, 560.0]);
    if let Ok(icon) =
        eframe::icon_data::from_png_bytes(include_bytes!("../../../src-tauri/icons/128x128.png"))
    {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "闪载",
        options,
        Box::new(move |cc| {
            fonts::configure_fonts_and_style(&cc.egui_ctx);
            Ok(Box::new(app::FlashGetApp::new(
                cc.egui_ctx.clone(),
                runtime,
            )))
        }),
    )
}
