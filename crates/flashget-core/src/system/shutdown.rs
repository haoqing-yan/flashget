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
    /// Generation that owns the current countdown. A stale countdown must not
    /// clear the flag of a newer one.
    pub(crate) scheduled_generation: AtomicU64,
}

pub fn get_shutdown_when_done(manager: &Manager) -> bool {
    manager.shutdown.when_done.load(Ordering::Relaxed)
}

pub fn set_shutdown_when_done(manager: &Manager, enabled: bool) {
    manager.shutdown.when_done.store(enabled, Ordering::Relaxed);
    cancel_pending_shutdown(manager);
}

pub fn cancel_pending_shutdown(manager: &Manager) {
    manager.shutdown.generation.fetch_add(1, Ordering::AcqRel);
    manager.shutdown.scheduled.store(false, Ordering::Release);
}

fn clear_scheduled_if_generation(manager: &Manager, generation: u64) {
    if manager
        .shutdown
        .scheduled_generation
        .compare_exchange(generation, u64::MAX, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        manager.shutdown.scheduled.store(false, Ordering::Release);
    }
}

async fn all_tasks_completed(manager: &Manager) -> bool {
    let tasks = manager.tasks.tasks.read().await;
    !tasks.is_empty()
        && tasks
            .values()
            .all(|task| task.info.status == TaskStatus::Completed)
}

pub(crate) async fn schedule_shutdown_if_ready(sink: &SharedEventSink, manager: &Manager) {
    if !manager.shutdown.when_done.load(Ordering::Acquire)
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

    let generation = manager.shutdown.generation.load(Ordering::Acquire);
    manager
        .shutdown
        .scheduled_generation
        .store(generation, Ordering::Release);
    // A cancellation between reading `generation` and publishing
    // `scheduled_generation` must abort this countdown.
    if manager.shutdown.generation.load(Ordering::Acquire) != generation {
        clear_scheduled_if_generation(manager, generation);
        return;
    }

    let sink = sink.clone();
    let manager = manager.clone();
    tokio::spawn(async move {
        if run_shutdown_countdown(
            &sink,
            &manager,
            generation,
            Duration::from_secs(SHUTDOWN_DELAY_SECONDS),
        )
        .await
        {
            if let Err(error) = request_system_shutdown() {
                clear_scheduled_if_generation(&manager, generation);
                error.log("schedule_shutdown");
                sink.emit(AppEvent::ShutdownError(error.to_string()));
            }
        }
    });
}

