mod app_state;
mod commands;
mod engines;
mod error;
mod system;
mod tasks;

pub mod bt_metrics {
    pub use crate::engines::metrics::*;
}

pub use system::{bt_options, TRACKER_REFRESH_INTERVAL};

use app_state::AppState;
use std::sync::Arc;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Err(error) = crate::bt_metrics::init() {
        eprintln!("[flashget] {error}");
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "应用启动");
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(Arc::new(AppState::default()))
        .setup(|app| {
            system::warn_if_firewall_blocks_inbound(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::tasks::list_tasks,
            commands::tasks::open_task_target,
            commands::tasks::configure_downloads,
            commands::tasks::prioritize_download,
            commands::torrent::get_bt_upload_limit,
            commands::torrent::set_bt_upload_limit,
            commands::torrent::parse_torrent,
            commands::torrent::create_torrent_download,
            commands::torrent::create_magnet_download,
            commands::tasks::create_download,
            commands::tasks::probe_target,
            commands::tasks::pause_download,
            commands::tasks::resume_download,
            commands::tasks::delete_download,
            commands::system::get_shutdown_when_done,
            commands::system::set_shutdown_when_done
        ])
        .run(tauri::generate_context!())
        .expect("error while running FlashGet");
}
