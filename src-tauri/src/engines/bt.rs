use crate::{
    app_state::Manager,
    bt_metrics::{upload_bps, BtStats, PeerMeter},
    error::{AppError, AppResult},
    system::{bt_options, cancel_pending_shutdown, config_dir, TRACKER_REFRESH_INTERVAL},
    tasks::{
        lifecycle, DownloadTask, ManagedTask, TaskEngine, TaskStatus, TorrentFileInfo,
        TorrentMetadata,
    },
};
use lava_torrent::torrent::v1::Torrent;
use librqbit::api::TorrentIdOrHash;
use librqbit::{AddTorrent, AddTorrentOptions, Api, Session};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tauri::AppHandle;
use tokio::fs;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(crate) fn parse_torrent(path: String) -> AppResult<TorrentMetadata> {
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

pub(crate) async fn create_torrent_download(
    app: &AppHandle,
    manager: &Manager,
    path: String,
    destination: Option<String>,
) -> AppResult<DownloadTask> {
    let meta = parse_torrent(path.clone())?;
    let base_dir = destination
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .or_else(dirs::download_dir)
        .ok_or("无法确定下载目录")?;
    let folder_name = safe_folder_name(&meta.name, &meta.info_hash);
    let target = base_dir.join(folder_name);
    fs::create_dir_all(&target)
        .await
        .map_err(|error| format!("无法创建种子下载文件夹：{error}"))?;
    let _change = manager.bt.changes.lock().await;
    let session = get_or_create_session(app, manager, target.clone()).await?;
    let torrent_id = TorrentIdOrHash::try_from(meta.info_hash.as_str())
        .map_err(|error| format!("种子哈希无效：{error}"))?;
    if let Some(existing) = session.get(torrent_id) {
        let details = Api::new(session.clone(), None)
            .api_torrent_details(torrent_id)
            .map_err(|error| format!("读取已有 BT 任务失败：{error}"))?;
        if !paths_match(&details.output_folder, &target) {
            session
                .delete(torrent_id, false)
                .await
                .map_err(|error| format!("切换种子下载目录失败：{error}"))?;
            remove_torrent_from_manager(manager, meta.info_hash.as_str()).await;
        } else {
            let tasks = manager.tasks.tasks.read().await;
            if let Some((id, _)) = tasks.iter().find(|(_, task)| match &task.engine {
                TaskEngine::Bt { handle, .. } => std::sync::Arc::ptr_eq(handle, &existing),
                TaskEngine::Http { .. } => false,
            }) {
                return manager
                    .tasks
                    .tasks
                    .read()
                    .await
                    .get(id)
                    .map(|task| task.info.clone())
                    .ok_or_else(|| AppError::NotFound("种子任务状态不同步".into()));
            }
        }
    }
    let bytes = fs::read(&path).await.map_err(|error| error.to_string())?;
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(bytes),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(target.to_string_lossy().into_owned()),
                force_tracker_interval: Some(TRACKER_REFRESH_INTERVAL),
                ..Default::default()
            }),
        )
        .await
        .map_err(|error| AppError::Torrent(format!("启动 BT 下载失败：{error}")))?
        .into_handle()
        .ok_or("无法创建 BT 下载会话")?;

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

