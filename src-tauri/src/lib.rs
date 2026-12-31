mod commands;

pub mod bt_metrics {
    pub use flashget_core::bt_metrics::*;
}

pub use flashget_core::{bt_options, TRACKER_REFRESH_INTERVAL};

use flashget_core::{system, AppEvent, AppState, EventSink, SharedEventSink};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Runtime};

pub(crate) struct TauriEventSink<R: Runtime> {
    app: AppHandle<R>,
}

impl<R: Runtime> TauriEventSink<R> {
    pub(crate) fn shared(app: &AppHandle<R>) -> SharedEventSink {
        Arc::new(Self { app: app.clone() })
    }
}

impl<R: Runtime> EventSink for TauriEventSink<R> {
    fn emit(&self, event: AppEvent) {
        match event {
            AppEvent::DownloadProgress(payload) => {
                if let Err(error) = self.app.emit("download-progress", payload) {
                    tracing::debug!(%error, "发送下载进度事件失败");
                }
            }
            AppEvent::ShutdownScheduled(seconds) => {
                if let Err(error) = self.app.emit("shutdown-scheduled", seconds) {
                    tracing::warn!(%error, "发送关机计划事件失败");
                }
            }
            AppEvent::ShutdownError(message) => {
                if let Err(error) = self.app.emit("shutdown-error", message) {
                    tracing::warn!(%error, "发送关机失败事件失败");
                }
            }
            AppEvent::FirewallWarning(message) => {
                if let Err(error) = self.app.emit("firewall-warning", message) {
                    tracing::warn!(%error, "发送防火墙告警事件失败");
                }
            }
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Err(error) = flashget_core::bt_metrics::init() {
        eprintln!("[flashget] {error}");
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "应用启动");
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(Arc::new(AppState::default()))
        .setup(|app| {
            let sink = TauriEventSink::shared(app.handle());
            system::warn_if_firewall_blocks_inbound(&sink);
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
