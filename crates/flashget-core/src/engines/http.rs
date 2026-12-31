use crate::{
    app_state::Manager,
    error::{AppError, AppResult},
    events::{AppEvent, SharedEventSink},
    system::cancel_pending_shutdown,
    tasks::{
        lifecycle, DownloadTask, HttpTaskRecord, ManagedTask, TargetProbe, TaskEngine, TaskStatus,
    },
};
use futures_util::StreamExt;
use reqwest::header::{
    CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncReadExt, AsyncWriteExt, BufWriter},
};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

const MAX_HTTP_CONNECTIONS: usize = 32;
const MIN_BYTES_PER_CONNECTION: u64 = 2 * 1024 * 1024;
const SEGMENTS_PER_CONNECTION: usize = 8;
const HTTP_WRITE_BUFFER_SIZE: usize = 1024 * 1024;
const MERGE_BUFFER_SIZE: usize = 4 * 1024 * 1024;
const MAX_PART_RETRIES: usize = 3;
/// A file that changes more often than this mid-download is not a stable
/// target; give up rather than loop forever.
const MAX_FILE_CHANGE_RESTARTS: u8 = 3;
const MAX_RANGE_RESTARTS: u8 = 3;
const MERGE_TEMP_MARKER: &str = ".flashget-merge.";

struct PreparedDownload {
    created: Instant,
    url: String,
    target_dir: PathBuf,
    file_name: String,
    total: u64,
    exists: bool,
    validator: Option<String>,
}

struct RemoteProbe {
    file_name: String,
    total: u64,
    validator: Option<String>,
}

#[derive(Default)]
pub(crate) struct HttpSession {
    client: std::sync::OnceLock<reqwest::Client>,
    creating: tokio::sync::Mutex<()>,
    probes: tokio::sync::Mutex<std::collections::HashMap<String, PreparedDownload>>,
}

impl HttpSession {
    fn client(&self) -> AppResult<reqwest::Client> {
        if let Some(client) = self.client.get() {
            return Ok(client.clone());
        }
        let client = http_client()?;
        Ok(self.client.get_or_init(|| client).clone())
    }
}

const PROBE_TTL: Duration = Duration::from_secs(120);

/// Keep the server-selected name and size together across the conflict dialog.
pub async fn probe_target(
    manager: &Manager,
    url: String,
    destination: Option<String>,
) -> AppResult<TargetProbe> {
    let parsed =
        Url::parse(&url).map_err(|_| AppError::InvalidInput("下载链接格式不正确".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::InvalidInput(
            "第一版仅支持 HTTP 和 HTTPS 链接".into(),
        ));
    }
    let client = manager.http.client()?;
    let remote = fetch_remote_probe(&client, &parsed).await?;
    let file_name = remote.file_name;
    let total = remote.total;
    let validator = remote.validator;
    let target_dir = destination
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .or_else(dirs::download_dir)
        .ok_or("无法确定系统下载目录，请手动填写保存目录")?;
    validate_name(&file_name)?;
    let target = target_dir.join(&file_name);
    let exists = fs::try_exists(&target)
        .await
        .map_err(|e| AppError::caused("无法检查同名文件", e))?;
    let suggested_name = if exists {
        suggest_unique_name(&target_dir, &file_name)
    } else {
        file_name.clone()
    };
    let probe_id = Uuid::new_v4().to_string();
    let mut probes = manager.http.probes.lock().await;
    probes.retain(|_, p| p.created.elapsed() < PROBE_TTL);
    if probes.len() >= 64 {
        if let Some(oldest) = probes
            .iter()
            .min_by_key(|(_, p)| p.created)
            .map(|(id, _)| id.clone())
        {
            probes.remove(&oldest);
        }
    }
    probes.insert(
        probe_id.clone(),
        PreparedDownload {
            created: Instant::now(),
            url,
            target_dir,
            file_name: file_name.clone(),
            total,
            exists,
            validator,
        },
    );
    Ok(TargetProbe {
        probe_id,
        file_name,
        exists,
        suggested_name,
    })
}

async fn fetch_remote_probe(client: &reqwest::Client, url: &Url) -> AppResult<RemoteProbe> {
    let url_name = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .filter(|part| !part.is_empty())
        .unwrap_or("download.bin")
        .to_owned();
    let head = client
        .head(url.clone())
        .send()
        .await
        .map_err(|error| AppError::caused(friendly_error(&error), error))?;
    let head_supported = head.status().is_success();
    if !head_supported
        && !matches!(
            head.status(),
            reqwest::StatusCode::METHOD_NOT_ALLOWED | reqwest::StatusCode::NOT_IMPLEMENTED
        )
    {
        return Err(AppError::Network(format!("服务器返回 {}", head.status())));
    }
    let head_name = head
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .and_then(file_name_from_disposition);
    let head_length = content_length(head.headers());
    if head_supported {
        if let Some(total) = head_length {
            return Ok(RemoteProbe {
                file_name: head_name.unwrap_or(url_name),
                total,
                validator: response_validator(head.headers()),
            });
        }
    }

    // HEAD is unavailable, or the origin uses chunked framing and omitted
    // Content-Length. A one-byte range probe discovers the representation
    // length without downloading the body.
    let response = client
        .get(url.clone())
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|error| AppError::caused(friendly_error(&error), error))?;
    let total = match response.status() {
        reqwest::StatusCode::PARTIAL_CONTENT => parse_content_range(
            response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| AppError::Network("Range 探测响应缺少有效 Content-Range".into()))?,
        )
        .and_then(|range| range.total)
        .ok_or_else(|| AppError::Network("Range 探测响应缺少有效 Content-Range".into()))?,
        reqwest::StatusCode::RANGE_NOT_SATISFIABLE => parse_unsatisfied_range_total(
            response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| AppError::Network("空文件探测响应缺少有效 Content-Range".into()))?,
        )
        .ok_or_else(|| AppError::Network("空文件探测响应缺少有效 Content-Range".into()))?,
        reqwest::StatusCode::OK => content_length(response.headers())
            .ok_or_else(|| AppError::Network("服务器没有提供文件大小".into()))?,
        status => return Err(AppError::Network(format!("服务器返回 {}", status))),
    };
    let file_name = head_name
        .or_else(|| {
            response
                .headers()
                .get(CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok())
                .and_then(file_name_from_disposition)
        })
        .unwrap_or(url_name);
    Ok(RemoteProbe {
        file_name,
        total,
        validator: response_validator(response.headers()),
    })
}

fn content_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

#[derive(Clone, Copy)]
struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn parse_unsatisfied_range_total(value: &str) -> Option<u64> {
    let (unit, range) = value.trim().split_once(' ')?;
    unit.eq_ignore_ascii_case("bytes")
        .then(|| range.strip_prefix("*/"))
        .flatten()
        .and_then(|total| total.trim().parse().ok())
}

fn parse_content_range(value: &str) -> Option<ContentRange> {
    let (unit, range) = value.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (bounds, total) = range.split_once('/')?;
    let total = if total == "*" {
        None
    } else {
        Some(total.trim().parse().ok()?)
    };
    let (start, end) = bounds.split_once('-')?;
    let start = start.trim().parse().ok()?;
    let end = end.trim().parse().ok()?;
    (start <= end).then_some(ContentRange { start, end, total })
}

pub(crate) fn validate_name(name: &str) -> AppResult<()> {
    if name.trim().is_empty()
        || name.contains(['/', '\\', ':', '\0'])
        || matches!(name.trim(), "." | "..")
    {
        return Err(AppError::InvalidInput("下载文件名无效".into()));
    }
    Ok(())
}

