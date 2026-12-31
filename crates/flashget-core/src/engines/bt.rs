use crate::{
    app_state::Manager,
    bt_metrics::{upload_bps, BtStats, PeerMeter},
    error::{AppError, AppResult},
    events::SharedEventSink,
    system::{bt_options, cancel_pending_shutdown, config_dir, TRACKER_REFRESH_INTERVAL},
    tasks::{
        lifecycle, unix_now_millis, DownloadTask, ManagedTask, TaskEngine, TaskStatus,
        TorrentFileInfo, TorrentMetadata,
    },
};
use lava_torrent::torrent::v1::Torrent;
use librqbit::api::TorrentIdOrHash;
use librqbit::{AddTorrent, AddTorrentOptions, Api, Session};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::fs;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub async fn parse_torrent(path: String) -> AppResult<TorrentMetadata> {
    tokio::task::spawn_blocking(move || read_metadata(path))
        .await
        .map_err(|e| AppError::caused("种子解析线程失败", e))?
}

fn read_metadata(path: String) -> AppResult<TorrentMetadata> {
    let source = PathBuf::from(&path);
    if source.extension().and_then(|extension| extension.to_str()) != Some("torrent") {
        return Err("请选择扩展名为 .torrent 的文件".into());
    }
    let torrent = Torrent::read_from_file(&source)
        .map_err(|error| AppError::caused("无效或损坏的种子文件", error))?;
    if torrent.length < 0 || torrent.piece_length <= 0 {
        return Err(AppError::Torrent(
            "种子中包含无效的文件大小或分片大小".into(),
        ));
    }

    let files = match &torrent.files {
        Some(items) => items
            .iter()
            .map(|file| {
                if file.length < 0 {
                    return Err(AppError::Torrent("种子文件列表中包含无效大小".into()));
                }
                Ok(TorrentFileInfo {
                    path: file.path.to_string_lossy().into_owned(),
                    length: file.length as u64,
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
        None => vec![TorrentFileInfo {
            path: torrent.name.clone(),
            length: torrent.length as u64,
        }],
    };

    let mut trackers = torrent.announce.iter().cloned().collect::<Vec<_>>();
    if let Some(tiers) = &torrent.announce_list {
        for tracker in tiers.iter().flatten() {
            if !trackers.contains(tracker) {
                trackers.push(tracker.clone());
            }
        }
    }

    Ok(TorrentMetadata {
        name: torrent.name.clone(),
        info_hash: torrent.info_hash(),
        total_size: torrent.length as u64,
        piece_length: torrent.piece_length as u64,
        piece_count: torrent.pieces.len(),
        trackers,
        files,
        source_path: source.to_string_lossy().into_owned(),
    })
}

pub async fn create_torrent_download(
    app: &SharedEventSink,
    manager: &Manager,
    path: String,
    destination: Option<String>,
    only_files: Option<Vec<usize>>,
) -> AppResult<DownloadTask> {
    let meta = parse_torrent(path.clone()).await?;
    // Validate before the duplicate-hash short-circuit below, so a stale
    // selection is reported even when the torrent is already in the list.
    validate_selection(&only_files, meta.files.len())?;
    let base_dir = destination
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .or_else(dirs::download_dir)
        .ok_or("无法确定下载目录")?;
    let folder_name = safe_folder_name(&meta.name, &meta.info_hash);
    {
        // Short read: duplicate check never spans session/network awaits.
        let _change = manager.bt.changes.lock().await;
        if let Some(task) = task_by_hash(manager, &meta.info_hash).await {
            if Path::new(&task.destination)
                .parent()
                .is_some_and(|parent| crate::tasks::store::same_target(parent, &base_dir))
            {
                return Ok(task);
            }
        }
    }
    // Per-hash discovery reservation serializes add_torrent for the same hash.
    let _discovery = manager.bt.resolving.read().await;
    cancel_pending_shutdown(manager);
    let (_reservation, _slot) = manager.bt.discovery.acquire(&meta.info_hash).await?;
    let session = ensure_session(app, manager, base_dir.clone()).await?;
    let target = {
        // Only the local folder reservation is serialized; no network awaits.
        let _change = manager.bt.changes.lock().await;
        prepare_bt_folder(manager, base_dir.join(folder_name), &meta.info_hash).await?
    };
    let torrent_id = TorrentIdOrHash::try_from(meta.info_hash.as_str())
        .map_err(|error| format!("种子哈希无效：{error}"))?;
    if session.get(torrent_id).is_some() {
        let details = Api::new(session.clone(), None)
            .api_torrent_details(torrent_id)
            .map_err(|error| format!("读取已有 BT 任务失败：{error}"))?;
        if !paths_match(&details.output_folder, &target) {
            let transfer = transfer_by_hash(manager, &meta.info_hash).await;
            let _guard = match transfer.as_ref() {
                Some(transfer) => Some(transfer.lock().await),
                None => None,
            };
            session
                .delete(torrent_id, false)
                .await
                .map_err(|error| format!("切换种子下载目录失败：{error}"))?;
            remove_torrent_from_manager(manager, meta.info_hash.as_str()).await;
        } else if let Some(task) = task_by_hash(manager, &meta.info_hash).await {
            return Ok(task);
        }
    }
    let bytes = fs::read(&path).await.map_err(|error| error.to_string())?;
    // Session I/O and metadata read happen outside `changes`.
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(bytes),
            Some(AddTorrentOptions {
                paused: true,
                overwrite: true,
                only_files,
                output_folder: Some(target.to_string_lossy().into_owned()),
                force_tracker_interval: Some(TRACKER_REFRESH_INTERVAL),
                ..Default::default()
            }),
        )
        .await
        .map_err(|error| AppError::Torrent(format!("启动 BT 下载失败：{error}")))?
        .into_handle()
        .ok_or("无法创建 BT 下载会话")?;

    let _change = manager.bt.changes.lock().await;
    if let Some(task) = task_by_hash(manager, &meta.info_hash).await {
        return Ok(task);
    }
    Ok(register_task(
        app,
        manager,
        &session,
        handle,
        Some(path),
        target.to_string_lossy().into_owned(),
    )
    .await)
}

// Call under a short `changes` guard, after the session is ready and before
// registration. `changes` only protects the target reservation, not I/O.
async fn prepare_bt_folder(manager: &Manager, target: PathBuf, hash: &str) -> AppResult<PathBuf> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .await
            .map_err(|e| AppError::caused("无法创建种子保存目录", e))?;
    }
    let occupied = manager.tasks.tasks.read().await.values().any(|task| {
        task.info.bt.as_ref().is_some_and(|bt| bt.info_hash != hash)
            && crate::tasks::store::same_target(Path::new(&task.info.destination), &target)
    });
    let name = target
        .file_name()
        .ok_or("种子目录无效")?
        .to_string_lossy()
        .into_owned();
    if !occupied {
        match fs::create_dir(&target).await {
            Ok(()) => return Ok(target),
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(AppError::caused("无法创建种子下载文件夹", error));
            }
            Err(_) => {}
        }
    }
    // Exclusive creation reserves the folder across concurrent torrents with
    // the same name before either has registered a task.
    for suffix in 0..64 {
        let candidate = target.with_file_name(format!(
            "{name}-{}{}",
            &hash[..hash.len().min(8)],
            if suffix == 0 {
                String::new()
            } else {
                format!("-{suffix}")
            }
        ));
        match fs::create_dir(&candidate).await {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(AppError::caused("无法创建种子下载文件夹", error)),
        }
    }
    Err(AppError::Other("同名种子目录过多，请更换保存目录".into()))
}