/// Wait out the countdown and re-validate every cancellation condition.
/// Returns `true` only when the system shutdown should actually be requested.
pub(crate) async fn run_shutdown_countdown(
    sink: &SharedEventSink,
    manager: &Manager,
    generation: u64,
    delay: Duration,
) -> bool {
    sink.emit(AppEvent::ShutdownScheduled(delay.as_secs()));
    tokio::time::sleep(delay).await;

    let still_ready = manager.shutdown.when_done.load(Ordering::Acquire)
        && manager.bt.resolving.try_write().is_ok()
        && manager.shutdown.generation.load(Ordering::Acquire) == generation
        && manager
            .shutdown
            .scheduled_generation
            .load(Ordering::Acquire)
            == generation
        && all_tasks_completed(manager).await;
    if !still_ready {
        clear_scheduled_if_generation(manager, generation);
        return false;
    }
    true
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::{DownloadTask, HttpTaskRecord, TaskStatus};
    use std::time::Instant;

    async fn completed_task(id: &str, manager: &Manager) {
        let record = HttpTaskRecord {
            id: id.into(),
            url: "http://localhost/file".into(),
            file_name: "file".into(),
            destination: std::env::temp_dir().to_string_lossy().into_owned(),
            total: 1,
            status: TaskStatus::Completed,
            connections: 1,
            validator: None,
        };
        crate::engines::http::restore_task(&crate::noop_sink(), manager, &record).await;
    }

    fn mark_generation_scheduled(manager: &Manager, generation: u64) {
        manager.shutdown.scheduled.store(true, Ordering::Release);
        manager
            .shutdown
            .scheduled_generation
            .store(generation, Ordering::Release);
    }

    #[tokio::test]
    async fn countdown_is_cancelled_by_cancel_pending_shutdown() {
        let sink = crate::noop_sink();
        let manager = Manager::default();
        set_shutdown_when_done(&manager, true);
        completed_task("one", &manager).await;
        let generation = manager.shutdown.generation.load(Ordering::Acquire);
        mark_generation_scheduled(&manager, generation);
        let countdown = tokio::spawn({
            let sink = sink.clone();
            let manager = manager.clone();
            async move {
                run_shutdown_countdown(&sink, &manager, generation, Duration::from_millis(40)).await
            }
        });
        cancel_pending_shutdown(&manager);
        assert!(!countdown.await.unwrap());
        assert!(!manager.shutdown.scheduled.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn countdown_is_cancelled_when_a_new_task_is_added() {
        let sink = crate::noop_sink();
        let manager = Manager::default();
        set_shutdown_when_done(&manager, true);
        completed_task("one", &manager).await;
        let generation = manager.shutdown.generation.load(Ordering::Acquire);
        mark_generation_scheduled(&manager, generation);
        let countdown = tokio::spawn({
            let sink = sink.clone();
            let manager = manager.clone();
            async move {
                run_shutdown_countdown(&sink, &manager, generation, Duration::from_millis(40)).await
            }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        manager.tasks.tasks.write().await.insert(
            "active".into(),
            crate::tasks::ManagedTask {
                info: DownloadTask {
                    id: "active".into(),
                    url: "http://localhost/a".into(),
                    file_name: "a".into(),
                    destination: String::new(),
                    downloaded: 0,
                    total: 1,
                    speed: 0,
                    eta_seconds: None,
                    peers_connected: 0,
                    peers_seen: 0,
                    bt: None,
                    status: TaskStatus::Downloading,
                    error: None,
                    created_at: 0,
                },
                engine: crate::tasks::TaskEngine::Http {
                    cancellation: tokio_util::sync::CancellationToken::new(),
                    validator: None,
                },
                connections: 1,
                order: 1,
                transfer: Default::default(),
            },
        );
        assert!(!countdown.await.unwrap());
        assert!(!manager.shutdown.scheduled.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn stale_countdown_never_clears_a_newer_schedule() {
        let sink = crate::noop_sink();
        let manager = Manager::default();
        set_shutdown_when_done(&manager, true);
        completed_task("one", &manager).await;
        let old_generation = manager.shutdown.generation.load(Ordering::Acquire);
        mark_generation_scheduled(&manager, old_generation);
        let old = tokio::spawn({
            let sink = sink.clone();
            let manager = manager.clone();
            async move {
                run_shutdown_countdown(&sink, &manager, old_generation, Duration::from_millis(40))
                    .await
            }
        });
        cancel_pending_shutdown(&manager);
        let new_generation = manager.shutdown.generation.load(Ordering::Acquire);
        mark_generation_scheduled(&manager, new_generation);
        assert!(!old.await.unwrap(), "cancelled generation must not fire");
        assert!(
            manager.shutdown.scheduled.load(Ordering::Acquire),
            "new generation's countdown must stay scheduled"
        );
        assert_eq!(
            manager
                .shutdown
                .scheduled_generation
                .load(Ordering::Acquire),
            new_generation
        );
    }

    #[tokio::test]
    async fn untouched_countdown_becomes_ready() {
        let sink = crate::noop_sink();
        let manager = Manager::default();
        set_shutdown_when_done(&manager, true);
        completed_task("one", &manager).await;
        let generation = manager.shutdown.generation.load(Ordering::Acquire);
        mark_generation_scheduled(&manager, generation);
        let start = Instant::now();
        assert!(
            run_shutdown_countdown(&sink, &manager, generation, Duration::from_millis(20)).await
        );
        assert!(start.elapsed() >= Duration::from_millis(20));
    }
}
