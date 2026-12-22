pub mod bt_metrics;
mod http_download;
mod models;
mod power;
mod state;
mod torrent;
pub use torrent::{bt_options, TRACKER_REFRESH_INTERVAL};

use http_download::{
    create_download, delete_download, list_tasks, pause_download, resume_download,
};
use power::{get_shutdown_when_done, set_shutdown_when_done};
use state::DownloadManager;
use std::sync::Arc;
use torrent::{create_torrent_download, parse_torrent};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    bt_metrics::init();
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(Arc::new(DownloadManager::default()))
        .invoke_handler(tauri::generate_handler![
            list_tasks,
            torrent::get_bt_upload_limit,
            torrent::set_bt_upload_limit,
            parse_torrent,
            create_torrent_download,
            create_download,
            pause_download,
            resume_download,
            delete_download,
            get_shutdown_when_done,
            set_shutdown_when_done
        ])
        .run(tauri::generate_context!())
        .expect("error while running FlashGet");
}
