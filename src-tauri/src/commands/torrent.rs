use crate::{app_state::Manager, engines::bt, tasks::TorrentMetadata};
use tauri::State;

#[tauri::command]
pub(crate) fn parse_torrent(path: String) -> Result<TorrentMetadata, String> {
    bt::parse_torrent(path)
}

#[tauri::command]
pub(crate) async fn create_torrent_download(
    app: tauri::AppHandle,
    manager: State<'_, Manager>,
    path: String,
    destination: Option<String>,
) -> Result<crate::tasks::DownloadTask, String> {
    bt::create_torrent_download(&app, &manager, path, destination).await
}

#[tauri::command]
pub(crate) async fn create_magnet_download(
    app: tauri::AppHandle,
    manager: State<'_, Manager>,
    magnet: String,
    destination: Option<String>,
) -> Result<crate::tasks::DownloadTask, String> {
    bt::create_magnet_download(&app, &manager, magnet, destination).await
}

#[tauri::command]
pub(crate) async fn get_bt_upload_limit(manager: State<'_, Manager>) -> Result<u32, String> {
    bt::get_bt_upload_limit(&manager).await
}

#[tauri::command]
pub(crate) async fn set_bt_upload_limit(
    manager: State<'_, Manager>,
    kib: u32,
) -> Result<(), String> {
    bt::set_bt_upload_limit(&manager, kib).await
}