/// Reject selections librqbit would panic on. `None` means "every file".
fn validate_selection(selected: &Option<Vec<usize>>, file_count: usize) -> AppResult<()> {
    let Some(selected) = selected else {
        return Ok(());
    };
    if selected.is_empty() {
        return Err(AppError::InvalidInput("请至少选择一个文件".into()));
    }
    match selected.iter().find(|index| **index >= file_count) {
        Some(index) => Err(AppError::InvalidInput(format!(
            "所选文件序号 {index} 超出种子范围，请重新选择"
        ))),
        None => Ok(()),
    }
}

async fn task_by_hash(manager: &Manager, hash: &str) -> Option<DownloadTask> {
    manager
        .tasks
        .tasks
        .read()
        .await
        .values()
        .find(|task| task.info.bt.as_ref().is_some_and(|bt| bt.info_hash == hash))
        .map(|task| task.info.clone())
}

async fn transfer_by_hash(
    manager: &Manager,
    hash: &str,
) -> Option<std::sync::Arc<tokio::sync::Mutex<()>>> {
    let torrents = manager.bt.torrents.read().await;
    let id = torrents
        .iter()
        .find(|(_, handle)| handle.info_hash().as_string() == hash)
        .map(|(id, _)| id.clone())?;
    let tasks = manager.tasks.tasks.read().await;
    tasks.get(&id).map(|task| task.transfer.clone())
}

/// Resolve metadata independently; serialize registration with other BT changes.
pub async fn create_magnet_download(
    app: &SharedEventSink,
    manager: &Manager,
    magnet: String,
    destination: Option<String>,
) -> AppResult<DownloadTask> {
    let parsed = librqbit::Magnet::parse(&magnet)
        .map_err(|error| AppError::Torrent(format!("磁力链接无效：{error}")))?;
    let info_hash = parsed
        .as_id20()
        .ok_or("磁力链接缺少 info hash")?
        .as_string();
    let base_dir = destination
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .or_else(dirs::download_dir)
        .ok_or("无法确定下载目录")?;
    // Concurrent readers allow independent magnets. The guard also prevents a
    // shutdown countdown while discovery has not yet produced a visible task.
    let _discovery = manager.bt.resolving.read().await;
    cancel_pending_shutdown(manager);
    let _permit = manager.bt.discovery.acquire(&info_hash).await?;
    let folder_name = safe_folder_name(parsed.name.as_deref().unwrap_or(""), &info_hash);
    let target = base_dir.join(folder_name);
    {
        let _change = manager.bt.changes.lock().await;
        if let Some(task) = task_by_hash(manager, &info_hash).await {
            return Ok(task);
        }
    }
    let session = ensure_session(app, manager, base_dir.clone()).await?;
    // Read-only discovery can wait on the network. Only the final insertion
    // mutates the session, so it is safe to cancel discovery at the deadline.
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(90),
        session.add_torrent(
            AddTorrent::from_url(magnet.clone()),
            Some(AddTorrentOptions {
                list_only: true,
                output_folder: Some(target.to_string_lossy().into_owned()),
                force_tracker_interval: Some(TRACKER_REFRESH_INTERVAL),
                ..Default::default()
            }),
        ),
    )
    .await
    .map_err(|_| {
        AppError::Torrent("磁力解析超时（90 秒），未获取到元数据，请重试或使用种子文件".into())
    })?
    .map_err(|error| AppError::Torrent(format!("磁力解析失败：{error}")))?;
    let librqbit::AddTorrentResponse::ListOnly(resolved) = result else {
        return Err(AppError::Torrent("磁力解析没有返回元数据".into()));
    };
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        peers = resolved.seen_peers.len(),
        "磁力元数据已获取"
    );
    let target = {
        let _change = manager.bt.changes.lock().await;
        if let Some(task) = task_by_hash(manager, &info_hash).await {
            return Ok(task);
        }
        prepare_bt_folder(manager, target, &info_hash).await?
    };
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(resolved.torrent_bytes),
            Some(AddTorrentOptions {
                initial_peers: Some(resolved.seen_peers),
                only_files: resolved.only_files,
                paused: true,
                overwrite: true,
                output_folder: Some(target.to_string_lossy().into_owned()),
                force_tracker_interval: Some(TRACKER_REFRESH_INTERVAL),
                ..Default::default()
            }),
        )
        .await
        .map_err(|error| format!("添加磁力链接失败：{error}"))?
        .into_handle()
        .ok_or("无法创建 BT 下载会话")?;

    let _change = manager.bt.changes.lock().await;
    if let Some(task) = task_by_hash(manager, &info_hash).await {
        return Ok(task);
    }
    Ok(register_task(
        app,
        manager,
        &session,
        handle,
        Some(magnet),
        target.to_string_lossy().into_owned(),
    )
    .await)
}

