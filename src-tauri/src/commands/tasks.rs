use crate::{
    app_state::Manager,
    engines::http,
    tasks::{lifecycle, DownloadTask, TargetProbe},
};
use tauri::{AppHandle, State};

#[tauri::command]
pub(crate) async fn probe_target(
    url: String,
    destination: Option<String>,
) -> Result<TargetProbe, String> {
    http::probe_target(url, destination).await
}

#[tauri::command]
pub(crate) async fn create_download(
    app: AppHandle,
    manager: State<'_, Manager>,
    url: String,
    destination: Option<String>,
    connections: usize,
    file_name_override: Option<String>,
) -> Result<DownloadTask, String> {
    http::create_download(
        &app,
        &manager,
        url,
        destination,
        connections,
        file_name_override,
    )
    .await
}

#[tauri::command]
pub(crate) async fn list_tasks(
    app: AppHandle,
    manager: State<'_, Manager>,
) -> Result<Vec<DownloadTask>, String> {
    lifecycle::list_tasks(&app, &manager).await
}

#[tauri::command]
pub(crate) async fn pause_download(manager: State<'_, Manager>, id: String) -> Result<(), String> {
    lifecycle::pause_download(&manager, &id).await
}

#[tauri::command]
pub(crate) async fn resume_download(
    app: AppHandle,
    manager: State<'_, Manager>,
    id: String,
) -> Result<(), String> {
    lifecycle::resume_download(&app, &manager, &id).await
}

#[tauri::command]
pub(crate) async fn delete_download(manager: State<'_, Manager>, id: String) -> Result<(), String> {
    lifecycle::delete_download(&manager, &id).await
}