fn suggest_unique_name(dir: &Path, file_name: &str) -> String {
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = path.extension().and_then(|s| s.to_str());
    for i in 2..1000 {
        let candidate = match ext {
            Some(ext) => format!("{stem} ({i}).{ext}"),
            None => format!("{stem} ({i})"),
        };
        if !dir.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{stem} ({})", Uuid::new_v4().simple())
}

pub async fn create_download(
    app: &SharedEventSink,
    manager: &Manager,
    probe_id: String,
    connections: usize,
    file_name_override: Option<String>,
) -> AppResult<DownloadTask> {
    let PreparedDownload {
        url,
        target_dir,
        file_name,
        total,
        exists,
        validator,
        ..
    } = manager
        .http
        .probes
        .lock()
        .await
        .remove(&probe_id)
        .filter(|probe| probe.created.elapsed() < PROBE_TTL)
        .ok_or_else(|| AppError::InvalidInput("下载信息已过期，请重新添加链接".into()))?;
    let overwrite = exists && file_name_override.is_none();
    let file_name = file_name_override.unwrap_or(file_name);
    validate_name(&file_name)?;
    // A pending transfer has part files but no final file yet. Serialize the
    // target check and insertion, never the HEAD or actual transfer.
    let creating = manager.http.creating.lock().await;
    let target = target_dir.join(&file_name);
    let in_use = manager.tasks.tasks.read().await.values().any(|task| {
        let info = &task.info;
        info.bt.is_none()
            && info.status != TaskStatus::Completed
            && crate::tasks::store::same_target(
                &Path::new(&info.destination).join(&info.file_name),
                &target,
            )
    });
    if in_use {
        return Err(AppError::InvalidInput(format!(
            "已有任务在使用文件名 {file_name}，请改用其他目录或文件名"
        )));
    }
    if !overwrite
        && fs::try_exists(&target)
            .await
            .map_err(|e| AppError::caused("无法检查同名文件", e))?
    {
        return Err(AppError::InvalidInput(
            "目标文件已存在，请重新选择文件名".into(),
        ));
    }
    fs::create_dir_all(&target_dir)
        .await
        .map_err(|error| format!("无法创建保存目录：{error}"))?;

    let id = Uuid::new_v4().to_string();
    let task = DownloadTask {
        id: id.clone(),
        url,
        file_name,
        destination: target_dir.to_string_lossy().into_owned(),
        downloaded: 0,
        total,
        speed: 0,
        eta_seconds: None,
        peers_connected: 0,
        peers_seen: 0,
        bt: None,
        status: TaskStatus::Queued,
        error: None,
        created_at: crate::tasks::unix_now_millis(),
    };
    let cancellation = CancellationToken::new();
    manager.tasks.tasks.write().await.insert(
        id.clone(),
        ManagedTask {
            info: task.clone(),
            order: manager.scheduler.next_order(),
            transfer: Default::default(),
            engine: TaskEngine::Http {
                cancellation: cancellation.clone(),
                validator,
            },
            connections: effective_connections(total, connections),
        },
    );
    drop(creating);
    cancel_pending_shutdown(manager);
    lifecycle::persist_http(manager).await;
    crate::tasks::scheduler::dispatch(app, manager).await;
    Ok(manager
        .tasks
        .tasks
        .read()
        .await
        .get(&id)
        .map_or(task, |t| t.info.clone()))
}

/// Rebuild an HTTP task from its persisted record. Part-file lengths restore
/// progress; only tasks that were still active resume transferring.
pub(crate) async fn restore_task(
    _app: &SharedEventSink,
    manager: &Manager,
    record: &HttpTaskRecord,
) {
    let target = Path::new(&record.destination).join(&record.file_name);
    let segments = if record.total == 0 {
        0
    } else {
        segment_count(record.total, record.connections)
    };
    // Successful merges remove all part files. Never rescan them for history.
    let downloaded = if record.status == TaskStatus::Completed {
        record.total
    } else {
        count_parts(&target, segments).await.min(record.total)
    };
    let resumed = record.status.is_active();
    let status = if resumed {
        TaskStatus::Queued
    } else {
        record.status
    };
    let task = DownloadTask {
        id: record.id.clone(),
        url: record.url.clone(),
        file_name: record.file_name.clone(),
        destination: record.destination.clone(),
        downloaded,
        total: record.total,
        speed: 0,
        eta_seconds: None,
        peers_connected: 0,
        peers_seen: 0,
        bt: None,
        status,
        error: None,
        created_at: 0,
    };
    let cancellation = CancellationToken::new();
    manager.tasks.tasks.write().await.insert(
        record.id.clone(),
        ManagedTask {
            info: task,
            order: manager.scheduler.next_order(),
            transfer: Default::default(),
            engine: TaskEngine::Http {
                cancellation,
                validator: record.validator.clone(),
            },
            connections: record.connections,
        },
    );
    // The restore coordinator admits transfers only after all records are loaded.
}

pub(crate) fn spawn_download(
    app: &SharedEventSink,
    manager: &Manager,
    id: &str,
    cancellation: CancellationToken,
) {
    let app = app.clone();
    let manager = manager.clone();
    let id = id.to_owned();
    tokio::spawn(async move {
        let transfer = match manager.tasks.tasks.read().await.get(&id) {
            Some(task) => task.transfer.clone(),
            None => return,
        };
        let guard = transfer.lock().await;
        if cancellation.is_cancelled() {
            return;
        }
        let merge = match run_download(&app, &manager, &id, &cancellation).await {
            Ok(merge) => merge,
            Err(error) => {
                if cancellation.is_cancelled() {
                    return;
                }
                mark_download_failed(&app, &manager, &id, &error).await;
                drop(guard);
                crate::tasks::scheduler::dispatch(&app, &manager).await;
                return;
            }
        };
        // Pause/delete must not wait for a potentially large merge. The merge
        // observes the same cancellation token and removes its temporary file.
        drop(guard);
        let result = async {
            let Some(merge) = merge else {
                return Ok(());
            };
            if cancellation.is_cancelled() {
                return Ok(());
            }
            merge_parts(&merge.target, merge.segments, merge.total, &cancellation).await?;
            lifecycle::update_progress(
                &app,
                &manager,
                &id,
                merge.total,
                merge.total,
                0,
                TaskStatus::Completed,
            )
            .await;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            if !cancellation.is_cancelled() {
                tracing::warn!(task_id = %id, %error, "HTTP 下载失败");
                mark_download_failed(&app, &manager, &id, &error).await;
            }
        }
        crate::tasks::scheduler::dispatch(&app, &manager).await;
    });
}

async fn mark_download_failed(
    app: &SharedEventSink,
    manager: &Manager,
    id: &str,
    error: &AppError,
) {
    let payload = {
        let mut tasks = manager.tasks.tasks.write().await;
        tasks.get_mut(id).map(|task| {
            task.info.status = TaskStatus::Failed;
            task.info.speed = 0;
            task.info.eta_seconds = None;
            task.info.error = Some(error.to_string());
            task.info.clone()
        })
    };
    if let Some(payload) = payload {
        app.emit(AppEvent::download_progress(payload));
    }
    lifecycle::persist_http(manager).await;
}

struct MergeJob {
    target: PathBuf,
    segments: usize,
    total: u64,
}

async fn run_download(
    app: &SharedEventSink,
    manager: &Manager,
    id: &str,
    cancellation: &CancellationToken,
) -> AppResult<Option<MergeJob>> {
    let (url, target, mut total, mut connections, mut validator) = {
        let tasks = manager.tasks.tasks.read().await;
        let task = tasks.get(id).ok_or("找不到下载任务")?;
        let validator = match &task.engine {
            TaskEngine::Http { validator, .. } => validator.clone(),
            TaskEngine::Bt { .. } => None,
        };
        (
            task.info.url.clone(),
            Path::new(&task.info.destination).join(&task.info.file_name),
            task.info.total,
            task.connections,
            validator,
        )
    };
    if total == 0 {
        return Ok(Some(MergeJob {
            target,
            segments: 0,
            total,
        }));
    }
    let mut segments = segment_count(total, connections);
    let mut segment_size = total.div_ceil(segments as u64);
    let client = manager.http.client()?;
    let downloaded_bytes = Arc::new(Transfer {
        bytes: AtomicU64::new(count_parts(&target, segments).await.min(total)),
        manager: manager.clone(),
    });
    let mut restarts = 0_u8;
    let mut range_restarts = 0_u8;
    loop {
        match transfer_segments(
            app,
            manager,
            id,
            &client,
            &url,
            &target,
            total,
            segments,
            segment_size,
            connections,
            validator.as_deref(),
            cancellation,
            downloaded_bytes.clone(),
        )
        .await
        {
            Ok(TransferOutcome::Done) => break,
            Ok(TransferOutcome::StaleParts(new_validator)) => {
                restarts += 1;
                if restarts > MAX_FILE_CHANGE_RESTARTS {
                    return Err("服务器上的文件在下载过程中反复变更，已停止下载".into());
                }
                // Keep the task's validator in sync so a pause/resume cycle
                // after this point still validates against the current file.
                validator = {
                    let mut tasks = manager.tasks.tasks.write().await;
                    match tasks.get_mut(id).and_then(|task| match &mut task.engine {
                        TaskEngine::Http { validator, .. } => Some(validator),
                        TaskEngine::Bt { .. } => None,
                    }) {
                        Some(slot) => {
                            *slot = new_validator;
                            slot.clone()
                        }
                        None => new_validator,
                    }
                };
                tracing::warn!(task_id = %id, "服务器文件已变更，丢弃旧分片重新下载");
                remove_parts(&target, segments).await?;
                downloaded_bytes.bytes.store(0, Ordering::Relaxed);
                lifecycle::update_progress(app, manager, id, 0, total, 0, TaskStatus::Downloading)
                    .await;
            }
            Ok(TransferOutcome::Reprobe(error)) => {
                range_restarts += 1;
                if range_restarts > MAX_RANGE_RESTARTS {
                    return Err(error);
                }
                let parsed = Url::parse(&url)
                    .map_err(|_| AppError::InvalidInput("下载链接格式不正确".into()))?;
                let remote = fetch_remote_probe(&client, &parsed).await?;
                remove_parts(&target, segments).await?;
                total = remote.total;
                validator = remote.validator;
                connections = effective_connections(total, connections);
                segments = if total == 0 {
                    0
                } else {
                    segment_count(total, connections)
                };
                segment_size = if segments == 0 {
                    0
                } else {
                    total.div_ceil(segments as u64)
                };
                downloaded_bytes.bytes.store(0, Ordering::Relaxed);
                {
                    let mut tasks = manager.tasks.tasks.write().await;
                    if let Some(task) = tasks.get_mut(id) {
                        task.info.total = total;
                        task.connections = connections;
                        if let TaskEngine::Http {
                            validator: slot, ..
                        } = &mut task.engine
                        {
                            *slot = validator.clone();
                        }
                    }
                }
                lifecycle::update_progress(app, manager, id, 0, total, 0, TaskStatus::Downloading)
                    .await;
                tracing::warn!(task_id = %id, total, "服务器范围变化，重新探测并重建分片");
                if total == 0 {
                    return Ok(Some(MergeJob {
                        target,
                        segments,
                        total,
                    }));
                }
            }
            Err(error) => return Err(error),
        }
    }
    if cancellation.is_cancelled() {
        return Ok(None);
    }
    Ok(Some(MergeJob {
        target,
        segments,
        total,
    }))
}

enum TransferOutcome {
    Done,
    /// A 416 means our cached size is stale. Re-probe and rebuild all parts.
    Reprobe(AppError),
    /// The server answered a ranged request with the full body, which is what
    /// RFC 9110 prescribes when `If-Range` does not match. Every part on disk
    /// belongs to an older revision of the file. Carries the validator the
    /// server just advertised, if any.
    StaleParts(Option<String>),
}

#[allow(clippy::too_many_arguments)]
async fn transfer_segments(
    app: &SharedEventSink,
    manager: &Manager,
    id: &str,
    client: &reqwest::Client,
    url: &str,
    target: &Path,
    total: u64,
    segments: usize,
    segment_size: u64,
    connections: usize,
    validator: Option<&str>,
    cancellation: &CancellationToken,
    downloaded_bytes: Arc<Transfer>,
) -> AppResult<TransferOutcome> {
    let next_segment = Arc::new(AtomicUsize::new(0));
    let revision = Arc::new(Revision {
        stale: std::sync::atomic::AtomicBool::new(false),
        reprobe: std::sync::atomic::AtomicBool::new(false),
        validator: std::sync::Mutex::new(validator.map(str::to_owned)),
    });
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..connections {
        workers.spawn(download_worker(
            client.clone(),
            url.to_owned(),
            target.to_owned(),
            total,
            segments,
            segment_size,
            next_segment.clone(),
            cancellation.clone(),
            downloaded_bytes.clone(),
            revision.clone(),
        ));
    }

    let mut last_bytes = downloaded_bytes.bytes.load(Ordering::Relaxed);
    let mut last_time = Instant::now();
    let period = Duration::from_millis(350);
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !workers.is_empty() {
        tokio::select! {
            _ = cancellation.cancelled() => {
                // Give workers a chance to flush their part buffers before dropping the set.
                while workers.join_next().await.is_some() {}
                return Ok(TransferOutcome::Done);
            }
            Some(result) = workers.join_next() => {
                if let Err(error) = result.map_err(|error| error.to_string())? {
                    if revision.reprobe.load(Ordering::Relaxed) {
                        while workers.join_next().await.is_some() {}
                        return Ok(TransferOutcome::Reprobe(error));
                    }
                    if revision.stale.load(Ordering::Relaxed) {
                        // Sibling workers are winding down for the same reason.
                        while workers.join_next().await.is_some() {}
                        return Ok(TransferOutcome::StaleParts(validator_snapshot(&revision)?));
                    }
                    return Err(error);
                }
            }
            _ = ticks.tick() => {
                let downloaded = downloaded_bytes.bytes.load(Ordering::Relaxed).min(total);
                let elapsed = last_time.elapsed().as_secs_f64();
                let speed = ((downloaded.saturating_sub(last_bytes)) as f64 / elapsed) as u64;
                last_bytes = downloaded;
                last_time = Instant::now();
                lifecycle::update_progress(app, manager, id, downloaded, total, speed, TaskStatus::Downloading).await;
            }
        }
    }
    if revision.stale.load(Ordering::Relaxed) {
        return Ok(TransferOutcome::StaleParts(validator_snapshot(&revision)?));
    }
    if cancellation.is_cancelled() {
        return Ok(TransferOutcome::Done);
    }
    Ok(TransferOutcome::Done)
}

struct Transfer {
    bytes: AtomicU64,
    manager: Manager,
}

/// Shared between the workers of one transfer: whether the server proved the
/// on-disk parts obsolete, and the validator the next request must send.
struct Revision {
    stale: std::sync::atomic::AtomicBool,
    reprobe: std::sync::atomic::AtomicBool,
    validator: std::sync::Mutex<Option<String>>,
}

fn validator_snapshot(revision: &Revision) -> AppResult<Option<String>> {
    revision
        .validator
        .lock()
        .map(|validator| validator.clone())
        .map_err(|_| AppError::Other("下载校验器状态锁已失效".into()))
}

fn replace_validator(revision: &Revision, validator: Option<String>) -> AppResult<()> {
    let mut slot = revision
        .validator
        .lock()
        .map_err(|_| AppError::Other("下载校验器状态锁已失效".into()))?;
    *slot = validator;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn download_worker(
    client: reqwest::Client,
    url: String,
    target: PathBuf,
    total: u64,
    segments: usize,
    segment_size: u64,
    next_segment: Arc<AtomicUsize>,
    cancellation: CancellationToken,
    downloaded_bytes: Arc<Transfer>,
    revision: Arc<Revision>,
) -> AppResult<()> {
    let stale = &revision.stale;
    loop {
        if cancellation.is_cancelled()
            || stale.load(Ordering::Relaxed)
            || revision.reprobe.load(Ordering::Relaxed)
        {
            return Ok(());
        }
        let index = next_segment.fetch_add(1, Ordering::Relaxed);
        if index >= segments {
            return Ok(());
        }
        let (start, end) = segment_bounds(total, segment_size, index);
        download_part(
            PartJob {
                client: &client,
                url: &url,
                path: &part_path(&target, index),
                total,
                start,
                end,
            },
            &cancellation,
            &downloaded_bytes,
            &revision,
        )
        .await?;
    }
}

/// Everything that identifies one byte range of one file. Grouped so the
/// retry wrapper and the single attempt share a signature. Cheap to copy:
/// every attempt in the retry loop needs its own.
#[derive(Clone, Copy)]
struct PartJob<'a> {
    client: &'a reqwest::Client,
    url: &'a str,
    path: &'a Path,
    total: u64,
    start: u64,
    end: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartErrorKind {
    Fatal,
    Retryable,
    Stale,
    Reprobe,
}

#[derive(Debug)]
struct PartError {
    kind: PartErrorKind,
    error: AppError,
}

impl PartError {
    fn new(kind: PartErrorKind, error: AppError) -> Self {
        Self { kind, error }
    }

    fn fatal(error: AppError) -> Self {
        Self::new(PartErrorKind::Fatal, error)
    }

    fn retryable(error: AppError) -> Self {
        Self::new(PartErrorKind::Retryable, error)
    }
}

async fn download_part(
    job: PartJob<'_>,
    cancellation: &CancellationToken,
    downloaded_bytes: &Transfer,
    revision: &Revision,
) -> AppResult<()> {
    let stale = &revision.stale;
    let mut last_error = None;
    for attempt in 0..=MAX_PART_RETRIES {
        match download_part_attempt(job, cancellation, downloaded_bytes, revision).await {
            Ok(()) => return Ok(()),
            Err(_) if cancellation.is_cancelled() => return Ok(()),
            Err(PartError { kind, error }) => {
                if stale.load(Ordering::Relaxed)
                    || revision.reprobe.load(Ordering::Relaxed)
                    || matches!(
                        kind,
                        PartErrorKind::Fatal | PartErrorKind::Stale | PartErrorKind::Reprobe
                    )
                {
                    return Err(error);
                }
                last_error = Some(error);
                if attempt < MAX_PART_RETRIES {
                    tokio::select! {
                        _ = cancellation.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(Duration::from_millis(250 * (1 << attempt))) => (),
                    }
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "分片下载失败".into()))
}

async fn download_part_attempt(
    job: PartJob<'_>,
    cancellation: &CancellationToken,
    downloaded_bytes: &Transfer,
    revision: &Revision,
) -> Result<(), PartError> {
    let PartJob {
        client,
        url,
        path,
        total,
        start,
        end,
    } = job;
    let validator = validator_snapshot(revision).map_err(PartError::fatal)?;
    let stale = &revision.stale;
    let existing = match fs::metadata(path).await {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => {
            return Err(PartError::fatal(AppError::caused(
                "无法检查分片文件",
                error,
            )))
        }
    };
    let segment_len = end - start + 1;
    if existing > segment_len {
        let _ = fs::remove_file(path).await;
        return Err(PartError::fatal(AppError::Io(format!(
            "分片长度异常：期望最多 {segment_len} 字节，实际 {existing} 字节"
        ))));
    }
    if existing == segment_len {
        return Ok(());
    }
    let request_start = start + existing;
    let mut request = client
        .get(url)
        .header(RANGE, format!("bytes={}-{}", request_start, end));
    let had_validator = validator.is_some();
    if let Some(validator) = validator.as_deref() {
        request = request.header(IF_RANGE, validator);
    }
    let response = tokio::select! {
        _ = cancellation.cancelled() => return Ok(()),
        result = request.send() => result.map_err(|error| PartError::retryable(AppError::caused(friendly_error(&error), error)))?,
    };
    let status = response.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        revision.reprobe.store(true, Ordering::Relaxed);
        return Err(PartError::new(
            PartErrorKind::Reprobe,
            AppError::Network("服务器拒绝请求的文件范围，需要重新探测".into()),
        ));
    }
    if status == reqwest::StatusCode::OK && had_validator {
        // RFC 9110 §14.4: a failed If-Range returns the full representation.
        // Adopt (or clear) the validator before rebuilding every part.
        replace_validator(revision, response_validator(response.headers()))
            .map_err(PartError::fatal)?;
        stale.store(true, Ordering::Relaxed);
        return Err(PartError::new(
            PartErrorKind::Stale,
            AppError::Network("服务器文件已变更".into()),
        ));
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(classify_status_error(status));
    }
    let range = parse_content_range(
        response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                PartError::fatal(AppError::Network("206 响应缺少 Content-Range".into()))
            })?,
    )
    .ok_or_else(|| PartError::fatal(AppError::Network("206 响应的 Content-Range 无效".into())))?;
    if range.start != request_start || range.end > end || range.total != Some(total) {
        return Err(PartError::fatal(AppError::Network(format!(
            "服务器返回的文件范围与请求不一致：请求 {request_start}-{end}/{total}，响应 {}-{}/{}",
            range.start,
            range.end,
            range
                .total
                .map_or("*".to_owned(), |value| value.to_string())
        ))));
    }
    let expected_len = range.end - request_start + 1;
    if content_length(response.headers()).is_some_and(|length| length != expected_len) {
        return Err(PartError::fatal(AppError::Network(format!(
            "206 响应长度与 Content-Range 不一致：期望 {expected_len} 字节"
        ))));
    }
    replace_validator(revision, response_validator(response.headers()))
        .map_err(PartError::fatal)?;

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .map_err(|error| PartError::fatal(io_write_error("无法写入临时文件", error)))?;
    let mut file = BufWriter::with_capacity(HTTP_WRITE_BUFFER_SIZE, file);
    let mut stream = response.bytes_stream();
    let mut written = 0u64;
    while written < expected_len {
        let next = tokio::select! {
            _ = cancellation.cancelled() => {
                file.flush()
                    .await
                    .map_err(|error| PartError::fatal(io_write_error("无法刷新下载数据", error)))?;
                return Ok(());
            },
            next = stream.next() => next
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                file.flush().await.map_err(|flush_error| {
                    PartError::fatal(io_write_error("无法刷新下载数据", flush_error))
                })?;
                return Err(PartError::retryable(AppError::caused(
                    friendly_error(&error),
                    error,
                )));
            }
        };
        let allowed = (expected_len - written).min(chunk.len() as u64) as usize;
        let chunk = chunk.slice(..allowed);
        if !crate::tasks::scheduler::consume(&downloaded_bytes.manager, chunk.len(), cancellation)
            .await
            .map_err(PartError::fatal)?
        {
            file.flush()
                .await
                .map_err(|error| PartError::fatal(io_write_error("无法刷新下载数据", error)))?;
            return Ok(());
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| PartError::fatal(io_write_error("写入文件失败", error)))?;
        written += chunk.len() as u64;
        downloaded_bytes
            .bytes
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    file.flush()
        .await
        .map_err(|error| PartError::fatal(io_write_error("无法刷新下载数据", error)))?;
    drop(file);
    let actual = fs::metadata(path)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if actual != segment_len {
        let _ = fs::remove_file(path).await;
        return Err(PartError::fatal(AppError::Io(format!(
            "分片接收不完整：期望 {segment_len} 字节，实际 {actual} 字节"
        ))));
    }
    Ok(())
}

fn classify_status_error(status: reqwest::StatusCode) -> PartError {
    let retryable = status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
    let message = if status.is_client_error() {
        format!("服务器拒绝下载请求：{status}")
    } else if retryable {
        format!("服务器暂时无法完成下载：{status}")
    } else {
        format!("服务器不支持多连接分片下载（Range）：{status}")
    };
    PartError::new(
        if retryable {
            PartErrorKind::Retryable
        } else {
            PartErrorKind::Fatal
        },
        AppError::Network(message),
    )
}

fn io_write_error(context: &str, error: std::io::Error) -> AppError {
    if error.kind() == std::io::ErrorKind::StorageFull {
        AppError::Io(format!("{context}：磁盘空间不足"))
    } else {
        AppError::caused(context, error)
    }
}

async fn merge_parts(
    target: &Path,
    count: usize,
    total: u64,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    let temp_target = merge_temp_path(target);
    let result = merge_parts_inner(target, &temp_target, count, total, cancellation).await;
    if let Err(error) = result {
        if let Err(cleanup_error) = fs::remove_file(&temp_target).await {
            if cleanup_error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %temp_target.display(), %cleanup_error, "清理合并临时文件失败");
            }
        }
        return Err(error);
    }
    for index in 0..count {
        let part = part_path(target, index);
        if let Err(error) = fs::remove_file(&part).await {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %part.display(), %error, "清理分片临时文件失败");
            }
        }
    }
    Ok(())
}

