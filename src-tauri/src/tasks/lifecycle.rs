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
                TaskEngine::Http { validator, .. } => Some(HttpTaskRecord {
                    id: task.info.id.clone(),
                    url: task.info.url.clone(),
                    file_name: task.info.file_name.clone(),
                    destination: task.info.destination.clone(),
                    total: task.info.total,
                    status: task.info.status,
                    connections: task.connections,
                    validator: validator.clone(),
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
    let change = manager.bt.changes.lock().await;
    let save = manager.tasks.saving_http.lock().await;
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
    drop(save);
    drop(change);
    super::scheduler::dispatch(app, manager).await;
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
    let (status, transfer) = {
        let tasks = manager.tasks.tasks.read().await;
        let task = tasks.get(id).ok_or("找不到下载任务")?;
        (task.info.status, task.transfer.clone())
    };
    if !matches!(status, TaskStatus::Queued | TaskStatus::Downloading) {
        return Ok(());
    }
    match engine {
        TaskEngine::Bt { handle, .. } if status == TaskStatus::Downloading => {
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
        TaskEngine::Bt { .. } => (),
        TaskEngine::Http { cancellation, .. } => {
            cancellation.cancel();
            // Wait for buffered writes/merge to finish before allowing resume.
            drop(transfer.lock().await);
        }
    }
    {
        let mut tasks = manager.tasks.tasks.write().await;
        let task = tasks.get_mut(id).ok_or("找不到下载任务")?;
        if task.info.status.is_terminal() {
            return Ok(());
        }
        task.info.status = TaskStatus::Paused;
        task.info.speed = 0;
        task.info.eta_seconds = None;
    }
    persist_http(manager).await;
    Ok(())
}

pub(crate) async fn resume_download(
    app: &AppHandle<impl tauri::Runtime>,
    manager: &Manager,
    id: &str,
) -> AppResult<()> {
    {
        let _change = manager.bt.changes.lock().await;
        let mut tasks = manager.tasks.tasks.write().await;
        let task = tasks.get_mut(id).ok_or("找不到下载任务")?;
        if !matches!(task.info.status, TaskStatus::Paused | TaskStatus::Failed) {
            return Ok(());
        }
        match &mut task.engine {
            TaskEngine::Bt { handle, .. } if handle.stats().finished => {
                return Err("任务已经完成".into())
            }
            TaskEngine::Http { cancellation, .. } => {
                *cancellation = tokio_util::sync::CancellationToken::new()
            }
            _ => (),
        }
        cancel_pending_shutdown(manager);
        task.info.status = TaskStatus::Queued;
        task.info.error = None;
        task.order = manager.scheduler.next_order();
        let _ = app.emit("download-progress", &task.info);
    }
    super::scheduler::dispatch(app, manager).await;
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
    drop(task.transfer.lock().await);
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
    let http = payload.as_ref().is_some_and(|p| p.bt.is_none());
    if let Some(payload) = payload {
        if let Err(error) = app.emit("download-progress", payload) {
            tracing::debug!(task_id = %id, %error, "发送下载进度事件失败");
        }
    }
    if status.is_terminal() && http {
        persist_http(manager).await;
    }
    if status == TaskStatus::Completed {
        schedule_shutdown_if_ready(app, manager).await;
    }
}

pub(crate) async fn task_target(
    task: &DownloadTask,
    folder: bool,
) -> AppResult<std::path::PathBuf> {
    let dir = std::path::PathBuf::from(&task.destination);
    if !dir.is_absolute() || !tokio::fs::metadata(&dir).await.is_ok_and(|m| m.is_dir()) {
        return Err(AppError::NotFound("下载目录不存在或路径无效".into()));
    }
    if folder || task.bt.is_some() {
        return Ok(dir);
    }
    if task.status != TaskStatus::Completed {
        return Err("文件尚未下载完成".into());
    }
    crate::engines::http::validate_name(&task.file_name)?;
    let file = dir.join(&task.file_name);
    let ext = file
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(
        ext.as_str(),
        "pdf"
            | "txt"
            | "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "bmp"
            | "mp4"
            | "mov"
            | "mkv"
            | "avi"
            | "mp3"
            | "wav"
            | "flac"
            | "m4a"
            | "zip"
            | "7z"
            | "rar"
            | "docx"
            | "xlsx"
            | "pptx"
    ) {
        return Err("此类型请在下载目录中检查后手动打开".into());
    }
    let metadata = tokio::fs::symlink_metadata(&file)
        .await
        .map_err(|_| AppError::NotFound("文件已移动或删除".into()))?;
    if !metadata.is_file() {
        return Err("仅支持打开普通文件".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 != 0 {
            return Err("请在目录中手动检查可执行文件".into());
        }
    }
    Ok(file)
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
                validator: None,
            };
            crate::engines::http::restore_task(app.handle(), manager, &record).await;
            persist_http(manager).await;
        };
        futures_util::future::join_all((0..64).map(add)).await;
        assert_eq!(persistence::load_http_tasks().await?.len(), 64);
        Ok(())
    }

    #[tokio::test]
    async fn queue_respects_capacity_priority_and_paused_tasks() -> anyhow::Result<()> {
        use super::*;
        let app = tauri::test::mock_app();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        for id in ["first", "second", "third"] {
            let record = HttpTaskRecord {
                id: id.into(),
                url: format!("http://{}/{id}", listener.local_addr()?),
                file_name: id.into(),
                destination: dir.path().to_string_lossy().into_owned(),
                total: 8,
                status: TaskStatus::Paused,
                connections: 1,
                validator: None,
            };
            crate::engines::http::restore_task(app.handle(), &manager, &record).await;
        }
        crate::tasks::scheduler::configure(app.handle(), &manager, 1, 0).await?;
        for id in ["first", "second", "third"] {
            resume_download(app.handle(), &manager, id).await?;
        }
        assert_eq!(
            manager.tasks.tasks.read().await["second"].info.status,
            TaskStatus::Queued
        );
        crate::tasks::scheduler::promote(&manager, "third").await?;
        let _stalled =
            tokio::time::timeout(std::time::Duration::from_secs(1), listener.accept()).await??;
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            pause_download(&manager, "first"),
        )
        .await??;
        crate::tasks::scheduler::dispatch(app.handle(), &manager).await;
        let tasks = manager.tasks.tasks.read().await;
        assert_eq!(tasks["first"].info.status, TaskStatus::Paused);
        assert_eq!(tasks["second"].info.status, TaskStatus::Queued);
        assert_eq!(tasks["third"].info.status, TaskStatus::Downloading);
        tasks["third"].engine.cancellation().cancel();
        Ok(())
    }

    #[tokio::test]
    async fn restore_waits_for_full_snapshot_before_admitting_transfers() -> anyhow::Result<()> {
        use super::*;
        let app = tauri::test::mock_app();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let record = HttpTaskRecord {
            id: "restoring".into(),
            url: "http://localhost/file".into(),
            file_name: "file".into(),
            destination: dir.path().to_string_lossy().into_owned(),
            total: 1,
            status: TaskStatus::Downloading,
            connections: 1,
            validator: None,
        };
        crate::engines::http::restore_task(app.handle(), &manager, &record).await;
        assert_eq!(
            manager.tasks.tasks.read().await["restoring"].info.status,
            TaskStatus::Queued
        );
        Ok(())
    }

    #[tokio::test]
    async fn file_actions_reject_unfinished_files_and_unsafe_targets() -> anyhow::Result<()> {
        use super::*;
        let dir = tempfile::tempdir()?;
        let mut task = DownloadTask {
            id: "local".into(),
            file_name: "note.txt".into(),
            url: String::new(),
            destination: dir.path().to_string_lossy().into_owned(),
            downloaded: 0,
            total: 1,
            speed: 0,
            eta_seconds: None,
            peers_connected: 0,
            peers_seen: 0,
            bt: None,
            status: TaskStatus::Paused,
            error: None,
        };
        tokio::fs::write(dir.path().join("note.txt"), b"a").await?;
        assert!(task_target(&task, false).await.is_err());
        assert_eq!(task_target(&task, true).await?, dir.path());
        task.status = TaskStatus::Completed;
        assert_eq!(
            task_target(&task, false).await?,
            dir.path().join("note.txt")
        );
        task.file_name = "../note.txt".into();
        assert!(task_target(&task, false).await.is_err());
        task.file_name = "run.exe".into();
        tokio::fs::write(dir.path().join("run.exe"), b"a").await?;
        assert!(task_target(&task, false).await.is_err());
        task.bt = Some(Default::default());
        assert_eq!(task_target(&task, false).await?, dir.path());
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
