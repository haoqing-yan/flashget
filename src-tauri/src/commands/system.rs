use flashget_core::{
    system::{logging::log_file_path, shutdown},
    Manager,
};
use tauri::{AppHandle, State};
use tauri_plugin_opener::OpenerExt;

#[tauri::command]
pub(crate) fn get_shutdown_when_done(manager: State<'_, Manager>) -> bool {
    shutdown::get_shutdown_when_done(&manager)
}

#[tauri::command]
pub(crate) fn set_shutdown_when_done(manager: State<'_, Manager>, enabled: bool) {
    shutdown::set_shutdown_when_done(&manager, enabled)
}

#[tauri::command]
pub(crate) fn open_log_file(app: AppHandle) -> Result<(), String> {
    let path = log_file_path().ok_or_else(|| "无法确定日志文件路径".to_string())?;
    if !path.is_file() {
        return Err(format!("日志文件不存在：{}", path.display()));
    }
    app.opener()
        .open_path(path.to_string_lossy().into_owned(), None::<String>)
        .map_err(|error| format!("无法打开日志文件：{error}"))
}