fn merge_temp_path(target: &Path) -> PathBuf {
    let mut name = target
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("download"))
        .to_os_string();
    name.push(format!(
        "{MERGE_TEMP_MARKER}{}.tmp",
        Uuid::new_v4().simple()
    ));
    target.with_file_name(name)
}

async fn merge_parts_inner(
    target: &Path,
    temp_target: &Path,
    count: usize,
    total: u64,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    let segment_size = if count == 0 {
        0
    } else {
        total.div_ceil(count as u64)
    };
    // Validate every segment before creating output. Equal total length alone
    // cannot detect two wrong-length parts whose sizes happen to cancel out.
    for index in 0..count {
        let (start, end) = segment_bounds(total, segment_size, index);
        let expected = end - start + 1;
        let actual = fs::metadata(part_path(target, index))
            .await
            .map_err(|error| AppError::caused("无法校验分片文件", error))?
            .len();
        if actual != expected {
            return Err(AppError::Io(format!(
                "分片 {index} 长度校验失败：期望 {expected} 字节，实际 {actual} 字节"
            )));
        }
    }
    if cancellation.is_cancelled() {
        return Err("下载已取消".into());
    }
    let output = File::create(temp_target)
        .await
        .map_err(|error| io_write_error("无法创建目标文件", error))?;
    let mut output = BufWriter::with_capacity(MERGE_BUFFER_SIZE, output);
    let mut written = 0_u64;
    let mut buffer = vec![0_u8; MERGE_BUFFER_SIZE];
    for index in 0..count {
        let (start, end) = segment_bounds(total, segment_size, index);
        let expected = end - start + 1;
        let mut input = File::open(part_path(target, index))
            .await
            .map_err(|error| AppError::caused("无法读取分片文件", error))?
            .take(expected);
        let mut part_written = 0_u64;
        loop {
            if cancellation.is_cancelled() {
                return Err("下载已取消".into());
            }
            let size = tokio::select! {
                _ = cancellation.cancelled() => return Err("下载已取消".into()),
                result = input.read(&mut buffer) => result.map_err(|error| AppError::caused("读取分片失败", error))?,
            };
            if size == 0 {
                break;
            }
            tokio::select! {
                _ = cancellation.cancelled() => return Err("下载已取消".into()),
                result = output.write_all(&buffer[..size]) => result.map_err(|error| io_write_error("写入目标文件失败", error))?,
            }
            part_written += size as u64;
            written += size as u64;
        }
        if part_written != expected {
            return Err(AppError::Io(format!(
                "分片 {index} 合并不完整：期望 {expected} 字节，实际 {part_written} 字节"
            )));
        }
    }
    if cancellation.is_cancelled() {
        return Err("下载已取消".into());
    }
    output
        .flush()
        .await
        .map_err(|error| io_write_error("无法刷新目标文件", error))?;
    drop(output);
    if written != total {
        return Err(AppError::Io(format!(
            "文件合并校验失败：期望 {total} 字节，实际 {written} 字节"
        )));
    }
    fs::rename(temp_target, target)
        .await
        .map_err(|error| io_write_error("无法保存目标文件", error))?;
    Ok(())
}

