mod commands;

pub mod bt_metrics {
    pub use flashget_core::bt_metrics::*;
}

pub use flashget_core::{bt_options, TRACKER_REFRESH_INTERVAL};

use flashget_core::{system, tasks::TaskStatus, AppEvent, AppState, EventSink, SharedEventSink};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, Runtime, WindowEvent,
};
#[cfg(any(target_os = "linux", all(debug_assertions, windows)))]
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_notification::NotificationExt;

const MAIN_WINDOW: &str = "main";
const LAUNCH_ARGS_EVENT: &str = "launch-args";

/// Keep the native tray icon alive for the whole process and allow the tray
/// menu to bypass the "minimize to tray" close behavior.
struct TrayState<R: Runtime> {
    _icon: TrayIcon<R>,
    allow_exit: Arc<AtomicBool>,
}

/// Command-line arguments captured on the first launch, replayed once the
/// frontend finishes loading.
#[derive(Default)]
struct LaunchArgs(Mutex<Vec<String>>);

fn show_main_window<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn launch_payload(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|arg| {
            let lower = arg.to_ascii_lowercase();
            lower.starts_with("magnet:") || lower.ends_with(".torrent")
        })
        .cloned()
        .collect()
}

#[cfg(desktop)]
fn forward_launch_args<R: Runtime>(app: &AppHandle<R>, args: Vec<String>) {
    let payload = launch_payload(&args);
    if payload.is_empty() {
        return;
    }
    show_main_window(app);
    if let Err(error) = app.emit(LAUNCH_ARGS_EVENT, payload) {
        tracing::warn!(%error, "转发启动参数失败");
    }
}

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
                let completed = payload.status == TaskStatus::Completed;
                let file_name = payload.file_name.clone();
                if let Err(error) = self.app.emit("download-progress", payload) {
                    tracing::debug!(%error, "发送下载进度事件失败");
                }
                if completed {
                    if let Err(error) = self
                        .app
                        .notification()
                        .builder()
                        .title("下载完成")
                        .body(file_name)
                        .show()
                    {
                        tracing::warn!(%error, "发送下载完成通知失败");
                    }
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
    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();
    // single-instance must be registered before deep-link.
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            forward_launch_args(app, args);
        }));
    }
    builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(Arc::new(AppState::default()))
        .manage(LaunchArgs::default())
        .on_page_load(|webview, payload| {
            if payload.event() != tauri::webview::PageLoadEvent::Finished {
                return;
            }
            let handle = webview.app_handle();
            let args = handle.state::<LaunchArgs>().0.lock().unwrap().clone();
            if !args.is_empty() && handle.emit(LAUNCH_ARGS_EVENT, args).is_err() {
                tracing::warn!("转发初始启动参数失败");
            }
        })
        .setup(|app| {
            let sink = TauriEventSink::shared(app.handle());
            system::warn_if_firewall_blocks_inbound(&sink);

            #[cfg(any(target_os = "linux", all(debug_assertions, windows)))]
            if let Err(error) = app.deep_link().register_all() {
                tracing::warn!(%error, "注册开发模式 URL 协议失败");
            }

            let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &quit_item])?;
            let icon = Image::from_bytes(include_bytes!("../icons/32x32.png"))?;
            let allow_exit = Arc::new(AtomicBool::new(false));
            let tray = TrayIconBuilder::with_id("main-tray")
                .icon(icon)
                .tooltip("闪载")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => show_main_window(app),
                    "quit" => {
                        if let Some(state) = app.try_state::<TrayState<tauri::Wry>>() {
                            state.allow_exit.store(true, Ordering::SeqCst);
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app)?;
            app.manage(TrayState {
                _icon: tray,
                allow_exit: allow_exit.clone(),
            });

            let initial_args = launch_payload(&std::env::args().skip(1).collect::<Vec<_>>());
            if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
                if !initial_args.is_empty() {
                    *app.state::<LaunchArgs>().0.lock().unwrap() = initial_args;
                }
                let win = window.clone();
                window.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        if !allow_exit.load(Ordering::SeqCst) {
                            api.prevent_close();
                            let _ = win.minimize();
                            let _ = win.hide();
                        }
                    }
                });
            }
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
            commands::system::set_shutdown_when_done,
            commands::system::open_log_file
        ])
        .run(tauri::generate_context!())
        .expect("error while running FlashGet");
}
