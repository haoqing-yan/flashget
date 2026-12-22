use crate::{
    app_state::Manager,
    error::{AppError, AppResult},
    system::cancel_pending_shutdown,
    tasks::{
        lifecycle, DownloadTask, HttpTaskRecord, ManagedTask, TargetProbe, TaskEngine, TaskStatus,
    },
};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, RANGE};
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

/// Resolve the target file name via HEAD and report whether it already exists.
/// Used by the front end to ask before overwriting a user's file.
pub(crate) async fn probe_target(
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
    let client = http_client()?;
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
    let target = target_dir.join(&file_name);
    let exists = fs::try_exists(&target).await.unwrap_or(false);
    let suggested_name = if exists {
        suggest_unique_name(&target_dir, &file_name)
    } else {
        file_name.clone()
    };
    Ok(TargetProbe {
        file_name,
        exists,
        suggested_name,
    })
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
    app: &AppHandle,
    manager: &Manager,
    url: String,
    destination: Option<String>,
    connections: usize,
    file_name_override: Option<String>,
) -> AppResult<DownloadTask> {
    let parsed =
        Url::parse(&url).map_err(|_| AppError::InvalidInput("下载链接格式不正确".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::InvalidInput(
            "第一版仅支持 HTTP 和 HTTPS 链接".into(),
        ));
    }
    let client = http_client()?;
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
    let total = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let file_name = file_name_override
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            response
                .headers()
                .get(CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok())
                .and_then(file_name_from_disposition)
        })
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
        status: TaskStatus::Downloading,
        error: None,
    };
    let cancellation = CancellationToken::new();
    manager.tasks.tasks.write().await.insert(
        id.clone(),
        ManagedTask {
            info: task.clone(),
            engine: TaskEngine::Http {
                cancellation: cancellation.clone(),
            },
            connections: effective_connections(total, connections),
        },
    );
    cancel_pending_shutdown(manager);
    lifecycle::persist_http(manager).await;
    spawn_download(app, manager, &id, cancellation);
    Ok(task)
}

/// Rebuild an HTTP task from its persisted record. Part-file lengths restore
/// progress; only tasks that were still active resume transferring.
pub(crate) async fn restore_task(app: &AppHandle, manager: &Manager, record: &HttpTaskRecord) {
    let target = Path::new(&record.destination).join(&record.file_name);
    let segments = segment_count(record.total, record.connections);
    let downloaded = count_parts(&target, segments).await.min(record.total);
    let resumed = record.status.is_active();
    let status = if resumed {
        TaskStatus::Downloading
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
            engine: TaskEngine::Http {
                cancellation: cancellation.clone(),
            },
            connections: record.connections,
        },
    );
    if resumed {
        spawn_download(app, manager, &record.id, cancellation);
    }
}

pub(crate) fn spawn_download(
    app: &AppHandle,
    manager: &Manager,
    id: &str,
    cancellation: CancellationToken,
) {
    let app = app.clone();
    let manager = manager.clone();
    let id = id.to_owned();
    tauri::async_runtime::spawn(async move {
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
        }
    });
}

async fn run_download(
    app: &AppHandle,
    manager: &Manager,
    id: &str,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    let (url, target, total, connections) = {
        let tasks = manager.tasks.tasks.read().await;
        let task = tasks.get(id).ok_or("找不到下载任务")?;
        (
            task.info.url.clone(),
            Path::new(&task.info.destination).join(&task.info.file_name),
            task.info.total,
            task.connections,
        )
    };
    if total == 0 {
        return Err("服务器没有提供文件大小，暂时无法进行分片下载".into());
    }
    let segments = segment_count(total, connections);
    let segment_size = total.div_ceil(segments as u64);
    let client = http_client()?;
    let downloaded_bytes = Arc::new(AtomicU64::new(
        count_parts(&target, segments).await.min(total),
    ));
    let next_segment = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..connections {
        handles.push(tokio::spawn(download_worker(
            client.clone(),
            url.clone(),
            target.clone(),
            total,
            segments,
            segment_size,
            next_segment.clone(),
            cancellation.clone(),
            downloaded_bytes.clone(),
        )));
    }

    let mut last_bytes = downloaded_bytes.load(Ordering::Relaxed);
    let mut last_time = Instant::now();
    loop {
        tokio::select! {
            _ = cancellation.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_millis(350)) => {
                let downloaded = downloaded_bytes.load(Ordering::Relaxed).min(total);
                let elapsed = last_time.elapsed().as_secs_f64();
                let speed = ((downloaded.saturating_sub(last_bytes)) as f64 / elapsed) as u64;
                last_bytes = downloaded;
                last_time = Instant::now();
                lifecycle::update_progress(app, manager, id, downloaded, total, speed, TaskStatus::Downloading).await;
                if handles.iter().all(|handle| handle.is_finished()) {
                    break;
                }
            }
        }
    }
    for handle in handles {
        handle.await.map_err(|error| error.to_string())??;
    }
    merge_parts(&target, segments, total).await?;
    lifecycle::update_progress(app, manager, id, total, total, 0, TaskStatus::Completed).await;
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
    downloaded_bytes: Arc<AtomicU64>,
) -> AppResult<()> {
    loop {
        if cancellation.is_cancelled() {
            return Ok(());
        }
        let index = next_segment.fetch_add(1, Ordering::Relaxed);
        if index >= segments {
            return Ok(());
        }
        let start = index as u64 * segment_size;
        let end = ((index as u64 + 1) * segment_size - 1).min(total - 1);
        download_part(
            client.clone(),
            url.clone(),
            part_path(&target, index),
            start,
            end,
            cancellation.clone(),
            downloaded_bytes.clone(),
        )
        .await?;
    }
}

async fn download_part(
    client: reqwest::Client,
    url: String,
    path: PathBuf,
    start: u64,
    end: u64,
    cancellation: CancellationToken,
    downloaded_bytes: Arc<AtomicU64>,
) -> AppResult<()> {
    let mut last_error = None;
    for attempt in 0..=MAX_PART_RETRIES {
        match download_part_attempt(
            &client,
            &url,
            &path,
            start,
            end,
            &cancellation,
            &downloaded_bytes,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(_) if cancellation.is_cancelled() => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < MAX_PART_RETRIES {
                    tokio::time::sleep(Duration::from_millis(250 * (1 << attempt))).await;
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "分片下载失败".into()))
}

async fn download_part_attempt(
    client: &reqwest::Client,
    url: &str,
    path: &Path,
    start: u64,
    end: u64,
    cancellation: &CancellationToken,
    downloaded_bytes: &AtomicU64,
) -> AppResult<()> {
    let existing = fs::metadata(path).await.map(|meta| meta.len()).unwrap_or(0);
    let expected = end - start + 1;
    if existing >= expected {
        return Ok(());
    }
    let response = client
        .get(url)
        .header(RANGE, format!("bytes={}-{}", start + existing, end))
        .send()
        .await
        .map_err(|e| AppError::caused(friendly_error(&e), e))?;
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
        file.write_all(&chunk)
            .await
            .map_err(|error| format!("写入文件失败：{error}"))?;
        downloaded_bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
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