/// Add a magnet link. librqbit resolves metadata from DHT/trackers before
/// returning, so the handle has a name and total by the time we register it.
pub(crate) async fn create_magnet_download(
    app: &AppHandle,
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
    let folder_name = safe_folder_name(parsed.name.as_deref().unwrap_or(""), &info_hash);
    let target = base_dir.join(folder_name);
    fs::create_dir_all(&target)
        .await
        .map_err(|error| format!("无法创建种子下载文件夹：{error}"))?;

    let _change = manager.bt.changes.lock().await;
    let session = get_or_create_session(app, manager, target.clone()).await?;
    let torrent_id = TorrentIdOrHash::try_from(info_hash.as_str())
        .map_err(|error| format!("种子哈希无效：{error}"))?;
    if let Some(existing) = session.get(torrent_id) {
        let tasks = manager.tasks.tasks.read().await;
        if let Some((id, _)) = tasks.iter().find(|(_, task)| match &task.engine {
            TaskEngine::Bt { handle, .. } => std::sync::Arc::ptr_eq(handle, &existing),
            TaskEngine::Http { .. } => false,
        }) {
            return tasks
                .get(id)
                .map(|task| task.info.clone())
                .ok_or_else(|| AppError::NotFound("种子任务状态不同步".into()));
        }
    }

    let handle = session
        .add_torrent(
            AddTorrent::from_url(magnet.clone()),
            Some(AddTorrentOptions {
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

async fn pause_background(
    session: &Session,
    handle: &std::sync::Arc<librqbit::ManagedTorrent>,
    restored: bool,
) -> anyhow::Result<librqbit::TorrentStats> {
    let stats = handle.stats();
    if (restored || stats.finished) && stats.live.is_some() {
        session.pause(handle).await?;
        return Ok(handle.stats());
    }
    Ok(stats)
}

async fn register_task(
    app: &AppHandle,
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
    };
    let cancellation = CancellationToken::new();
    manager.tasks.tasks.write().await.insert(
        id.clone(),
        ManagedTask {
            info: task.clone(),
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
    tauri::async_runtime::spawn(async move {
        let mut last_fetched: Option<(u64, Instant)> = None;
        let mut smoothed_speed = 0;
        let mut pause_on_restore = restored;
        let mut next_sample = Instant::now();
        while !cancellation.is_cancelled() {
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
            if let Some(task) = manager.tasks.tasks.write().await.get_mut(&id) {
                task.info.peers_connected = peers_connected;
                task.info.peers_seen = peers_seen;
                task.info.bt = Some(meter.stats.clone());
                task.info.error = pause_error.or_else(|| stats.error.clone());
            } else {
                break;
            }
            let status = if stats.finished && stats.live.is_none() {
                TaskStatus::Completed
            } else if stats.error.is_some() {
                TaskStatus::Failed
            } else if initializing {
                TaskStatus::Checking
            } else if handle.is_paused() {
                TaskStatus::Paused
            } else {
                TaskStatus::Downloading
            };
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

pub(crate) async fn get_bt_upload_limit(manager: &Manager) -> AppResult<u32> {
    load_limit(manager).await
}

pub(crate) async fn set_bt_upload_limit(manager: &Manager, kib: u32) -> AppResult<()> {
    let bps = upload_bps(kib)?;
    let _change = manager.bt.changes.lock().await;
    let dir = config_dir()?;
    fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
    let temp = dir.join(format!("upload-{}.tmp", Uuid::new_v4()));
    fs::write(&temp, kib.to_string())
        .await
        .map_err(|e| e.to_string())?;
    fs::rename(temp, dir.join("upload-kib"))
        .await
        .map_err(|e| format!("保存上传限速失败：{e}"))?;
    *manager.bt.upload_kib.lock().await = Some(kib);
    if let Some(session) = manager.bt.session.lock().await.as_ref() {
        session.ratelimits.set_upload_bps(bps);
    }
    Ok(())
}

pub(crate) async fn restore_if_present(app: &AppHandle, manager: &Manager) -> AppResult<()> {
    let _change = manager.bt.changes.lock().await;
    let dir = config_dir()?;
    if fs::try_exists(dir.join("session/session.json"))
        .await
        .map_err(|e| e.to_string())?
    {
        get_or_create_session(app, manager, dirs::download_dir().unwrap_or(dir)).await?;
    }
    Ok(())
}

async fn get_or_create_session(
    app: &AppHandle,
    manager: &Manager,
    target: PathBuf,
) -> AppResult<std::sync::Arc<Session>> {
    let mut current = manager.bt.session.lock().await;
    if let Some(session) = current.as_ref() {
        return Ok(session.clone());
    }
    let dir = config_dir()?;
    fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("无法创建应用配置目录：{e}"))?;
    let options = bt_options(&dir, load_limit(manager).await?)?;
    let session = Session::new_with_opts(target, options)
        .await
        .map_err(|error| format!("初始化 BT 网络失败：{error}"))?;
    for item in Api::new(session.clone(), None).api_torrent_list().torrents {
        if let Some(handle) = item.id.and_then(|id| session.get(id.into())) {
            register_task(app, manager, &session, handle, None, item.output_folder).await;
        }
    }
    *current = Some(session.clone());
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
        super::pause_background(&session, &full, false).await?;
        assert!(full.is_paused() && full.stats().finished);
        session.stop().await;
        Ok(())
    }
}
