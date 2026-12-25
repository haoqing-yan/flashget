use crate::{
    app_state::Manager,
    error::{AppError, AppResult},
    system::cancel_pending_shutdown,
    tasks::{
        lifecycle, DownloadTask, HttpTaskRecord, ManagedTask, TargetProbe, TaskEngine, TaskStatus,
    },
};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter};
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

struct PreparedDownload {
    created: Instant,
    url: String,
    target_dir: PathBuf,
    file_name: String,
    total: u64,
    exists: bool,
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
pub(crate) async fn probe_target(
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
    let response = client
        .head(parsed.clone())
        .send()
        .await
        .map_err(|e| AppError::caused(friendly_error(&e), e))?;
    if !response.status().is_success() {
        return Err(AppError::Network(format!(
            "服务器返回 {}",
            response.status()
        )));
    }
    let file_name = response
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .and_then(file_name_from_disposition)
        .or_else(|| {
            parsed
                .path_segments()?
                .next_back()
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "download.bin".into());
    let target_dir = destination
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .or_else(dirs::download_dir)
        .ok_or("无法确定系统下载目录，请手动填写保存目录")?;
    validate_name(&file_name)?;
    let total = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let target = target_dir.join(&file_name);
    let exists = fs::try_exists(&target)
        .await
        .map_err(|e| AppError::caused("无法检查同名文件", e))?;
    let validator = response_validator(response.headers());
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

pub(crate) async fn create_download(
    app: &AppHandle<impl tauri::Runtime>,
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
    _app: &AppHandle<impl tauri::Runtime>,
    manager: &Manager,
    record: &HttpTaskRecord,
) {
    let target = Path::new(&record.destination).join(&record.file_name);
    let segments = segment_count(record.total, record.connections);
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
    app: &AppHandle<impl tauri::Runtime>,
    manager: &Manager,
    id: &str,
    cancellation: CancellationToken,
) {
    let app = app.clone();
    let manager = manager.clone();
    let id = id.to_owned();
    tauri::async_runtime::spawn(async move {
        let transfer = match manager.tasks.tasks.read().await.get(&id) {
            Some(task) => task.transfer.clone(),
            None => return,
        };
        let guard = transfer.lock().await;
        if cancellation.is_cancelled() {
            return;
        }
        if let Err(error) = run_download(&app, &manager, &id, &cancellation).await {
            if cancellation.is_cancelled() {
                return;
            }
            tracing::warn!(task_id = %id, %error, "HTTP 下载失败");
            let payload = {
                let mut tasks = manager.tasks.tasks.write().await;
                tasks.get_mut(&id).map(|task| {
                    task.info.status = TaskStatus::Failed;
                    task.info.speed = 0;
                    task.info.eta_seconds = None;
                    task.info.error = Some(error.to_string());
                    task.info.clone()
                })
            };
            if let Some(payload) = payload {
                if let Err(emit_error) = app.emit("download-progress", payload) {
                    tracing::debug!(task_id = %id, %emit_error, "发送下载失败事件失败");
                }
            }
            lifecycle::persist_http(&manager).await;
        }
        drop(guard);
        crate::tasks::scheduler::dispatch(&app, &manager).await;
    });
}

async fn run_download(
    app: &AppHandle<impl tauri::Runtime>,
    manager: &Manager,
    id: &str,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    let (url, target, total, connections, mut validator) = {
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
        return Err("服务器没有提供文件大小，暂时无法进行分片下载".into());
    }
    let segments = segment_count(total, connections);
    let segment_size = total.div_ceil(segments as u64);
    let client = manager.http.client()?;
    let downloaded_bytes = Arc::new(Transfer {
        bytes: AtomicU64::new(count_parts(&target, segments).await.min(total)),
        manager: manager.clone(),
    });
    let mut restarts = 0_u8;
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
            Err(error) => return Err(error),
        }
    }
    if cancellation.is_cancelled() {
        return Ok(());
    }
    merge_parts(&target, segments, total).await?;
    lifecycle::update_progress(app, manager, id, total, total, 0, TaskStatus::Completed).await;
    Ok(())
}

enum TransferOutcome {
    Done,
    /// The server answered a ranged request with the full body, which is what
    /// RFC 9110 prescribes when `If-Range` does not match. Every part on disk
    /// belongs to an older revision of the file. Carries the validator the
    /// server just advertised, if any.
    StaleParts(Option<String>),
}

#[allow(clippy::too_many_arguments)]
async fn transfer_segments(
    app: &AppHandle<impl tauri::Runtime>,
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
                    if revision.stale.load(Ordering::Relaxed) {
                        // Sibling workers are winding down for the same reason.
                        while workers.join_next().await.is_some() {}
                        return Ok(TransferOutcome::StaleParts(
                            revision.validator.lock().unwrap().clone(),
                        ));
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
        return Ok(TransferOutcome::StaleParts(
            revision.validator.lock().unwrap().clone(),
        ));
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
    validator: std::sync::Mutex<Option<String>>,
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
        if cancellation.is_cancelled() || stale.load(Ordering::Relaxed) {
            return Ok(());
        }
        let index = next_segment.fetch_add(1, Ordering::Relaxed);
        if index >= segments {
            return Ok(());
        }
        let start = index as u64 * segment_size;
        let end = ((index as u64 + 1) * segment_size - 1).min(total - 1);
        download_part(
            PartJob {
                client: &client,
                url: &url,
                path: &part_path(&target, index),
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
    start: u64,
    end: u64,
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
            Err(error) => {
                if stale.load(Ordering::Relaxed) {
                    // The whole file changed; retrying this part is pointless.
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
) -> AppResult<()> {
    let PartJob {
        client,
        url,
        path,
        start,
        end,
    } = job;
    let validator = revision.validator.lock().unwrap().clone();
    let stale = &revision.stale;
    let existing = fs::metadata(path).await.map(|meta| meta.len()).unwrap_or(0);
    let expected = end - start + 1;
    if existing >= expected {
        return Ok(());
    }
    let mut request = client
        .get(url)
        .header(RANGE, format!("bytes={}-{}", start + existing, end));
    let had_validator = validator.is_some();
    if let Some(validator) = validator.as_deref() {
        request = request.header(IF_RANGE, validator);
    }
    let response = tokio::select! {
        _ = cancellation.cancelled() => return Ok(()),
        result = request.send() => result.map_err(|e| AppError::caused(friendly_error(&e), e))?,
    };
    if response.status() == reqwest::StatusCode::OK && had_validator {
        // RFC 9110 §14.4: a ranged request with an `If-Range` that fails
        // validation is answered with the full representation. Nothing on
        // disk can be trusted any more. Adopt the new validator so the
        // restart talks about the current revision.
        if let Some(current) = response_validator(response.headers()) {
            revision.validator.lock().unwrap().replace(current);
        }
        stale.store(true, Ordering::Relaxed);
        return Err("服务器文件已变更".into());
    }
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err("服务器不支持多连接分片下载（Range）".into());
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .map_err(|error| format!("无法写入临时文件：{error}"))?;
    let mut file = BufWriter::with_capacity(HTTP_WRITE_BUFFER_SIZE, file);
    let mut stream = response.bytes_stream();
    loop {
        let next = tokio::select! {
            _ = cancellation.cancelled() => {
                file.flush()
                    .await
                    .map_err(|error| format!("无法刷新下载数据：{error}"))?;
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
                file.flush()
                    .await
                    .map_err(|flush_error| format!("无法刷新下载数据：{flush_error}"))?;
                return Err(AppError::caused(friendly_error(&error), error));
            }
        };
        if !crate::tasks::scheduler::consume(&downloaded_bytes.manager, chunk.len(), cancellation)
            .await?
        {
            file.flush()
                .await
                .map_err(|e| format!("无法刷新下载数据：{e}"))?;
            return Ok(());
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| format!("写入文件失败：{error}"))?;
        downloaded_bytes
            .bytes
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    file.flush()
        .await
        .map_err(|error| format!("无法刷新下载数据：{error}"))?;
    drop(file);
    let actual = fs::metadata(path)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if actual < expected {
        return Err(AppError::Io(format!(
            "分片接收不完整：期望 {expected} 字节，实际 {actual} 字节"
        )));
    }
    Ok(())
}

async fn merge_parts(target: &Path, count: usize, total: u64) -> AppResult<()> {
    let temp_target = target.with_extension("flashget");
    let output = File::create(&temp_target)
        .await
        .map_err(|error| format!("无法创建目标文件：{error}"))?;
    let mut output = BufWriter::with_capacity(MERGE_BUFFER_SIZE, output);
    let mut written = 0;
    let mut buffer = vec![0_u8; MERGE_BUFFER_SIZE];
    for index in 0..count {
        let part = part_path(target, index);
        if !part.exists() {
            continue;
        }
        let mut input = File::open(&part).await.map_err(|error| error.to_string())?;
        loop {
            let size = input
                .read(&mut buffer)
                .await
                .map_err(|error| error.to_string())?;
            if size == 0 {
                break;
            }
            output
                .write_all(&buffer[..size])
                .await
                .map_err(|error| error.to_string())?;
            written += size as u64;
        }
    }
    output.flush().await.map_err(|error| error.to_string())?;
    drop(output);
    if written != total {
        return Err(AppError::Io(format!(
            "文件合并校验失败：期望 {total} 字节，实际 {written} 字节"
        )));
    }
    fs::rename(&temp_target, target)
        .await
        .map_err(|error| error.to_string())?;
    for index in 0..count {
        let part = part_path(target, index);
        if let Err(error) = fs::remove_file(&part).await {
            tracing::warn!(path = %part.display(), %error, "清理分片临时文件失败");
        }
    }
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

/// Pick the strongest validator the server offered for `If-Range`. ETag wins
/// because `Last-Modified` only has one-second resolution and some origins
/// serve a 200 for a date validator they do not recognise.
fn response_validator(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .or_else(|| headers.get(LAST_MODIFIED))
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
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
    use super::{effective_connections, merge_parts, part_path, segment_count};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn perf_completed_history_skips_part_scan() {
        use super::*;
        let app = tauri::test::mock_app();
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
            restore_task(app.handle(), &manager, &record).await;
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
        let app = tauri::test::mock_app();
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
        let task =
            create_download(app.handle(), &manager, probe.probe_id.clone(), 32, None).await?;
        assert!(
            create_download(app.handle(), &manager, probe.probe_id, 32, None)
                .await
                .is_err()
        );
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
        let app = tauri::test::mock_app();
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
        let task = create_download(app.handle(), &manager, probe.probe_id, 4, None).await?;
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
        let app = tauri::test::mock_app();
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
            create_download(app.handle(), &manager, "one".into(), 1, None),
            create_download(app.handle(), &manager, "two".into(), 1, None)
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
        let app = tauri::test::mock_app();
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
            assert!(create_download(
                app.handle(),
                &manager,
                id.into(),
                1,
                rename.map(String::from)
            )
            .await
            .is_err());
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
        let app = tauri::test::mock_app();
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
        restore_task(app.handle(), &manager, &record).await;
        // The server swaps the file before the user clicks "resume".
        version.store(1, Ordering::Relaxed);
        lifecycle::resume_download(app.handle(), &manager, "resumed").await?;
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
        let app = tauri::test::mock_app();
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
        restore_task(app.handle(), &manager, &record).await;
        lifecycle::resume_download(app.handle(), &manager, "resumed").await?;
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
        let app = tauri::test::mock_app();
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
        restore_task(app.handle(), &manager, &record).await;
        lifecycle::resume_download(app.handle(), &manager, "plain").await?;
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
        let app = tauri::test::mock_app();
        let manager = Manager::default();
        let token = CancellationToken::new();
        crate::tasks::scheduler::configure(app.handle(), &manager, 0, 16).await?;
        assert!(crate::tasks::scheduler::consume(&manager, 16384, &token).await?);
        let second = crate::tasks::scheduler::consume(&manager, 16384, &token);
        tokio::pin!(second);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut second)
            .await
            .is_err());
        token.cancel();
        assert!(!second.await?);
        assert!(
            crate::tasks::scheduler::configure(app.handle(), &manager, 0, 15)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn clearing_limit_releases_existing_waiters() -> anyhow::Result<()> {
        use super::*;
        use crate::tasks::scheduler::{configure, consume};
        let app = tauri::test::mock_app();
        let manager = Manager::default();
        let token = CancellationToken::new();
        configure(app.handle(), &manager, 0, 16).await?;
        consume(&manager, 16384, &token).await?;
        let pending = consume(&manager, 16384, &token);
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut pending)
                .await
                .is_err()
        );
        configure(app.handle(), &manager, 0, 0).await?;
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
        tokio::fs::write(part_path(&target, 0), b"flash")
            .await
            .unwrap();
        tokio::fs::write(part_path(&target, 1), b"get")
            .await
            .unwrap();

        merge_parts(&target, 2, 8).await.unwrap();

        assert_eq!(tokio::fs::read(&target).await.unwrap(), b"flashget");
        tokio::fs::remove_file(target).await.unwrap();
    }
}
