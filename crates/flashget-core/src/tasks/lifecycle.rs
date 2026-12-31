use crate::{
    app_state::Manager,
    engines::bt,
    error::{AppError, AppResult},
    events::{AppEvent, SharedEventSink},
    system::{cancel_pending_shutdown, schedule_shutdown_if_ready},
    tasks::{persistence, DownloadTask, HttpTaskRecord, TaskEngine, TaskStatus},
};

/// Snapshot every HTTP task into the persistent record set. Called after any
/// lifecycle mutation so a restart rebuilds the same task list. Redundant
/// full rewrites are skipped when the serialized snapshot did not change.
pub(crate) async fn persist_http(manager: &Manager) {
    // Serialize before taking the snapshot. Atomic rename alone cannot stop a
    // slower, earlier snapshot from replacing the latest one.
    let _save = manager.tasks.saving_http.lock().await;
    let mut records: Vec<HttpTaskRecord> = {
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
    records.sort_by(|a, b| a.id.cmp(&b.id));
    let Ok(json) = persistence::serialize_http_tasks(&records) else {
        return;
    };
    let path = match persistence::records_path() {
        Ok(path) => path,
        Err(_) => return,
    };
    let mut cache = manager.tasks.persisted_http.lock().await;
    if cache
        .as_ref()
        .is_some_and(|(cached_path, cached_json)| cached_path == &path && cached_json == &json)
    {
        return;
    }
    if persistence::save_http_tasks_quiet(&records).await {
        *cache = Some((path, json));
    }
}

/// The single seam for task lifecycle. All protocol branching lives behind
/// this interface; commands are thin adapters that only translate Tauri state.
pub async fn list_tasks(app: &SharedEventSink, manager: &Manager) -> AppResult<Vec<DownloadTask>> {
    bt::restore_if_present(app, manager).await?;
    restore_http_tasks_once(app, manager).await?;
    let tasks = manager.tasks.tasks.read().await;
    let mut result: Vec<_> = tasks.values().map(|task| task.info.clone()).collect();
    // Stable order by creation time, then id, instead of random UUID order.
    result.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    Ok(result)
}

async fn restore_http_tasks_once(app: &SharedEventSink, manager: &Manager) -> AppResult<()> {
    // The `saving_http` lock serializes restoration with concurrent snapshots,
    // but never spans slow BT session operations.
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
    super::scheduler::dispatch(app, manager).await;
    Ok(())
}

/// Pause a task without emitting events or dispatching the queue. Used by the
/// core and by tests; command handlers should call `pause_download_with_events`.
pub async fn pause_download(manager: &Manager, id: &str) -> AppResult<()> {
    let (engine, transfer) = {
        let _change = manager.bt.changes.lock().await;
        let tasks = manager.tasks.tasks.read().await;
        let task = tasks
            .get(id)
            .ok_or_else(|| AppError::NotFound("找不到下载任务".into()))?;
        if !matches!(
            task.info.status,
            TaskStatus::Queued | TaskStatus::Downloading
        ) {
            return Ok(());
        }
        (task.engine.clone(), task.transfer.clone())
    };

    match engine {
        TaskEngine::Bt { handle, .. } => {
            // Serialize with the BT tick and dispatch for this torrent; the
            // global `changes` lock is never held across session.pause.
            let _transfer = transfer.lock().await;
            let status = {
                let _change = manager.bt.changes.lock().await;
                let tasks = manager.tasks.tasks.read().await;
                match tasks.get(id).map(|task| task.info.status) {
                    Some(status) => status,
                    None => return Err(AppError::NotFound("找不到下载任务".into())),
                }
            };
            if status == TaskStatus::Downloading && handle.stats().live.is_some() {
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
            commit_paused(manager, id).await
        }
        TaskEngine::Http { cancellation, .. } => {
            cancellation.cancel();
            // Wait for buffered writes/merge to finish before allowing resume,
            // and so a concurrent HTTP failure's Failed status is visible.
            drop(transfer.lock().await);
            commit_paused(manager, id).await
        }
    }
}

async fn commit_paused(manager: &Manager, id: &str) -> AppResult<()> {
    {
        let _change = manager.bt.changes.lock().await;
        let mut tasks = manager.tasks.tasks.write().await;
        let task = tasks.get_mut(id).ok_or("找不到下载任务")?;
        // A terminal status (e.g. HTTP error -> Failed) wins over the pause.
        if task.info.status.is_terminal() || task.info.status == TaskStatus::Paused {
            return Ok(());
        }
        task.info.status = TaskStatus::Paused;
        task.info.speed = 0;
        task.info.eta_seconds = None;
    }
    persist_http(manager).await;
    Ok(())
}

/// Command-facing pause: pauses the task, emits its progress snapshot and
/// admits queued work into the freed slot.
pub async fn pause_download_with_events(
    app: &SharedEventSink,
    manager: &Manager,
    id: &str,
) -> AppResult<()> {
    pause_download(manager, id).await?;
    if let Some(task) = manager.tasks.tasks.read().await.get(id) {
        app.emit(AppEvent::download_progress(task.info.clone()));
    }
    super::scheduler::dispatch(app, manager).await;
    Ok(())
}

pub async fn resume_download(app: &SharedEventSink, manager: &Manager, id: &str) -> AppResult<()> {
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
        app.emit(AppEvent::download_progress(task.info.clone()));
    }
    super::scheduler::dispatch(app, manager).await;
    persist_http(manager).await;
    Ok(())
}

/// Delete a task without dispatching the queue; command handlers should call
/// `delete_download_with_events`.
pub async fn delete_download(manager: &Manager, id: &str) -> AppResult<()> {
    let (engine, transfer) = {
        let _change = manager.bt.changes.lock().await;
        let tasks = manager.tasks.tasks.read().await;
        let task = tasks
            .get(id)
            .ok_or_else(|| AppError::NotFound("找不到下载任务".into()))?;
        (task.engine.clone(), task.transfer.clone())
    };
    let _transfer = transfer.lock().await;
    if let TaskEngine::Bt { handle, .. } = &engine {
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
    let task = {
        let _change = manager.bt.changes.lock().await;
        let mut tasks = manager.tasks.tasks.write().await;
        let removed = tasks.remove(id).ok_or("找不到下载任务")?;
        if matches!(engine, TaskEngine::Bt { .. }) {
            manager.bt.torrents.write().await.remove(id);
        }
        removed
    };
    task.engine.cancellation().cancel();
    cancel_pending_shutdown(manager);
    persist_http(manager).await;
    drop(_transfer);
    // Best-effort cleanup of `.part.*` and merge leftovers.
    let _ = crate::engines::http::cleanup_task_files(&task.info.destination, &task.info.file_name)
        .await;
    Ok(())
}

/// Command-facing delete: removes the task and admits queued work into the
/// freed slot.
pub async fn delete_download_with_events(
    app: &SharedEventSink,
    manager: &Manager,
    id: &str,
) -> AppResult<()> {
    delete_download(manager, id).await?;
    super::scheduler::dispatch(app, manager).await;
    Ok(())
}

pub(crate) async fn update_progress(
    app: &SharedEventSink,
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
        app.emit(AppEvent::download_progress(payload));
    }
    if status.is_terminal() && http {
        persist_http(manager).await;
    }
    if status == TaskStatus::Completed {
        schedule_shutdown_if_ready(app, manager).await;
    }
}

pub async fn task_target(task: &DownloadTask, folder: bool) -> AppResult<std::path::PathBuf> {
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
        let app = crate::noop_sink();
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
            crate::engines::http::restore_task(app, manager, &record).await;
            persist_http(manager).await;
        };
        futures_util::future::join_all((0..64).map(add)).await;
        assert_eq!(persistence::load_http_tasks().await?.len(), 64);
        Ok(())
    }

    #[tokio::test]
    async fn persist_http_skips_identical_snapshots() -> anyhow::Result<()> {
        use super::*;
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let record = HttpTaskRecord {
            id: "stable".into(),
            url: "http://localhost/test".into(),
            file_name: "test".into(),
            destination: dir.path().to_string_lossy().into_owned(),
            total: 1,
            status: TaskStatus::Paused,
            connections: 1,
            validator: None,
        };
        crate::engines::http::restore_task(&crate::noop_sink(), &manager, &record).await;
        persist_http(&manager).await;
        let path = persistence::records_path()?;
        let first = tokio::fs::metadata(&path).await?.modified()?;
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        persist_http(&manager).await;
        assert_eq!(tokio::fs::metadata(&path).await?.modified()?, first);
        Ok(())
    }

    #[tokio::test]
    async fn corrupted_tasks_json_does_not_hide_list_tasks() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let record = HttpTaskRecord {
            id: "survivor".into(),
            url: "http://localhost/test".into(),
            file_name: "test".into(),
            destination: dir.path().to_string_lossy().into_owned(),
            total: 1,
            status: TaskStatus::Paused,
            connections: 1,
            validator: None,
        };
        crate::engines::http::restore_task(&app, &manager, &record).await;
        persist_http(&manager).await;
        tokio::fs::write(persistence::records_path()?, b"{{{broken").await?;
        let tasks = list_tasks(&app, &manager).await?;
        assert_eq!(tasks.len(), 1);
        assert!(persistence::load_http_tasks().await?.is_empty());
        assert!(persistence::records_path()?
            .with_extension("json.broken")
            .exists());
        Ok(())
    }

    #[tokio::test]
    async fn list_tasks_orders_by_created_at_then_id() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        for (id, created_at) in [("zeta", 200), ("alpha", 100), ("beta", 100)] {
            manager.tasks.tasks.write().await.insert(
                id.into(),
                crate::tasks::ManagedTask {
                    info: DownloadTask {
                        id: id.into(),
                        url: "http://localhost/test".into(),
                        file_name: id.into(),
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
                        created_at,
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
        }
        let order: Vec<_> = list_tasks(&app, &manager)
            .await?
            .into_iter()
            .map(|task| task.id)
            .collect();
        assert_eq!(order, ["alpha", "beta", "zeta"]);
        Ok(())
    }

    #[tokio::test]
    async fn queue_respects_capacity_priority_and_paused_tasks() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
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
            crate::engines::http::restore_task(&app, &manager, &record).await;
        }
        crate::tasks::scheduler::configure(&app, &manager, 1, 0).await?;
        for id in ["first", "second", "third"] {
            resume_download(&app, &manager, id).await?;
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
        crate::tasks::scheduler::dispatch(&app, &manager).await;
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
        let app = crate::noop_sink();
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
        crate::engines::http::restore_task(&app, &manager, &record).await;
        assert_eq!(
            manager.tasks.tasks.read().await["restoring"].info.status,
            TaskStatus::Queued
        );
        Ok(())
    }

    #[tokio::test]
    async fn pause_does_not_overwrite_http_failed_status() -> anyhow::Result<()> {
        use super::*;
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let record = HttpTaskRecord {
            id: "failing".into(),
            url: format!(
                "http://{}/file",
                tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await?
                    .local_addr()?
            ),
            file_name: "file".into(),
            destination: dir.path().to_string_lossy().into_owned(),
            total: 1,
            status: TaskStatus::Paused,
            connections: 1,
            validator: None,
        };
        crate::engines::http::restore_task(&crate::noop_sink(), &manager, &record).await;
        // Simulate the HTTP worker committing a failure while pause waits on
        // the task's transfer lock.
        let worker = tokio::spawn({
            let manager = manager.clone();
            async move {
                let transfer = manager.tasks.tasks.read().await["failing"].transfer.clone();
                let _guard = transfer.lock().await;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let mut tasks = manager.tasks.tasks.write().await;
                let task = tasks.get_mut("failing").unwrap();
                task.info.status = TaskStatus::Failed;
                task.info.error = Some("连接失败".into());
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        tokio::time::timeout(
            std::time::Duration::from_millis(300),
            pause_download(&manager, "failing"),
        )
        .await??;
        worker.await?;
        let info = manager.tasks.tasks.read().await["failing"].info.clone();
        assert_eq!(info.status, TaskStatus::Failed);
        assert_eq!(info.error.as_deref(), Some("连接失败"));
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
            created_at: 0,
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