/// Fields that trigger a progress event/status rewrite in the BT tick loop.
type ProgressSig = (
    TaskStatus,
    u64,
    u64,
    u64,
    usize,
    usize,
    u64,
    u64,
    u32,
    usize,
    u64,
    u64,
    Option<(u64, u64)>,
    Option<String>,
);

#[derive(Default)]
struct StallWatch {
    idle: Option<Instant>,
    disconnected: Option<Instant>,
    last_retry: Option<Instant>,
}

impl StallWatch {
    fn idle_seconds(&self, now: Instant) -> u64 {
        self.idle.map_or(0, |at| now.duration_since(at).as_secs())
    }

    fn sample(&mut self, now: Instant, status: TaskStatus, peers: usize, received: bool) -> bool {
        if status != TaskStatus::Downloading || received {
            self.idle = None;
            self.disconnected = None;
            return false;
        }
        self.idle.get_or_insert(now);
        if peers != 0 {
            self.disconnected = None;
            return false;
        }
        let since = *self.disconnected.get_or_insert(now);
        if now.duration_since(since).as_secs() < 120
            || self
                .last_retry
                .is_some_and(|at| now.duration_since(at).as_secs() < 300)
        {
            return false;
        }
        self.last_retry = Some(now);
        true
    }
}

/// Bounded automatic recovery for transient librqbit errors, so one bad
/// tracker/check event does not pin the task to Failed forever.
#[derive(Default)]
struct ErrorRecovery {
    retries: u8,
    next_attempt: Option<Instant>,
}

impl ErrorRecovery {
    const MAX_RETRIES: u8 = 3;
    const BASE_COOLDOWN: Duration = Duration::from_secs(5);

    /// Returns true when a re-check / unpause should be attempted now.
    fn note_error(&mut self, now: Instant) -> bool {
        if self.retries >= Self::MAX_RETRIES {
            return false;
        }
        let due = *self.next_attempt.get_or_insert(now + Self::BASE_COOLDOWN);
        if now < due {
            return false;
        }
        self.retries += 1;
        self.next_attempt = Some(now + Self::BASE_COOLDOWN * (1u32 << (self.retries - 1)));
        true
    }

    fn note_healthy(&mut self) {
        self.retries = 0;
        self.next_attempt = None;
    }
}

/// Only stop restored *incomplete* torrents; a restored completed torrent must
/// continue seeding. Non-restored callers keep their explicit pause semantics.
async fn pause_background(
    session: &Session,
    handle: &std::sync::Arc<librqbit::ManagedTorrent>,
    restored: bool,
) -> anyhow::Result<librqbit::TorrentStats> {
    let stats = handle.stats();
    // Pause restored incomplete torrents and explicit pauses of finished ones,
    // but let restored completed torrents keep seeding.
    if (restored ^ stats.finished) && stats.live.is_some() {
        session.pause(handle).await?;
        return Ok(handle.stats());
    }
    Ok(stats)
}