async fn count_parts(target: &Path, count: usize) -> u64 {
    let mut total = 0;
    for index in 0..count {
        total += fs::metadata(part_path(target, index))
            .await
            .map(|meta| meta.len())
            .unwrap_or(0);
    }
    total
}

async fn remove_parts(target: &Path, count: usize) -> AppResult<()> {
    for index in 0..count {
        match fs::remove_file(part_path(target, index)).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(AppError::caused("无法清理过期的分片文件", error));
            }
        }
    }
    Ok(())
}

/// Remove all HTTP sidecar files belonging to one task. Callers invoke this
/// after cancelling the task and waiting for its transfer to stop.
pub(crate) async fn cleanup_task_files(destination: &str, file_name: &str) -> AppResult<()> {
    validate_name(file_name)?;
    let directory = Path::new(destination);
    let part_prefix = format!("{file_name}.flashget-v2.part.");
    let merge_prefix = format!("{file_name}{MERGE_TEMP_MARKER}");
    let mut entries = match fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(AppError::caused("无法读取下载目录", error)),
    };
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| AppError::caused("无法读取下载目录", error))?
    {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&part_prefix) || name.starts_with(&merge_prefix) {
            match fs::remove_file(entry.path()).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(AppError::caused("无法清理下载临时文件", error)),
            }
        }
    }
    // Clean up the pre-unique-suffix merge file left by older builds, but
    // never remove the target itself when its extension is already .flashget.
    let target = directory.join(file_name);
    let legacy_temp = target.with_extension("flashget");
    if legacy_temp != target {
        match fs::remove_file(legacy_temp).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(AppError::caused("无法清理旧版合并临时文件", error)),
        }
    }
    Ok(())
}

