use crate::{
    app_state::Manager,
    engines::bt,
    error::{AppError, AppResult},
    system::{cancel_pending_shutdown, schedule_shutdown_if_ready},
    tasks::{persistence, DownloadTask, HttpTaskRecord, TaskEngine, TaskStatus},
};
use tauri::{AppHandle, Emitter};

/// Snapshot every HTTP task into the persistent record set. Called after any
/// lifecycle mutation so a restart rebuilds the same task list.
pub(crate) async fn persist_http(manager: &Manager) {
    // Serialize before taking the snapshot. Atomic rename alone cannot stop a
    // slower, earlier snapshot from replacing the latest one.
    let _save = manager.tasks.saving_http.lock().await;
    let records: Vec<HttpTaskRecord> = {
        let tasks = manager.tasks.tasks.read().await;
        tasks
            .values()
            .filter_map(|task| match &task.engine {
                TaskEngine::Http { .. } => Some(HttpTaskRecord {
                    id: task.info.id.clone(),
                    url: task.info.url.clone(),
                    file_name: task.info.file_name.clone(),
                    destination: task.info.destination.clone(),
                    total: task.info.total,
                    status: task.info.status,
                    connections: task.connections,
                }),
                TaskEngine::Bt { .. } => None,
            })
            .collect()
    };
    persistence::save_http_tasks_quiet(&records).await;
}

/// The single seam for task lifecycle. All protocol branching lives behind
/// this interface; commands are thin adapters that only translate Tauri state.
pub(crate) async fn list_tasks(
    app: &AppHandle<impl tauri::Runtime>,
    manager: &Manager,
) -> AppResult<Vec<DownloadTask>> {
    bt::restore_if_present(app, manager).await?;
    restore_http_tasks_once(app, manager).await?;
    let tasks = manager.tasks.tasks.read().await;
    let mut result: Vec<_> = tasks.values().map(|task| task.info.clone()).collect();
    result.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(result)
}

async fn restore_http_tasks_once(
    app: &AppHandle<impl tauri::Runtime>,
    manager: &Manager,
) -> AppResult<()> {
    let records = persistence::load_http_tasks().await?;
    for record in &records {
        let exists = {
            let tasks = manager.tasks.tasks.read().await;
            tasks.contains_key(&record.id)
        };
        if !exists {
            crate::engines::http::restore_task(app, manager, record).await;
        }
    }
    Ok(())
}

pub(crate) async fn pause_download(manager: &Manager, id: &str) -> AppResult<()> {
    let _change = manager.bt.changes.lock().await;
    let engine = {
        let tasks = manager.tasks.tasks.read().await;
        tasks.get(id).map(|task| task.engine.clone())
    };
    let Some(engine) = engine else {
        return Err(AppError::NotFound("找不到下载任务".into()));
    };
    match engine {
        TaskEngine::Bt { handle, .. } => {
            let session = manager
                .bt
                .session
                .lock()
                .await
                .clone()
                .ok_or("BT 会话未启动")?;
            session
                .pause(&handle)
                .await
                .map_err(|error| error.to_string())?;
        }
        TaskEngine::Http { cancellation } => {
            cancellation.cancel();
            let mut tasks = manager.tasks.tasks.write().await;
            let task = tasks.get_mut(id).ok_or("找不到下载任务")?;
            task.info.status = TaskStatus::Paused;
            task.info.speed = 0;
            task.info.eta_seconds = None;
        }
    }
    persist_http(manager).await;
    Ok(())
}

pub(crate) async fn resume_download(
    app: &AppHandle<impl tauri::Runtime>,
    manager: &Manager,
    id: &str,
) -> AppResult<()> {
    let _change = manager.bt.changes.lock().await;
    let engine = {
        let tasks = manager.tasks.tasks.read().await;
        tasks.get(id).map(|task| task.engine.clone())
    };
    let Some(engine) = engine else {
        return Err(AppError::NotFound("找不到下载任务".into()));
    };
    match engine {
        TaskEngine::Bt { handle, .. } => {
            let session = manager
                .bt
                .session
                .lock()
                .await
                .clone()
                .ok_or("BT 会话未启动")?;
            if handle.stats().finished {
                return Err("任务已经完成".into());
            }
            session
                .unpause(&handle)
                .await
                .map_err(|error| error.to_string())?;
        }
        TaskEngine::Http { .. } => {
            let cancellation = {
                let mut tasks = manager.tasks.tasks.write().await;
                let task = tasks.get_mut(id).ok_or("找不到下载任务")?;
                if matches!(
                    task.info.status,
                    TaskStatus::Completed | TaskStatus::Downloading
                ) {
                    return Ok(());
                }
                task.info.status = TaskStatus::Downloading;
                task.info.error = None;
                let cancellation = tokio_util::sync::CancellationToken::new();
                task.engine = TaskEngine::Http {
                    cancellation: cancellation.clone(),
                };
                cancellation
            };
            crate::engines::http::spawn_download(app, manager, id, cancellation);
        }
    }
    persist_http(manager).await;
    Ok(())
}