async fn register_task(
    app: &SharedEventSink,
    manager: &Manager,
    session: &std::sync::Arc<Session>,
    handle: std::sync::Arc<librqbit::ManagedTorrent>,
    source: Option<String>,
    destination: String,
) -> DownloadTask {
    let id = Uuid::new_v4().to_string();
    let info_hash = handle.info_hash().as_string();
    let restored = source.is_none();
    let mut meter = PeerMeter::default();
    meter.stats = BtStats {
        restored,
        info_hash: info_hash.clone(),
        ..Default::default()
    };
    let task = DownloadTask {
        id: id.clone(),
        url: source.unwrap_or_else(|| format!("bt:{info_hash}")),
        file_name: handle.name().unwrap_or(info_hash),
        destination,
        downloaded: 0,
        total: handle.stats().total_bytes,
        speed: 0,
        eta_seconds: None,
        peers_connected: 0,
        peers_seen: 0,
        bt: Some(meter.stats.clone()),
        status: TaskStatus::Checking,
        error: None,
        created_at: unix_now_millis(),
    };
    let cancellation = CancellationToken::new();
    let transfer = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    manager.tasks.tasks.write().await.insert(
        id.clone(),
        ManagedTask {
            info: task.clone(),
            order: manager.scheduler.next_order(),
            transfer: transfer.clone(),
            engine: TaskEngine::Bt {
                handle: handle.clone(),
                cancellation: cancellation.clone(),
            },
            connections: 0,
        },
    );
    cancel_pending_shutdown(manager);
    manager
        .bt
        .torrents
        .write()
        .await
        .insert(id.clone(), handle.clone());

    let manager = manager.clone();
    let app = app.clone();
    let session = session.clone();
    tokio::spawn(async move {
        let mut last_fetched: Option<(u64, Instant)> = None;
        let mut smoothed_speed = 0;
        // Restored completed torrents keep seeding instead of being paused.
        let mut pause_on_restore = restored && !handle.stats().finished;
        let mut next_sample = Instant::now();
        let mut next_diag = Instant::now();
        let mut next_emit = Instant::now();
        let mut last_sig: Option<ProgressSig> = None;
        let mut watch = StallWatch::default();
        let mut recovery = ErrorRecovery::default();
        while !cancellation.is_cancelled() {
            // Per-task transfer serializes this loop with pause/delete/dispatch
            // for the same torrent, without blocking any other task.
            let _guard = transfer.lock().await;
            if cancellation.is_cancelled() {
                break;
            }
            let previous = {
                let _change = manager.bt.changes.lock().await;
                match manager.tasks.tasks.read().await.get(&id) {
                    Some(task) => task.info.status,
                    None => break,
                }
            };
            let mut pause_error = None;
            let stats = pause_background(&session, &handle, pause_on_restore)
                .await
                .unwrap_or_else(|err| {
                    tracing::warn!(task_id = %id, %err, "停止 BT 后台传输失败");
                    pause_error = Some(format!("停止后台传输失败：{err}"));
                    handle.stats()
                });
            if stats.live.is_none()
                && !matches!(stats.state, librqbit::TorrentStatsState::Initializing)
            {
                pause_on_restore = false;
            }
            let now = Instant::now();
            let live = stats.live.as_ref();
            let engine_speed = live
                .map(|live| (live.download_speed.mbps * 1024.0 * 1024.0) as u64)
                .unwrap_or(0);
            let fetched = live.map(|live| live.snapshot.fetched_bytes).unwrap_or(0);
            let measured_speed = if live.is_some() {
                let measured = last_fetched
                    .map(|(previous, sampled_at)| {
                        let elapsed = now.duration_since(sampled_at).as_secs_f64();
                        if elapsed > 0.0 {
                            (fetched.saturating_sub(previous) as f64 / elapsed) as u64
                        } else {
                            0
                        }
                    })
                    .unwrap_or(0);
                last_fetched = Some((fetched, now));
                measured
            } else {
                last_fetched = None;
                smoothed_speed = 0;
                0
            };
            smoothed_speed = smooth_speed(smoothed_speed, measured_speed.max(engine_speed));
            let initializing = matches!(stats.state, librqbit::TorrentStatsState::Initializing);
            let speed = if initializing { 0 } else { smoothed_speed };
            let (peers_connected, peers_seen) = stats
                .live
                .as_ref()
                .map(|live| {
                    let peers = &live.snapshot.peer_stats;
                    (peers.live, peers.seen)
                })
                .unwrap_or_default();
            if now >= next_sample || live.is_none() {
                meter.sample(&handle);
                next_sample = now + Duration::from_secs(1);
            }
            meter.stats.upload_speed = live.map_or(0, |l| (l.upload_speed.mbps * 1048576.0) as u64);
            let mut status = if stats.finished && stats.live.is_none() {
                TaskStatus::Completed
            } else if initializing {
                TaskStatus::Checking
            } else if (previous == TaskStatus::Queued
                || (previous == TaskStatus::Checking && !restored && handle.is_paused()))
                && stats.error.is_none()
            {
                TaskStatus::Queued
            } else if stats.error.is_some() {
                TaskStatus::Failed
            } else if handle.is_paused() {
                TaskStatus::Paused
            } else {
                TaskStatus::Downloading
            };
            if watch.sample(
                now,
                status,
                peers_connected,
                measured_speed > 0 || stats.finished,
            ) {
                if let Err(e) = session.pause(&handle).await {
                    pause_error = Some(format!("刷新连接失败：{e}"));
                } else if let Err(e) = session.unpause(&handle).await {
                    status = TaskStatus::Failed;
                    pause_error = Some(format!("重新连接失败：{e}"));
                } else {
                    meter.stats.reconnects += 1;
                    last_fetched = None;
                    smoothed_speed = 0;
                    tracing::info!(task_id = %id, "BT 无连接，已重新发起节点发现");
                }
            }
            if status == TaskStatus::Failed
                && !stats.finished
                && !initializing
                && (!handle.is_paused() || previous == TaskStatus::Failed)
            {
                if recovery.note_error(now) {
                    match session.unpause(&handle).await {
                        Ok(()) => {
                            status = TaskStatus::Checking;
                            pause_error = None;
                            recovery.note_healthy();
                            meter.stats.reconnects += 1;
                            tracing::info!(task_id = %id, "BT 瞬时错误，已自动重新校验并恢复");
                        }
                        Err(err) => {
                            let message = err.to_string();
                            if message.contains("already live") {
                                status = TaskStatus::Downloading;
                                pause_error = None;
                                recovery.note_healthy();
                            } else {
                                pause_error = Some(format!("自动恢复失败：{message}"));
                            }
                        }
                    }
                }
            } else if stats.error.is_none()
                && !initializing
                && (measured_speed > 0 || stats.finished)
            {
                recovery.note_healthy();
            }
            meter.stats.idle_seconds = watch.idle_seconds(now);
            // Short commit: `changes` protects state transitions only, never
            // session I/O or progress events. Unchanged cycles skip rewriting.
            let (should_emit, sig) = {
                let _change = manager.bt.changes.lock().await;
                let mut tasks = manager.tasks.tasks.write().await;
                let Some(task) = tasks.get_mut(&id) else {
                    break;
                };
                if task.info.peers_connected != peers_connected {
                    task.info.peers_connected = peers_connected;
                }
                if task.info.peers_seen != peers_seen {
                    task.info.peers_seen = peers_seen;
                }
                if status != TaskStatus::Failed || previous != TaskStatus::Failed {
                    task.info.error = pause_error.or_else(|| stats.error.clone());
                }
                let sig = (
                    status,
                    stats.progress_bytes,
                    stats.total_bytes,
                    speed,
                    peers_connected,
                    peers_seen,
                    meter.stats.upload_speed,
                    meter.stats.idle_seconds,
                    meter.stats.reconnects,
                    meter.stats.active,
                    meter.stats.joined,
                    meter.stats.left,
                    meter.stats.timeouts,
                    task.info.error.clone(),
                );
                let should_emit = !matches!(
                    last_sig.as_ref(),
                    Some(last)
                        if last.0 == sig.0
                            && last.1 == sig.1
                            && last.2 == sig.2
                            && last.3 == sig.3
                            && last.4 == sig.4
                            && last.5 == sig.5
                            && last.6 == sig.6
                            && last.7 == sig.7
                            && last.8 == sig.8
                            && last.9 == sig.9
                            && last.10 == sig.10
                            && last.11 == sig.11
                            && last.12 == sig.12
                            && last.13 == sig.13
                ) || now >= next_emit
                    || status != previous;
                task.info.bt = Some(meter.stats.clone());
                (should_emit, sig)
            };
            if should_emit {
                last_sig = Some(sig);
                next_emit = now + Duration::from_secs(2);
                lifecycle::update_progress(
                    &app,
                    &manager,
                    &id,
                    stats.progress_bytes,
                    stats.total_bytes,
                    speed,
                    status,
                )
                .await;
            }
            // Periodic per-task diagnosis: the log must answer "no peers" vs
            // "peers but no speed" without reproducing the user's swarm.
            if !handle.is_paused() && !initializing && now >= next_diag {
                next_diag = now + Duration::from_secs(30);
                tracing::info!(
                    task_id = %id,
                    peers_connected,
                    peers_seen,
                    speed_kib = speed / 1024,
                    downloaded = stats.progress_bytes,
                    total = stats.total_bytes,
                    "bt_status"
                );
            }
            drop(_guard);
            if status != previous
                && (status == TaskStatus::Queued
                    || matches!(previous, TaskStatus::Downloading | TaskStatus::Checking))
            {
                crate::tasks::scheduler::dispatch(&app, &manager).await;
            }
            if status == TaskStatus::Completed {
                break;
            }
            tokio::select! {
                _ = cancellation.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    });
    task
}

async fn load_limit(manager: &Manager) -> AppResult<u32> {
    let mut saved = manager.bt.upload_kib.lock().await;
    if let Some(limit) = *saved {
        return Ok(limit);
    }
    let value = match fs::read_to_string(config_dir()?.join("upload-kib")).await {
        Ok(text) => text.trim().parse().map_err(|_| "上传限速配置无效")?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
        Err(err) => return Err(AppError::Config(format!("读取上传限速失败：{err}"))),
    };
    upload_bps(value)?;
    *saved = Some(value);
    Ok(value)
}

pub async fn get_bt_upload_limit(manager: &Manager) -> AppResult<u32> {
    load_limit(manager).await
}

pub async fn set_bt_upload_limit(manager: &Manager, kib: u32) -> AppResult<()> {
    let bps = upload_bps(kib)?;
    // Disk writes happen outside `changes`.
    let dir = config_dir()?;
    fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
    let temp = dir.join(format!("upload-{}.tmp", Uuid::new_v4()));
    fs::write(&temp, kib.to_string())
        .await
        .map_err(|e| e.to_string())?;
    fs::rename(temp, dir.join("upload-kib"))
        .await
        .map_err(|e| format!("保存上传限速失败：{e}"))?;
    let _change = manager.bt.changes.lock().await;
    *manager.bt.upload_kib.lock().await = Some(kib);
    if let Some(session) = manager.bt.session.lock().await.as_ref() {
        session.ratelimits.set_upload_bps(bps);
    }
    Ok(())
}

pub(crate) async fn restore_if_present(app: &SharedEventSink, manager: &Manager) -> AppResult<()> {
    let dir = config_dir()?;
    if fs::try_exists(dir.join("session/session.json"))
        .await
        .map_err(|e| e.to_string())?
    {
        ensure_session(app, manager, dirs::download_dir().unwrap_or(dir)).await?;
    }
    Ok(())
}

/// Create the BT session once. `bt.creating` serializes initialization while
/// `bt.session` is held only for short clone/store operations.
async fn ensure_session(
    app: &SharedEventSink,
    manager: &Manager,
    target: PathBuf,
) -> AppResult<std::sync::Arc<Session>> {
    if let Some(session) = manager.bt.session.lock().await.as_ref() {
        return Ok(session.clone());
    }
    let _creating = manager.bt.creating.lock().await;
    if let Some(session) = manager.bt.session.lock().await.as_ref() {
        return Ok(session.clone());
    }
    let dir = config_dir()?;
    fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("无法创建应用配置目录：{e}"))?;
    let mut options = bt_options(&dir, load_limit(manager).await?)?;
    options.ratelimits.download_bps = manager.scheduler.download_bps();
    let session = Session::new_with_opts(target, options)
        .await
        .map_err(|error| format!("初始化 BT 网络失败：{error}"))?;
    manager.scheduler.attach(&session);
    // Publish the session before registering restored tasks so their tick loops
    // can obtain it immediately.
    *manager.bt.session.lock().await = Some(session.clone());
    for item in Api::new(session.clone(), None).api_torrent_list().torrents {
        if let Some(handle) = item.id.and_then(|id| session.get(id.into())) {
            register_task(app, manager, &session, handle, None, item.output_folder).await;
        }
    }
    Ok(session)
}

fn smooth_speed(previous: u64, current: u64) -> u64 {
    match (previous, current) {
        (0, current) => current,
        (previous, 0) => previous.saturating_mul(3) / 4,
        (previous, current) => ((previous as f64 * 0.65) + (current as f64 * 0.35)).round() as u64,
    }
}

async fn remove_torrent_from_manager(manager: &Manager, info_hash: &str) {
    let ids = {
        let torrents = manager.bt.torrents.read().await;
        torrents
            .iter()
            .filter(|(_, handle)| handle.info_hash().as_string() == info_hash)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>()
    };
    if ids.is_empty() {
        return;
    }
    let mut torrents = manager.bt.torrents.write().await;
    let mut tasks = manager.tasks.tasks.write().await;
    for id in ids {
        torrents.remove(&id);
        if let Some(task) = tasks.remove(&id) {
            task.engine.cancellation().cancel();
        }
    }
}

fn paths_match(existing: &str, requested: &Path) -> bool {
    let existing = Path::new(existing);
    match (existing.canonicalize(), requested.canonicalize()) {
        (Ok(existing), Ok(requested)) => existing == requested,
        _ => {
            #[cfg(target_os = "windows")]
            {
                existing
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&requested.to_string_lossy())
            }
            #[cfg(not(target_os = "windows"))]
            {
                existing == requested
            }
        }
    }
}