/// Pick the strongest validator the server offered for `If-Range`. ETag wins
/// because `Last-Modified` only has one-second resolution and some origins
/// serve a 200 for a date validator they do not recognise.
fn response_validator(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .and_then(strong_etag)
        .or_else(|| {
            headers
                .get(LAST_MODIFIED)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        })
}

fn strong_etag(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.starts_with("W/") && value.starts_with('"') && value.ends_with('"'))
        .then(|| value.to_owned())
}

fn http_client() -> AppResult<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("FlashGet/0.1")
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .http1_only()
        .pool_max_idle_per_host(MAX_HTTP_CONNECTIONS)
        .build()
        .map_err(|error| AppError::caused("无法初始化 HTTP 客户端", error))
}

fn effective_connections(total: u64, requested: usize) -> usize {
    let useful = total
        .div_ceil(MIN_BYTES_PER_CONNECTION)
        .clamp(1, MAX_HTTP_CONNECTIONS as u64) as usize;
    requested.clamp(1, MAX_HTTP_CONNECTIONS).min(useful)
}

fn segment_count(total: u64, workers: usize) -> usize {
    let useful = total
        .div_ceil(MIN_BYTES_PER_CONNECTION)
        .min(usize::MAX as u64) as usize;
    workers
        .saturating_mul(SEGMENTS_PER_CONNECTION)
        .min(useful)
        .max(workers)
}

fn segment_bounds(total: u64, segment_size: u64, index: usize) -> (u64, u64) {
    let start = index as u64 * segment_size;
    let end = ((index as u64 + 1) * segment_size - 1).min(total - 1);
    (start, end)
}

fn part_path(target: &Path, index: usize) -> PathBuf {
    PathBuf::from(format!(
        "{}.flashget-v2.part.{index}",
        target.to_string_lossy()
    ))
}

fn file_name_from_disposition(value: &str) -> Option<String> {
    value.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        key.eq_ignore_ascii_case("filename")
            .then(|| value.trim_matches('"').to_string())
    })
}

