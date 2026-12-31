use crate::{
    app_state::Manager,
    error::{AppError, AppResult},
    events::{AppEvent, SharedEventSink},
    tasks::TaskStatus,
};
use std::{
    process::Command,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

const SHUTDOWN_DELAY_SECONDS: u64 = 30;

#[derive(Default)]
pub(crate) struct Shutdown {
    pub(crate) when_done: AtomicBool,
    pub(crate) scheduled: AtomicBool,
    pub(crate) generation: AtomicU64,
}

pub fn get_shutdown_when_done(manager: &Manager) -> bool {
    manager.shutdown.when_done.load(Ordering::Relaxed)
}

pub fn set_shutdown_when_done(manager: &Manager, enabled: bool) {
    manager.shutdown.when_done.store(enabled, Ordering::Relaxed);
    manager.shutdown.generation.fetch_add(1, Ordering::Relaxed);
    manager.shutdown.scheduled.store(false, Ordering::Relaxed);
}

pub fn cancel_pending_shutdown(manager: &Manager) {
    manager.shutdown.generation.fetch_add(1, Ordering::Relaxed);
    manager.shutdown.scheduled.store(false, Ordering::Relaxed);
}

pub(crate) async fn schedule_shutdown_if_ready(sink: &SharedEventSink, manager: &Manager) {
    if !manager.shutdown.when_done.load(Ordering::Relaxed)
        || manager.bt.resolving.try_write().is_err()
    {
        return;
    }

    let all_completed = {
        let tasks = manager.tasks.tasks.read().await;
        !tasks.is_empty()
            && tasks
                .values()
                .all(|task| task.info.status == TaskStatus::Completed)
    };
    if !all_completed
        || manager
            .shutdown
            .scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
    {
        return;
    }

    let generation = manager.shutdown.generation.load(Ordering::Relaxed);
    let sink = sink.clone();
    let manager = manager.clone();
    tokio::spawn(async move {
        sink.emit(AppEvent::ShutdownScheduled(SHUTDOWN_DELAY_SECONDS));
        tokio::time::sleep(Duration::from_secs(SHUTDOWN_DELAY_SECONDS)).await;

        let still_ready = manager.shutdown.when_done.load(Ordering::Relaxed)
            && manager.bt.resolving.try_write().is_ok()
            && manager.shutdown.generation.load(Ordering::Relaxed) == generation
            && {
                let tasks = manager.tasks.tasks.read().await;
                !tasks.is_empty()
                    && tasks
                        .values()
                        .all(|task| task.info.status == TaskStatus::Completed)
            };
        if !still_ready {
            manager.shutdown.scheduled.store(false, Ordering::Relaxed);
            return;
        }

        if let Err(error) = request_system_shutdown() {
            manager.shutdown.scheduled.store(false, Ordering::Relaxed);
            error.log("schedule_shutdown");
            sink.emit(AppEvent::ShutdownError(error.to_string()));
        }
    });
}

fn request_system_shutdown() -> AppResult<()> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("shutdown")
            .args(["/s", "/t", "0"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|error| AppError::Shutdown(format!("无法关闭 Windows：{error}")))?;
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("osascript")
            .args(["-e", "tell application \"System Events\" to shut down"])
            .spawn()
            .map_err(|error| AppError::Shutdown(format!("无法关闭 macOS：{error}")))?;
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("systemctl")
            .arg("poweroff")
            .spawn()
            .map_err(|error| AppError::Shutdown(format!("无法关闭计算机：{error}")))?;
    }

    Ok(())
}
