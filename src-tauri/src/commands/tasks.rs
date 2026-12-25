use crate::{
    app_state::Manager,
    engines::http,
    tasks::{lifecycle, DownloadTask, TargetProbe},
};
use tauri::{AppHandle, State};

#[tauri::command]
pub(crate) async fn probe_target(
    manager: State<'_, Manager>,
    url: String,
    destination: Option<String>,
) -> Result<TargetProbe, String> {
    http::probe_target(&manager, url, destination)
        .await
        .map_err(|e| e.into_user_string("probe_target"))
}

#[tauri::command]
pub(crate) async fn create_download(
    app: AppHandle,
    manager: State<'_, Manager>,
    probe_id: String,
    connections: usize,
    file_name_override: Option<String>,
) -> Result<DownloadTask, String> {
    http::create_download(&app, &manager, probe_id, connections, file_name_override)
        .await
        .map_err(|e| e.into_user_string("create_download"))
}

#[tauri::command]
pub(crate) async fn list_tasks(
    app: AppHandle,
    manager: State<'_, Manager>,
) -> Result<Vec<DownloadTask>, String> {
    lifecycle::list_tasks(&app, &manager)
        .await
        .map_err(|e| e.into_user_string("list_tasks"))
}

#[tauri::command]
pub(crate) async fn pause_download(
    app: AppHandle,
    manager: State<'_, Manager>,
    id: String,
) -> Result<(), String> {
    use tauri::Emitter;
    lifecycle::pause_download(&manager, &id)
        .await
        .map_err(|e| e.into_user_string("pause_download"))?;
    if let Some(task) = manager.tasks.tasks.read().await.get(&id) {
        let _ = app.emit("download-progress", &task.info);
    }
    crate::tasks::scheduler::dispatch(&app, &manager).await;
    Ok(())
}

#[tauri::command]
pub(crate) async fn resume_download(
    app: AppHandle,
    manager: State<'_, Manager>,
    id: String,
) -> Result<(), String> {
    lifecycle::resume_download(&app, &manager, &id)
        .await
        .map_err(|e| e.into_user_string("resume_download"))
}

#[tauri::command]
pub(crate) async fn delete_download(
    app: AppHandle,
    manager: State<'_, Manager>,
    id: String,
) -> Result<(), String> {
    lifecycle::delete_download(&manager, &id)
        .await
        .map_err(|e| e.into_user_string("delete_download"))?;
    crate::tasks::scheduler::dispatch(&app, &manager).await;
    Ok(())
}

#[tauri::command]
pub(crate) async fn open_task_target(
    app: AppHandle,
    manager: State<'_, Manager>,
    id: String,
    folder: bool,
) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let info = manager
        .tasks
        .tasks
        .read()
        .await
        .get(&id)
        .ok_or("找不到下载任务")?
        .info
        .clone();
    let path = lifecycle::task_target(&info, folder)
        .await
        .map_err(|e| e.into_user_string("open_task_target"))?;
    app.opener()
        .open_path(path.to_string_lossy().into_owned(), None::<String>)
        .map_err(|e| format!("无法打开：{e}"))
}

#[tauri::command]
pub(crate) async fn configure_downloads(
    app: AppHandle,
    manager: State<'_, Manager>,
    max: usize,
    kib: u32,
) -> Result<(), String> {
    crate::tasks::scheduler::configure(&app, &manager, max, kib)
        .await
        .map_err(|e| e.into_user_string("configure_downloads"))
}

#[tauri::command]
pub(crate) async fn prioritize_download(
    manager: State<'_, Manager>,
    id: String,
) -> Result<(), String> {
    crate::tasks::scheduler::promote(&manager, &id)
        .await
        .map_err(|e| e.into_user_string("prioritize_download"))
}