fn friendly_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "连接服务器超时".into()
    } else if error.is_connect() {
        "无法连接下载服务器".into()
    } else {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        effective_connections, merge_parts, part_path, segment_count, DownloadTask, Manager,
        Revision, Transfer,
    };
    use std::time::Duration;
    use std::{
        path::Path,
        sync::{
            atomic::{AtomicU64, AtomicUsize, Ordering},
            Arc,
        },
    };
    use tokio::{fs, io::AsyncWriteExt};

    #[tokio::test]
    async fn perf_completed_history_skips_part_scan() {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir().unwrap();
        let mut record = HttpTaskRecord {
            id: "1".into(),
            url: "http://localhost/file".into(),
            file_name: "file".into(),
            destination: dir.path().to_string_lossy().into_owned(),
            total: 1 << 30,
            status: TaskStatus::Completed,
            connections: 32,
            validator: None,
        };
        let start = Instant::now();
        for i in 0..20 {
            record.id = i.to_string();
            restore_task(&app, &manager, &record).await;
        }
        eprintln!("20 completed records: {:?}", start.elapsed());
        assert_eq!(
            manager.tasks.tasks.read().await["1"].info.downloaded,
            1 << 30
        );
    }

    #[tokio::test]
    async fn perf_single_probe_and_prompt_completion() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let dest = Some(dir.path().to_string_lossy().into_owned());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/file.bin", listener.local_addr()?);
        let start = Instant::now();
        let server = tokio::spawn(async move {
            let mut heads = 0;
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut req = [0; 4096];
                let n = socket.read(&mut req).await.unwrap();
                if req[..n].starts_with(b"HEAD ") {
                    heads += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                } else {
                    assert!(req[..n].starts_with(b"GET "));
                    socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-7/8\r\nContent-Length: 8\r\nConnection: close\r\n\r\nflashget").await.unwrap();
                    return (heads, start.elapsed());
                }
            }
        });
        let probe = probe_target(&manager, url, dest).await?;
        assert!(!probe.exists);
        let task = create_download(&app, &manager, probe.probe_id.clone(), 32, None).await?;
        assert!(create_download(&app, &manager, probe.probe_id, 32, None)
            .await
            .is_err());
        let (heads, first) = tokio::time::timeout(Duration::from_secs(3), server).await??;
        tokio::time::timeout(Duration::from_secs(3), async {
            while manager.tasks.tasks.read().await[&task.id].info.status != TaskStatus::Completed {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        eprintln!(
            "HEAD={heads}, first={first:?}, complete={:?}",
            start.elapsed()
        );
        assert_eq!(fs::read(dir.path().join("file.bin")).await?, b"flashget");
        assert!(
            start.elapsed().saturating_sub(first) < Duration::from_millis(300),
            "completion waited for a progress tick"
        );
        assert_eq!(heads, 1);
        Ok(())
    }

    #[tokio::test]
    async fn perf_http_multisegment_preserves_order() -> anyhow::Result<()> {
        use super::*;
        use tokio::io::AsyncBufReadExt;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/file.bin", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let mut sockets = tokio::task::JoinSet::new();
            for _ in 0..5 {
                let (mut socket, _) = listener.accept().await?;
                sockets.spawn(async move {
                    let mut lines = tokio::io::BufReader::new(&mut socket).lines();
                    let mut range = None;
                    while let Some(line) = lines.next_line().await? {
                        if line.is_empty() {break;}
                        if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                            range=Some(value.split_once('-').unwrap().0.parse::<usize>()?);
                        }
                    }
                    if let Some(offset) = range {
                        let end = offset+2097151;
                        socket.write_all(format!("HTTP/1.1 206 Partial Content\r\nContent-Length: 2097152\r\nContent-Range: bytes {offset}-{end}/8388608\r\nConnection: close\r\n\r\n").as_bytes()).await?;
                        socket.write_all(&vec![(offset/2097152) as u8;2097152]).await?;
                    } else {
                        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8388608\r\nConnection: close\r\n\r\n").await?;
                    }
                    Ok::<_,anyhow::Error>(())
                });
            }
            while let Some(s) = sockets.join_next().await {
                s??;
            }
            Ok::<_, anyhow::Error>(())
        });
        let start = Instant::now();
        let probe = probe_target(
            &manager,
            url,
            Some(dir.path().to_string_lossy().into_owned()),
        )
        .await?;
        let task = create_download(&app, &manager, probe.probe_id, 4, None).await?;
        tokio::time::timeout(Duration::from_secs(10), server).await???;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !manager.tasks.tasks.read().await[&task.id]
                .info
                .status
                .is_terminal()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        eprintln!("HTTP 8 MiB complete: {:?}", start.elapsed());
        let bytes = fs::read(dir.path().join("file.bin")).await?;
        assert_eq!(bytes.len(), 8388608);
        for (index, chunk) in bytes.chunks(2097152).enumerate() {
            assert!(chunk.iter().all(|b| *b == index as u8));
        }
        Ok(())
    }

    #[tokio::test]
    async fn batch_does_not_share_http_parts_for_the_same_target() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        for id in ["one", "two"] {
            manager.http.probes.lock().await.insert(
                id.into(),
                PreparedDownload {
                    created: Instant::now(),
                    url: format!("http://{}/{id}", listener.local_addr()?),
                    target_dir: dir.path().to_owned(),
                    file_name: "same.bin".into(),
                    total: 8,
                    exists: false,
                    validator: None,
                },
            );
        }
        let (a, b) = tokio::join!(
            create_download(&app, &manager, "one".into(), 1, None),
            create_download(&app, &manager, "two".into(), 1, None)
        );
        let tasks = manager.tasks.tasks.read().await;
        for task in tasks.values() {
            task.engine.cancellation().cancel();
        }
        assert_eq!(tasks.len(), 1, "two writers share one part path");
        assert_ne!(a.is_ok(), b.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn prepared_download_rechecks_rename_conflicts() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("taken"), b"keep").await?;
        for (id, rename) in [("a", Some("taken")), ("b", Some("../outside")), ("c", None)] {
            manager.http.probes.lock().await.insert(
                id.into(),
                PreparedDownload {
                    created: Instant::now(),
                    url: "http://localhost/file".into(),
                    target_dir: dir.path().to_owned(),
                    file_name: "taken".into(),
                    total: 8,
                    exists: rename.is_some(),
                    validator: None,
                },
            );
            assert!(
                create_download(&app, &manager, id.into(), 1, rename.map(String::from))
                    .await
                    .is_err()
            );
        }
        assert!(manager.tasks.tasks.read().await.is_empty());
        assert_eq!(fs::read(dir.path().join("taken")).await?, b"keep");
        Ok(())
    }

    /// A server that serves one of two file versions. HEAD reports the current
    /// ETag; GET honours Range and replies 200 with the whole file when the
    /// client's If-Range no longer matches, exactly like a real origin.
    async fn versioned_server() -> anyhow::Result<(String, Arc<AtomicUsize>)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/file.bin", listener.local_addr()?);
        let version = Arc::new(AtomicUsize::new(0));
        let current = version.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            while let Ok((socket, _)) = listener.accept().await {
                let current = current.clone();
                tokio::spawn(async move {
                    let mut socket = socket;
                    let mut lines = BufReader::new(&mut socket).lines();
                    let (mut is_head, mut range, mut if_range) = (false, None, None);
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.is_empty() {
                            break;
                        }
                        let lower = line.to_ascii_lowercase();
                        if lower.starts_with("head ") {
                            is_head = true;
                        } else if let Some(v) = lower.strip_prefix("range: bytes=") {
                            range = Some(v.trim().to_owned());
                        } else if let Some(v) = lower.strip_prefix("if-range:") {
                            if_range = Some(v.trim().to_owned());
                        }
                    }
                    let v = current.load(Ordering::Relaxed);
                    let size = 2 * 1024 * 1024;
                    let etag = ETAGS[v];
                    let head = |status: &str, extra: &str, len: usize| {
                        format!(
                            "HTTP/1.1 {status}\r\nETag: {etag}\r\n{extra}Content-Length: {len}\r\nConnection: close\r\n\r\n"
                        )
                    };
                    // Stale validator: the whole file must be sent afresh.
                    let stale = matches!(&if_range, Some(token) if token != etag);
                    let (response, body_len) = match (&range, stale) {
                        (Some(r), false) => {
                            let (start, end) = r.split_once('-').unwrap();
                            let start: usize = start.parse().unwrap();
                            let end: usize = end.parse().unwrap();
                            (
                                head(
                                    "206 Partial Content",
                                    &format!("Content-Range: bytes {start}-{end}/{size}\r\n"),
                                    end - start + 1,
                                ),
                                end - start + 1,
                            )
                        }
                        _ => (head("200 OK", "", size), size),
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                    if !is_head {
                        let _ = socket.write_all(&vec![b'a' + v as u8; body_len]).await;
                    }
                });
            }
        });
        Ok((url, version))
    }

    const ETAGS: [&str; 2] = ["\"v1\"", "\"v2\""];

    #[tokio::test]
    async fn resume_restarts_when_server_file_changed() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let (url, version) = versioned_server().await?;
        // A task that was paused halfway through v1, then persisted.
        let target = dir.path().join("file.bin");
        fs::write(part_path(&target, 0), vec![b'a'; 1024 * 1024]).await?;
        let record = HttpTaskRecord {
            id: "resumed".into(),
            url: url.clone(),
            file_name: "file.bin".into(),
            destination: dir.path().to_string_lossy().into_owned(),
            total: 2 * 1024 * 1024,
            status: TaskStatus::Paused,
            connections: 1,
            // What the probe saw when the task was first created.
            validator: Some(ETAGS[0].into()),
        };
        restore_task(&app, &manager, &record).await;
        // The server swaps the file before the user clicks "resume".
        version.store(1, Ordering::Relaxed);
        lifecycle::resume_download(&app, &manager, "resumed").await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let status = manager.tasks.tasks.read().await["resumed"].info.status;
                if status.is_terminal() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let info = manager.tasks.tasks.read().await["resumed"].info.clone();
        assert_eq!(info.status, TaskStatus::Completed, "{:?}", info.error);
        let bytes = fs::read(&target).await?;
        assert_eq!(bytes.len(), 2 * 1024 * 1024);
        assert!(
            bytes.iter().all(|b| *b == b'b'),
            "stale v1 bytes leaked into the resumed file"
        );
        Ok(())
    }

    #[tokio::test]
    async fn resume_keeps_parts_when_validator_matches() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let (url, _version) = versioned_server().await?;
        let target = dir.path().join("file.bin");
        // Half of v1 is already on disk and the server still serves v1.
        fs::write(part_path(&target, 0), vec![b'a'; 1024 * 1024]).await?;
        let record = HttpTaskRecord {
            id: "resumed".into(),
            url: url.clone(),
            file_name: "file.bin".into(),
            destination: dir.path().to_string_lossy().into_owned(),
            total: 2 * 1024 * 1024,
            status: TaskStatus::Paused,
            connections: 1,
            validator: Some(ETAGS[0].into()),
        };
        restore_task(&app, &manager, &record).await;
        lifecycle::resume_download(&app, &manager, "resumed").await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if manager.tasks.tasks.read().await["resumed"]
                    .info
                    .status
                    .is_terminal()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let info = manager.tasks.tasks.read().await["resumed"].info.clone();
        assert_eq!(info.status, TaskStatus::Completed, "{:?}", info.error);
        let bytes = fs::read(&target).await?;
        assert_eq!(bytes.len(), 2 * 1024 * 1024);
        assert!(bytes.iter().all(|b| *b == b'a'));
        Ok(())
    }

    #[tokio::test]
    async fn resume_without_validator_uses_plain_range() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        // A server that offers no validator at all and never checks If-Range.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/file.bin", listener.local_addr()?);
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            loop {
                let (mut socket, _) = listener.accept().await?;
                let mut lines = BufReader::new(&mut socket).lines();
                let mut range = None;
                while let Some(line) = lines.next_line().await? {
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        range = Some(v.trim().to_owned());
                    }
                }
                let Some(range) = range else { continue };
                let (start, end) = range.split_once('-').unwrap();
                let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/65536\r\nConnection: close\r\n\r\n",
                            end - start + 1
                        )
                        .as_bytes(),
                    )
                    .await?;
                socket.write_all(&vec![b'z'; end - start + 1]).await?;
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        });
        let target = dir.path().join("file.bin");
        fs::write(part_path(&target, 0), vec![b'z'; 32768]).await?;
        let record = HttpTaskRecord {
            id: "plain".into(),
            url: url.clone(),
            file_name: "file.bin".into(),
            destination: dir.path().to_string_lossy().into_owned(),
            total: 65536,
            status: TaskStatus::Paused,
            connections: 1,
            validator: None,
        };
        restore_task(&app, &manager, &record).await;
        lifecycle::resume_download(&app, &manager, "plain").await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if manager.tasks.tasks.read().await["plain"]
                    .info
                    .status
                    .is_terminal()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let info = manager.tasks.tasks.read().await["plain"].info.clone();
        assert_eq!(info.status, TaskStatus::Completed, "{:?}", info.error);
        assert_eq!(fs::read(&target).await?.len(), 65536);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn bandwidth_is_shared_between_workers_and_can_be_cancelled() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let token = CancellationToken::new();
        crate::tasks::scheduler::configure(&app, &manager, 0, 16).await?;
        assert!(crate::tasks::scheduler::consume(&manager, 16384, &token).await?);
        let second = crate::tasks::scheduler::consume(&manager, 16384, &token);
        tokio::pin!(second);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut second)
            .await
            .is_err());
        token.cancel();
        assert!(!second.await?);
        assert!(crate::tasks::scheduler::configure(&app, &manager, 0, 15)
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn clearing_limit_releases_existing_waiters() -> anyhow::Result<()> {
        use super::*;
        use crate::tasks::scheduler::{configure, consume};
        let app = crate::noop_sink();
        let manager = Manager::default();
        let token = CancellationToken::new();
        configure(&app, &manager, 0, 16).await?;
        consume(&manager, 16384, &token).await?;
        let pending = consume(&manager, 16384, &token);
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut pending)
                .await
                .is_err()
        );
        configure(&app, &manager, 0, 0).await?;
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut pending).await??);
        Ok(())
    }

    #[test]
    fn adapts_connections_to_download_size() {
        assert_eq!(effective_connections(1024 * 1024, 32), 1);
        assert_eq!(effective_connections(4 * 1024 * 1024, 32), 2);
        assert_eq!(effective_connections(80 * 1024 * 1024, 32), 32);
        assert_eq!(effective_connections(1024 * 1024 * 1024, 64), 32);
    }

    #[test]
    fn keeps_more_segments_than_workers_for_large_downloads() {
        assert_eq!(segment_count(4 * 1024 * 1024, 2), 2);
        assert_eq!(segment_count(80 * 1024 * 1024, 32), 40);
        assert_eq!(segment_count(1024 * 1024 * 1024, 32), 256);
    }

    #[tokio::test]
    async fn merges_downloaded_parts_in_order() {
        let target =
            std::env::temp_dir().join(format!("flashget-merge-test-{}.bin", uuid::Uuid::new_v4()));
        tokio::fs::write(part_path(&target, 0), b"flas")
            .await
            .unwrap();
        tokio::fs::write(part_path(&target, 1), b"hget")
            .await
            .unwrap();

        merge_parts(&target, 2, 8, &tokio_util::sync::CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(tokio::fs::read(&target).await.unwrap(), b"flashget");
        tokio::fs::remove_file(target).await.unwrap();
    }

    fn test_transfer(manager: &Manager) -> Transfer {
        Transfer {
            bytes: AtomicU64::new(0),
            manager: manager.clone(),
        }
    }

    fn test_revision(validator: Option<&str>) -> Revision {
        Revision {
            stale: std::sync::atomic::AtomicBool::new(false),
            reprobe: std::sync::atomic::AtomicBool::new(false),
            validator: std::sync::Mutex::new(validator.map(str::to_owned)),
        }
    }

    async fn entry_count(directory: &Path) -> anyhow::Result<usize> {
        let mut entries = fs::read_dir(directory).await?;
        let mut count = 0;
        while entries.next_entry().await?.is_some() {
            count += 1;
        }
        Ok(count)
    }

    async fn wait_terminal(manager: &Manager, id: &str) -> DownloadTask {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let info = manager.tasks.tasks.read().await[id].info.clone();
                if info.status.is_terminal() {
                    break info;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn range_response_rejects_wrong_start() -> anyhow::Result<()> {
        use super::*;
        let manager = Manager::default();
        let client = manager.http.client()?;
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("range.bin");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/range.bin", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await?;
            socket
                .write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-3/4\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc",
                )
                .await?;
            Ok::<_, anyhow::Error>(())
        });
        let error = download_part_attempt(
            PartJob {
                client: &client,
                url: &url,
                path: &target,
                total: 4,
                start: 0,
                end: 3,
            },
            &CancellationToken::new(),
            &test_transfer(&manager),
            &test_revision(None),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, PartErrorKind::Fatal);
        assert!(
            error.error.to_string().contains("Content-Range")
                || error.error.to_string().contains("范围")
        );
        assert!(!target.exists());
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn range_body_is_limited_and_short_parts_are_removed() -> anyhow::Result<()> {
        use super::*;
        let manager = Manager::default();
        let client = manager.http.client()?;
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("range.bin");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/range.bin", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await?;
            socket
                .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nConnection: close\r\n\r\nabcdef")
                .await?;
            let (mut socket, _) = listener.accept().await?;
            let _ = socket.read(&mut request).await?;
            socket
                .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nConnection: close\r\n\r\nab")
                .await?;
            Ok::<_, anyhow::Error>(())
        });
        let transfer = test_transfer(&manager);
        let revision = test_revision(None);
        let token = CancellationToken::new();
        download_part_attempt(
            PartJob {
                client: &client,
                url: &url,
                path: &target,
                total: 4,
                start: 0,
                end: 3,
            },
            &token,
            &transfer,
            &revision,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&target).await?, b"abcd");
        fs::remove_file(&target).await?;
        let error = download_part_attempt(
            PartJob {
                client: &client,
                url: &url,
                path: &target,
                total: 4,
                start: 0,
                end: 3,
            },
            &token,
            &transfer,
            &revision,
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, PartErrorKind::Fatal);
        assert!(!target.exists(), "short part must be deleted");
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn range_416_reprobes_and_rebuilds_parts() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/file.bin", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let mut heads = 0;
            let mut gets = 0;
            for _ in 0..4 {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0_u8; 4096];
                let size = socket.read(&mut request).await?;
                let request = String::from_utf8_lossy(&request[..size]).to_ascii_lowercase();
                if request.starts_with("head ") {
                    heads += 1;
                    let total = if heads == 1 { 8 } else { 4 };
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
                } else {
                    gets += 1;
                    if gets == 1 {
                        socket.write_all(b"HTTP/1.1 416 Requested Range Not Satisfiable\r\nContent-Range: bytes */4\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
                    } else {
                        socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd").await?;
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        });
        let probe = probe_target(
            &manager,
            url,
            Some(dir.path().to_string_lossy().into_owned()),
        )
        .await?;
        let task = create_download(&app, &manager, probe.probe_id, 1, None).await?;
        let info = wait_terminal(&manager, &task.id).await;
        assert_eq!(info.status, TaskStatus::Completed, "{:?}", info.error);
        assert_eq!(info.total, 4);
        assert_eq!(fs::read(dir.path().join("file.bin")).await?, b"abcd");
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn zero_length_probe_completes_without_range_request() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/empty.bin", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0_u8; 4096];
            let size = socket.read(&mut request).await?;
            assert!(request[..size].starts_with(b"HEAD "));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await?;
            Ok::<_, anyhow::Error>(())
        });
        let probe = probe_target(
            &manager,
            url,
            Some(dir.path().to_string_lossy().into_owned()),
        )
        .await?;
        let task = create_download(&app, &manager, probe.probe_id, 1, None).await?;
        let info = wait_terminal(&manager, &task.id).await;
        assert_eq!(info.status, TaskStatus::Completed, "{:?}", info.error);
        assert_eq!(info.total, 0);
        assert!(fs::read(dir.path().join("empty.bin")).await?.is_empty());
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn head_405_falls_back_to_one_byte_range_probe() -> anyhow::Result<()> {
        use super::*;
        let app = crate::noop_sink();
        let manager = Manager::default();
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/fallback.bin", listener.local_addr()?);
        let server = tokio::spawn(async move {
            for expected in ["HEAD ", "GET ", "GET "] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0_u8; 4096];
                let size = socket.read(&mut request).await?;
                assert!(request[..size].starts_with(expected.as_bytes()));
                if expected == "HEAD " {
                    socket.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
                } else if request[..size].windows(9).any(|w| w == b"bytes=0-0") {
                    socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/4\r\nContent-Length: 1\r\nConnection: close\r\n\r\na").await?;
                } else {
                    socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd").await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        });
        let probe = probe_target(
            &manager,
            url,
            Some(dir.path().to_string_lossy().into_owned()),
        )
        .await?;
        let task = create_download(&app, &manager, probe.probe_id, 1, None).await?;
        let info = wait_terminal(&manager, &task.id).await;
        assert_eq!(info.status, TaskStatus::Completed, "{:?}", info.error);
        assert_eq!(info.total, 4);
        assert_eq!(fs::read(dir.path().join("fallback.bin")).await?, b"abcd");
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn client_errors_are_not_retried_but_server_errors_are() -> anyhow::Result<()> {
        use super::*;
        let manager = Manager::default();
        let client = manager.http.client()?;
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("status.bin");
        for (status, expected_requests) in [("404 Not Found", 1), ("503 Service Unavailable", 4)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/status.bin", listener.local_addr()?);
            let requests = Arc::new(AtomicUsize::new(0));
            let server_requests = requests.clone();
            let status_line = status.to_owned();
            let server = tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await?;
                    server_requests.fetch_add(1, Ordering::Relaxed);
                    let mut request = [0_u8; 4096];
                    let _ = socket.read(&mut request).await?;
                    socket.write_all(format!("HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await?;
                }
                #[allow(unreachable_code)]
                Ok::<_, anyhow::Error>(())
            });
            let result = download_part(
                PartJob {
                    client: &client,
                    url: &url,
                    path: &target,
                    total: 4,
                    start: 0,
                    end: 3,
                },
                &CancellationToken::new(),
                &test_transfer(&manager),
                &test_revision(None),
            )
            .await;
            assert!(result.is_err());
            assert_eq!(requests.load(Ordering::Relaxed), expected_requests);
            server.abort();
        }
        Ok(())
    }

    #[test]
    fn status_retry_policy_and_strong_validators_are_explicit() {
        use super::*;
        use reqwest::header::{HeaderMap, ETAG, LAST_MODIFIED};
        assert_eq!(
            classify_status_error(reqwest::StatusCode::NOT_FOUND).kind,
            PartErrorKind::Fatal
        );
        assert_eq!(
            classify_status_error(reqwest::StatusCode::TOO_MANY_REQUESTS).kind,
            PartErrorKind::Retryable
        );
        assert_eq!(
            classify_status_error(reqwest::StatusCode::BAD_GATEWAY).kind,
            PartErrorKind::Retryable
        );
        let mut headers = HeaderMap::new();
        headers.insert(ETAG, "\"strong\"".parse().unwrap());
        assert_eq!(response_validator(&headers).as_deref(), Some("\"strong\""));
        headers.insert(ETAG, "W/\"weak\"".parse().unwrap());
        assert_eq!(response_validator(&headers), None);
        headers.insert(
            LAST_MODIFIED,
            "Wed, 01 Jan 2025 00:00:00 GMT".parse().unwrap(),
        );
        assert_eq!(
            response_validator(&headers).as_deref(),
            Some("Wed, 01 Jan 2025 00:00:00 GMT")
        );
        headers.insert(ETAG, "unquoted".parse().unwrap());
        assert_eq!(
            response_validator(&headers).as_deref(),
            Some("Wed, 01 Jan 2025 00:00:00 GMT")
        );
    }

    #[tokio::test]
    async fn full_response_clears_an_absent_validator() -> anyhow::Result<()> {
        use super::*;
        let manager = Manager::default();
        let client = manager.http.client()?;
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("changed.bin");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/changed.bin", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await?;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd")
                .await?;
            Ok::<_, anyhow::Error>(())
        });
        let revision = test_revision(Some("\"old\""));
        let error = download_part_attempt(
            PartJob {
                client: &client,
                url: &url,
                path: &target,
                total: 4,
                start: 0,
                end: 3,
            },
            &CancellationToken::new(),
            &test_transfer(&manager),
            &revision,
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind, PartErrorKind::Stale);
        assert!(validator_snapshot(&revision)?.is_none());
        server.await??;
        Ok(())
    }

    #[test]
    fn poisoned_validator_lock_returns_an_error() {
        use super::*;
        let revision = test_revision(None);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = revision.validator.lock().unwrap();
            panic!("poison validator lock");
        }));
        assert!(validator_snapshot(&revision).is_err());
        assert!(replace_validator(&revision, None).is_err());
    }

    #[tokio::test]
    async fn cleanup_removes_only_task_sidecars() -> anyhow::Result<()> {
        use super::*;
        let dir = tempfile::tempdir()?;
        let destination = dir.path().to_string_lossy().into_owned();
        for name in [
            "a.mp4.flashget-v2.part.0",
            "a.mp4.flashget-v2.part.7",
            "a.mp4.flashget-merge.unique.tmp",
            "a.flashget",
            "a.mkv.flashget-v2.part.0",
            "a.mp4",
        ] {
            fs::write(dir.path().join(name), b"keep").await?;
        }
        cleanup_task_files(&destination, "a.mp4").await?;
        for name in [
            "a.mp4.flashget-v2.part.0",
            "a.mp4.flashget-v2.part.7",
            "a.mp4.flashget-merge.unique.tmp",
            "a.flashget",
        ] {
            assert!(!dir.path().join(name).exists());
        }
        assert!(dir.path().join("a.mkv.flashget-v2.part.0").exists());
        assert!(dir.path().join("a.mp4").exists());
        cleanup_task_files(&destination, "missing.bin").await?;
        fs::write(dir.path().join("keep.flashget"), b"target").await?;
        cleanup_task_files(&destination, "keep.flashget").await?;
        assert_eq!(fs::read(dir.path().join("keep.flashget")).await?, b"target");
        Ok(())
    }

    #[tokio::test]
    async fn merge_rejects_wrong_part_lengths_and_cleans_temp() -> anyhow::Result<()> {
        use super::*;
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("merge.bin");
        fs::write(part_path(&target, 0), b"abc").await?;
        fs::write(part_path(&target, 1), b"defgh").await?;
        let error = merge_parts(&target, 2, 8, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("长度校验失败"));
        assert!(!target.exists());
        let leftovers = entry_count(dir.path()).await?;
        assert_eq!(leftovers, 2, "failed merge must not leave a temporary file");
        Ok(())
    }

    #[tokio::test]
    async fn merge_temp_names_are_unique_per_target_and_cancel_cleans_up() -> anyhow::Result<()> {
        use super::*;
        let dir = tempfile::tempdir()?;
        let mp4 = dir.path().join("a.mp4");
        let mkv = dir.path().join("a.mkv");
        assert_ne!(merge_temp_path(&mp4), merge_temp_path(&mkv));
        fs::write(part_path(&mp4, 0), b"abcd").await?;
        let token = CancellationToken::new();
        token.cancel();
        assert!(merge_parts(&mp4, 1, 4, &token).await.is_err());
        assert!(!mp4.exists());
        assert_eq!(entry_count(dir.path()).await?, 1);
        Ok(())
    }
}