fn safe_folder_name(name: &str, info_hash: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_control()
                || matches!(
                    character,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                )
            {
                '_'
            } else {
                character
            }
        })
        .collect();
    let sanitized = sanitized.trim().trim_matches(['.', ' ']);
    if sanitized.is_empty() {
        format!("torrent-{}", &info_hash[..info_hash.len().min(8)])
    } else {
        sanitized.chars().take(120).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{safe_folder_name, smooth_speed};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn perf_stalled_magnet_does_not_block_task_controls() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let tracker = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            librqbit::SessionOptions {
                disable_dht: true,
                ..Default::default()
            },
        )
        .await?;
        *manager.bt.session.lock().await = Some(session.clone());
        let link = format!(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=http://{}/announce",
            tracker.local_addr()?
        );
        let dest = dir.path().to_string_lossy().into_owned();
        let record = crate::tasks::HttpTaskRecord {
            id: "other".into(),
            url: "http://localhost/other".into(),
            file_name: "other".into(),
            destination: dest.clone(),
            total: 32,
            status: TaskStatus::Paused,
            connections: 1,
            validator: None,
        };
        crate::engines::http::restore_task(&app, &manager, &record).await;
        manager
            .shutdown
            .scheduled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let add = create_magnet_download(&app, &manager, link, Some(dest));
        tokio::pin!(add);
        let _socket = tokio::select! {
            r = tokio::time::timeout(Duration::from_secs(3), tracker.accept()) => r??,
            r = &mut add => anyhow::bail!("unexpected early result: {:?}",r.err()),
        };
        let was_scheduled = manager
            .shutdown
            .scheduled
            .load(std::sync::atomic::Ordering::Relaxed);
        let start = Instant::now();
        let control = tokio::time::timeout(
            Duration::from_millis(250),
            lifecycle::pause_download(&manager, "missing"),
        )
        .await;
        eprintln!("control during magnet: {:?}", start.elapsed());
        assert!(control?.is_err());
        tokio::time::timeout(
            Duration::from_millis(500),
            lifecycle::delete_download(&manager, "other"),
        )
        .await??;
        assert!(!manager.tasks.tasks.read().await.contains_key("other"));
        assert!(
            !was_scheduled,
            "magnet did not cancel pending shutdown before discovery"
        );
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_duplicate_hash_does_not_start_a_second_discovery() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let tracker = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            librqbit::SessionOptions {
                disable_dht: true,
                ..Default::default()
            },
        )
        .await?;
        *manager.bt.session.lock().await = Some(session.clone());
        let dest = Some(dir.path().to_string_lossy().into_owned());
        let link = format!(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=http://{}/announce",
            tracker.local_addr()?
        );
        let first = create_magnet_download(&app, &manager, link.clone(), dest.clone());
        tokio::pin!(first);
        let _socket = tokio::select! {
            r = tokio::time::timeout(Duration::from_secs(3), tracker.accept()) => r??,
            _ = &mut first => anyhow::bail!("first request did not start"),
        };
        let second = create_magnet_download(&app, &manager, format!("{link}&dn=alias"), dest);
        tokio::select! {
            r = tokio::time::timeout(Duration::from_secs(2), tracker.accept()) => {r??; anyhow::bail!("duplicate hash started a second tracker request");},
            r = second => assert!(matches!(r, Err(AppError::InvalidInput(_)))),
        }
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_limits_discovery_and_releases_slots_on_cancel() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let tracker = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            librqbit::SessionOptions {
                disable_dht: true,
                ..Default::default()
            },
        )
        .await?;
        *manager.bt.session.lock().await = Some(session.clone());
        let mut jobs = Vec::new();
        let mut sockets = Vec::new();
        for i in 1..=5 {
            let manager = manager.clone();
            let app = app.clone();
            let dest = dir.path().to_string_lossy().into_owned();
            let link = format!(
                "magnet:?xt=urn:btih:{i:040x}&tr=http://{}/announce",
                tracker.local_addr()?
            );
            jobs.push(tokio::spawn(async move {
                create_magnet_download(&app, &manager, link, Some(dest)).await
            }));
            if i <= 4 {
                sockets
                    .push(tokio::time::timeout(Duration::from_secs(3), tracker.accept()).await??);
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(350), tracker.accept())
                .await
                .is_err(),
            "fifth magnet opened a connection before any slot was free"
        );
        // Free one known active slot: the queued request must proceed immediately.
        let first = jobs.remove(0);
        first.abort();
        assert!(matches!(first.await, Err(e) if e.is_cancelled()));
        sockets.push(tokio::time::timeout(Duration::from_secs(3), tracker.accept()).await??);
        for job in &jobs {
            job.abort();
        }
        for job in jobs {
            assert!(matches!(job.await, Err(e) if e.is_cancelled()));
        }
        assert!(manager.bt.resolving.try_write().is_ok());
        let retry = create_magnet_download(
            &app,
            &manager,
            format!(
                "magnet:?xt=urn:btih:{:040x}&tr=http://{}/announce",
                1,
                tracker.local_addr()?
            ),
            Some(dir.path().to_string_lossy().into_owned()),
        );
        tokio::select! {
            r = tokio::time::timeout(Duration::from_secs(3), tracker.accept()) => {r??;},
            _ = retry => anyhow::bail!("retry failed to discover peers"),
        }
        session.stop().await;
        Ok(())
    }

    // A loopback tracker advertises one peer once. The download must reuse it
    // after metadata discovery even though no second announce is answered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn perf_magnet_reuses_discovered_peer_for_transfer() -> anyhow::Result<()> {
        use super::*;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("sample.bin");
        let data = vec![7u8; 4 * 1024 * 1024];
        fs::write(&source, &data).await?;
        let torrent = librqbit::create_torrent(
            &source,
            librqbit::CreateTorrentOptions {
                name: None,
                piece_length: Some(65536),
            },
        )
        .await?;
        let bytes = torrent.as_bytes()?;
        let info = librqbit::torrent_from_bytes_ext::<&[u8]>(&bytes)?
            .info_bytes
            .to_vec();
        let tracker = TcpListener::bind("127.0.0.1:0").await?;
        let peer = TcpListener::bind("127.0.0.1:0").await?;
        let link = format!(
            "magnet:?xt=urn:btih:{}&tr=http://{}/announce",
            torrent.info_hash().as_string(),
            tracker.local_addr()?
        );
        let mut opts = bt_options(dir.path(), 0).map_err(anyhow::Error::msg)?;
        opts.disable_dht = true;
        opts.enable_upnp_port_forwarding = false;
        opts.listen_port_range = None;
        opts.trackers.clear();
        let session = Session::new_with_opts(dir.path().join("client"), opts).await?;
        *manager.bt.session.lock().await = Some(session.clone());
        let seed = tokio::spawn(async move {
            let (mut http, _) = tracker.accept().await?;
            let mut request = [0; 4096];
            anyhow::ensure!(http.read(&mut request).await? > 0);
            let mut body =
                b"d8:completei1e10:incompletei0e8:intervali600e5:peers6:\x7f\x00\x00\x01".to_vec();
            body.extend(peer.local_addr()?.port().to_be_bytes());
            body.push(b'e');
            http.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
            http.write_all(&body).await?;
            drop((http, tracker));
            for discovery in [true, false] {
                let (mut socket, _) = peer.accept().await?;
                socket.set_nodelay(true)?;
                let mut handshake = [0; 68];
                socket.read_exact(&mut handshake).await?;
                handshake[48..].fill(42);
                socket.write_all(&handshake).await?;
                if discovery {
                    let hello = format!(
                        "\x14\x00d1:md11:ut_metadatai3ee13:metadata_sizei{}ee",
                        info.len()
                    );
                    socket.write_u32(hello.len() as u32).await?;
                    socket.write_all(hello.as_bytes()).await?;
                } else {
                    socket.write_u32(9).await?;
                    socket.write_u8(5).await?;
                    socket.write_all(&[255; 8]).await?;
                    socket.write_all(&[0, 0, 0, 1, 1]).await?;
                }
                let mut sent = 0;
                while let Ok(len) = socket.read_u32().await {
                    anyhow::ensure!(len < 65536);
                    let mut msg = vec![0; len as usize];
                    socket.read_exact(&mut msg).await?;
                    if discovery && msg.starts_with(&[20, 3]) {
                        let head = format!(
                            "\x14\x03d8:msg_typei1e5:piecei0e10:total_sizei{}ee",
                            info.len()
                        );
                        socket.write_u32((head.len() + info.len()) as u32).await?;
                        socket.write_all(head.as_bytes()).await?;
                        socket.write_all(&info).await?;
                    } else if msg.first() == Some(&6) && !discovery {
                        let len = u32::from_be_bytes(msg[9..13].try_into()?);
                        anyhow::ensure!(len <= 16384);
                        socket.write_u32(9 + len).await?;
                        msg[0] = 7;
                        socket.write_all(&msg[..9]).await?;
                        socket.write_all(&vec![7; len as usize]).await?;
                        sent += len;
                        if sent == 4 * 1024 * 1024 {
                            break;
                        }
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        });
        let start = Instant::now();
        let task = tokio::time::timeout(
            Duration::from_secs(8),
            create_magnet_download(
                &app,
                &manager,
                link,
                Some(dir.path().to_string_lossy().into_owned()),
            ),
        )
        .await??;
        let metadata = start.elapsed();
        assert!(task.created_at > 0, "new BT task must record creation time");
        let handle = manager.bt.torrents.read().await[&task.id].clone();
        tokio::time::timeout(Duration::from_secs(12), handle.wait_until_completed()).await??;
        eprintln!(
            "magnet: {metadata:?}, 4 MiB verified: {:?}",
            start.elapsed()
        );
        tokio::time::timeout(Duration::from_secs(3), seed).await???;
        assert_eq!(
            fs::read(Path::new(&task.destination).join("sample.bin")).await?,
            data
        );
        manager.tasks.tasks.read().await[&task.id]
            .engine
            .cancellation()
            .cancel();
        session.stop().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_same_name_torrents_never_write_to_one_folder() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            librqbit::SessionOptions {
                disable_dht: true,
                ..Default::default()
            },
        )
        .await?;
        *manager.bt.session.lock().await = Some(session.clone());
        let mut paths = Vec::new();
        for i in [1, 2] {
            let source = dir.path().join("sample.bin");
            fs::write(&source, vec![i; 32768]).await?;
            let torrent = librqbit::create_torrent(
                &source,
                librqbit::CreateTorrentOptions {
                    name: None,
                    piece_length: Some(16384),
                },
            )
            .await?;
            let path = dir.path().join(format!("{i}.torrent"));
            fs::write(&path, torrent.as_bytes()?).await?;
            paths.push(path.to_string_lossy().into_owned());
        }
        let dest = Some(dir.path().join("out").to_string_lossy().into_owned());
        let (a, b) = tokio::join!(
            create_torrent_download(&app, &manager, paths[0].clone(), dest.clone(), None),
            create_torrent_download(&app, &manager, paths[1].clone(), dest, None)
        );
        let (a, b) = (a?, b?);
        for task in [&a, &b] {
            let again = create_torrent_download(
                &app,
                &manager,
                task.url.clone(),
                Some(dir.path().join("out").to_string_lossy().into_owned()),
                None,
            )
            .await?;
            assert_eq!(again.id, task.id);
        }
        for task in manager.tasks.tasks.read().await.values() {
            task.engine.cancellation().cancel();
        }
        session.stop().await;
        assert_ne!(a.id, b.id);
        assert_ne!(
            a.destination, b.destination,
            "distinct torrents share output"
        );
        Ok(())
    }

    /// Build a two-file torrent from a directory so file selection can be
    /// exercised end to end. Returns the .torrent path and the two names.
    async fn multi_file_torrent(dir: &std::path::Path) -> anyhow::Result<(String, [String; 2])> {
        let root = dir.join("pack");
        tokio::fs::create_dir_all(&root).await?;
        let names = ["alpha.bin", "beta.bin"];
        for (i, name) in names.iter().enumerate() {
            tokio::fs::write(root.join(name), vec![b'a' + i as u8; 32768]).await?;
        }
        let torrent = librqbit::create_torrent(
            &root,
            librqbit::CreateTorrentOptions {
                name: Some("pack"),
                piece_length: Some(16384),
            },
        )
        .await?;
        let path = dir.join("pack.torrent");
        tokio::fs::write(&path, torrent.as_bytes()?).await?;
        Ok((
            path.to_string_lossy().into_owned(),
            [names[0].into(), names[1].into()],
        ))
    }

    #[tokio::test]
    async fn torrent_file_selection_downloads_only_chosen_files() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            librqbit::SessionOptions {
                disable_dht: true,
                ..Default::default()
            },
        )
        .await?;
        *manager.bt.session.lock().await = Some(session.clone());
        let (path, names) = multi_file_torrent(dir.path()).await?;
        let dest = Some(dir.path().join("out").to_string_lossy().into_owned());
        // The user ticks only the second file.
        let task =
            create_torrent_download(&app, &manager, path.clone(), dest.clone(), Some(vec![1]))
                .await?;
        let selected = match &manager.tasks.tasks.read().await[&task.id].engine {
            TaskEngine::Bt { handle, .. } => handle.only_files(),
            TaskEngine::Http { .. } => unreachable!(),
        };
        assert_eq!(selected.as_deref(), Some(&[1][..]));
        // librqbit creates every file as a placeholder; selection only decides
        // which pieces are fetched. The placeholder must be empty, not filled.
        let output = std::path::Path::new(&task.destination);
        assert!(output.join(&names[1]).exists(), "selected file missing");
        let skipped = output.join(&names[0]);
        assert!(
            !skipped.exists() || tokio::fs::metadata(&skipped).await?.len() == 0,
            "deselected file must not receive data"
        );
        for task in manager.tasks.tasks.read().await.values() {
            task.engine.cancellation().cancel();
        }
        // Empty selections and out-of-range indices are rejected before they
        // reach the session.
        session.stop().await;
        let session = Session::new_with_opts(
            dir.path().join("fresh"),
            librqbit::SessionOptions {
                disable_dht: true,
                ..Default::default()
            },
        )
        .await?;
        *manager.bt.session.lock().await = Some(session.clone());
        for bad in [vec![], vec![2], vec![0, 9]] {
            assert!(
                matches!(
                    create_torrent_download(&app, &manager, path.clone(), dest.clone(), Some(bad),)
                        .await,
                    Err(AppError::InvalidInput(_))
                ),
                "invalid selection must be rejected"
            );
        }
        session.stop().await;
        Ok(())
    }

    #[test]
    fn sanitizes_cross_platform_folder_names() {
        assert_eq!(
            safe_folder_name("movie: part/one?.mkv", "1234567890"),
            "movie_ part_one_.mkv"
        );
    }

    #[test]
    fn falls_back_when_name_has_no_usable_characters() {
        assert_eq!(safe_folder_name("... ", "1234567890"), "torrent-12345678");
    }

    #[test]
    fn retry_check_keeps_its_slot_until_the_engine_stops() {
        use super::*;
        assert!(crate::tasks::scheduler::occupies_slot(
            TaskStatus::Checking,
            true
        ));
        assert!(!crate::tasks::scheduler::occupies_slot(
            TaskStatus::Checking,
            false
        ));
        assert!(!crate::tasks::scheduler::occupies_slot(
            TaskStatus::Paused,
            true
        ));
    }

    #[test]
    fn recovery_requires_continuous_disconnection_and_respects_cooldown() {
        use super::*;
        let mut watch = StallWatch::default();
        let t = Instant::now();
        let at = |s| t + Duration::from_secs(s);
        assert!(!watch.sample(at(0), TaskStatus::Downloading, 0, false));
        assert!(!watch.sample(at(119), TaskStatus::Paused, 0, false));
        assert!(!watch.sample(at(120), TaskStatus::Downloading, 0, false));
        assert!(watch.sample(at(240), TaskStatus::Downloading, 0, false));
        assert!(!watch.sample(at(361), TaskStatus::Downloading, 0, false));
        assert!(!watch.sample(at(600), TaskStatus::Downloading, 1, false));
        assert!(!watch.sample(at(601), TaskStatus::Downloading, 0, true));
        assert_eq!(watch.idle_seconds(at(601)), 0);
    }

    #[test]
    fn transient_bt_errors_retry_a_limited_number_of_times() {
        use super::*;
        let mut recovery = ErrorRecovery::default();
        let t = Instant::now();
        let at = |s| t + Duration::from_secs(s);
        assert!(!recovery.note_error(at(0)));
        assert!(!recovery.note_error(at(4)));
        assert!(recovery.note_error(at(5)));
        assert!(!recovery.note_error(at(6)));
        assert!(recovery.note_error(at(10)));
        assert!(recovery.note_error(at(20)));
        assert!(!recovery.note_error(at(40)), "retry budget is finite");
        recovery.note_healthy();
        assert!(!recovery.note_error(at(41)));
        assert!(recovery.note_error(at(46)), "health resets budget");
    }

    #[test]
    fn smooths_measured_download_speed() {
        assert_eq!(smooth_speed(0, 10_000), 10_000);
        assert_eq!(smooth_speed(10_000, 20_000), 13_500);
        assert_eq!(smooth_speed(10_000, 0), 7_500);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restores_and_stops_background_transfers() -> anyhow::Result<()> {
        use librqbit::{
            create_torrent, AddTorrent, AddTorrentOptions, CreateTorrentOptions, Session,
        };
        use std::time::Duration;
        let dir = tempfile::tempdir()?;
        let config = || {
            let mut opts = crate::system::bt_options(dir.path(), 512).unwrap();
            opts.disable_dht = true;
            opts.enable_upnp_port_forwarding = false;
            opts.listen_port_range = None;
            opts.trackers.clear();
            opts
        };
        let source = dir.path().join("sample.bin");
        tokio::fs::write(&source, vec![1u8; 32768]).await?;
        let torrent = create_torrent(
            &source,
            CreateTorrentOptions {
                name: None,
                piece_length: Some(16384),
            },
        )
        .await?;
        let data = dir.path().join("data");
        let session = Session::new_with_opts(data.clone(), config()).await?;
        let add = || AddTorrent::from_bytes(torrent.as_bytes().unwrap());
        let h = session
            .add_torrent(add(), None)
            .await?
            .into_handle()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), h.wait_until_initialized()).await??;
        assert!(!h.stats().finished);
        let same = session
            .add_torrent(add(), None)
            .await?
            .into_handle()
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&h, &same));
        assert_eq!(session.with_torrents(|it| it.count()), 1);
        session.stop().await;
        drop((session, h, same));
        let session = Session::new_with_opts(data, config()).await?;
        let restored = session
            .get(torrent.info_hash().into())
            .expect("restored torrent");
        tokio::time::timeout(Duration::from_secs(10), restored.wait_until_initialized()).await??;
        super::pause_background(&session, &restored, true).await?;
        assert!(restored.is_paused());
        session.unpause(&restored).await?;
        super::pause_background(&session, &restored, false).await?;
        assert!(restored.live().is_some());
        session.delete(restored.id().into(), false).await?;
        let full = session
            .add_torrent(
                add(),
                Some(AddTorrentOptions {
                    output_folder: Some(dir.path().to_string_lossy().into_owned()),
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await?
            .into_handle()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), full.wait_until_initialized()).await??;
        assert!(full.stats().finished);
        // A restored completed torrent keeps seeding.
        super::pause_background(&session, &full, true).await?;
        assert!(full.live().is_some());
        super::pause_background(&session, &full, false).await?;
        assert!(full.is_paused() && full.stats().finished);
        session.stop().await;
        Ok(())
    }
}
