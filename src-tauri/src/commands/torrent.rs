use crate::TauriEventSink;
use flashget_core::{engines::bt, DownloadTask, Manager, TorrentMetadata};
use tauri::State;

#[tauri::command]
pub(crate) async fn parse_torrent(path: String) -> Result<TorrentMetadata, String> {
    bt::parse_torrent(path)
        .await
        .map_err(|e| e.into_user_string("parse_torrent"))
}

#[tauri::command]
pub(crate) async fn create_torrent_download(
    app: tauri::AppHandle,
    manager: State<'_, Manager>,
    path: String,
    destination: Option<String>,
    // Indices into `parse_torrent().files` the user ticked. `None` = all.
    only_files: Option<Vec<usize>>,
) -> Result<DownloadTask, String> {
    let sink = TauriEventSink::shared(&app);
    bt::create_torrent_download(&sink, &manager, path, destination, only_files)
        .await
        .map_err(|e| e.into_user_string("create_torrent_download"))
}

#[tauri::command]
pub(crate) async fn create_magnet_download(
    app: tauri::AppHandle,
    manager: State<'_, Manager>,
    magnet: String,
    destination: Option<String>,
) -> Result<DownloadTask, String> {
    let sink = TauriEventSink::shared(&app);
    bt::create_magnet_download(&sink, &manager, magnet, destination)
        .await
        .map_err(|e| e.into_user_string("create_magnet_download"))
}

#[tauri::command]
pub(crate) async fn get_bt_upload_limit(manager: State<'_, Manager>) -> Result<u32, String> {
    bt::get_bt_upload_limit(&manager)
        .await
        .map_err(|e| e.into_user_string("get_bt_upload_limit"))
}

#[tauri::command]
pub(crate) async fn set_bt_upload_limit(
    manager: State<'_, Manager>,
    kib: u32,
) -> Result<(), String> {
    bt::set_bt_upload_limit(&manager, kib)
        .await
        .map_err(|e| e.into_user_string("set_bt_upload_limit"))
}