pub(crate) async fn delete_download(manager: &Manager, id: &str) -> AppResult<()> {
    let _change = manager.bt.changes.lock().await;
    let engine = {
        let tasks = manager.tasks.tasks.read().await;
        tasks.get(id).map(|task| task.engine.clone())
    };
    let Some(engine) = engine else {
        return Err(AppError::NotFound("找不到下载任务".into()));
    };
    if let TaskEngine::Bt { handle, .. } = engine {
        let session = manager
            .bt
            .session
            .lock()
            .await
            .clone()
            .ok_or("BT 会话未启动")?;
        session
            .delete(handle.id().into(), false)
            .await
            .map_err(|error| format!("删除 BT 任务失败：{error}"))?;
    }
    let task = manager
        .tasks
        .tasks
        .write()
        .await
        .remove(id)
        .ok_or("找不到下载任务")?;
    task.engine.cancellation().cancel();
    if let TaskEngine::Bt { .. } = task.engine {
        manager.bt.torrents.write().await.remove(id);
    }
    cancel_pending_shutdown(manager);
    persist_http(manager).await;
    Ok(())
}

pub(crate) async fn update_progress(
    app: &AppHandle<impl tauri::Runtime>,
    manager: &Manager,
    id: &str,
    downloaded: u64,
    total: u64,
    speed: u64,
    status: TaskStatus,
) {
    let payload = {
        let mut tasks = manager.tasks.tasks.write().await;
        tasks.get_mut(id).map(|task| {
            task.info.downloaded = downloaded;
            task.info.total = total;
            task.info.speed = speed;
            task.info.status = status;
            task.info.eta_seconds =
                estimate_eta(task.info.eta_seconds, downloaded, total, speed, status);
            task.info.clone()
        })
    };
    if let Some(payload) = payload {
        if let Err(error) = app.emit("download-progress", payload) {
            tracing::debug!(task_id = %id, %error, "发送下载进度事件失败");
        }
    }
    if status.is_terminal() {
        persist_http(manager).await;
    }
    if status == TaskStatus::Completed {
        schedule_shutdown_if_ready(app, manager).await;
    }
}

fn estimate_eta(
    previous: Option<u64>,
    downloaded: u64,
    total: u64,
    speed: u64,
    status: TaskStatus,
) -> Option<u64> {
    if status != TaskStatus::Downloading || speed == 0 || downloaded >= total {
        return None;
    }
    let current = total.saturating_sub(downloaded).div_ceil(speed);
    Some(match previous {
        Some(previous) => ((previous as f64 * 0.7) + (current as f64 * 0.3)).round() as u64,
        None => current,
    })
}

#[cfg(test)]
mod tests {
    use super::estimate_eta;
    use crate::tasks::TaskStatus;

    #[tokio::test]
    async fn batch_persistence_never_replaces_new_tasks_with_an_older_snapshot(
    ) -> anyhow::Result<()> {
        use super::*;
        let app = tauri::test::mock_app();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let (app, manager, dir) = (&app, &manager, &dir);
        let add = |i: usize| async move {
            let record = HttpTaskRecord {
                id: i.to_string(),
                url: "http://localhost/test".into(),
                file_name: i.to_string(),
                destination: dir.path().to_string_lossy().into_owned(),
                total: 1,
                status: TaskStatus::Completed,
                connections: 1,
            };
            crate::engines::http::restore_task(app.handle(), manager, &record).await;
            persist_http(manager).await;
        };
        futures_util::future::join_all((0..64).map(add)).await;
        assert_eq!(persistence::load_http_tasks().await?.len(), 64);
        Ok(())
    }

    #[test]
    fn calculates_and_smooths_eta() {
        assert_eq!(
            estimate_eta(None, 500, 1_000, 100, TaskStatus::Downloading),
            Some(5)
        );
        assert_eq!(
            estimate_eta(Some(10), 500, 1_000, 100, TaskStatus::Downloading),
            Some(9)
        );
        assert_eq!(
            estimate_eta(Some(10), 500, 1_000, 0, TaskStatus::Downloading),
            None
        );
    }
}
