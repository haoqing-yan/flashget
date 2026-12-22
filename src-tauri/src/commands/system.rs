use crate::{app_state::Manager, system::shutdown};
use tauri::State;

#[tauri::command]
pub(crate) fn get_shutdown_when_done(manager: State<'_, Manager>) -> bool {
    shutdown::get_shutdown_when_done(&manager)
}

#[tauri::command]
pub(crate) fn set_shutdown_when_done(manager: State<'_, Manager>, enabled: bool) {
    shutdown::set_shutdown_when_done(&manager, enabled)
}
