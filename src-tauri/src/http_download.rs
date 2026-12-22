use crate::{
    models::DownloadTask,
    power::{cancel_pending_shutdown, schedule_shutdown_if_ready},
    state::{ManagedTask, Manager},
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
use tauri::{AppHandle, Emitter, State};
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

#[tauri::command]
pub(crate) async fn list_tasks(
    app: AppHandle,
    manager: State<'_, Manager>,
) -> Result<Vec<DownloadTask>, String> {
    crate::torrent::restore_if_present(&app, &manager).await?;
    let tasks = manager.tasks.read().await;
    let mut result: Vec<_> = tasks.values().map(|task| task.info.clone()).collect();
    result.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(result)
}

#[tauri::command]
pub(crate) async fn create_download(
    app: AppHandle,
    manager: State<'_, Manager>,
    url: String,
    destination: Option<String>,
    connections: usize,
) -> Result<DownloadTask, String> {
    let parsed = Url::parse(&url).map_err(|_| "下载链接格式不正确")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("第一版仅支持 HTTP 和 HTTPS 链接".into());
    }
    let client = http_client()?;
    let response = client
        .head(parsed.clone())
        .send()
        .await
        .map_err(friendly_error)?;
    if !response.status().is_success() {
        return Err(format!("服务器返回 {}", response.status()));
    }
    let total = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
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
        status: "downloading".into(),
        error: None,
    };
    let cancellation = CancellationToken::new();
    manager.tasks.write().await.insert(
        id.clone(),
        ManagedTask {
            info: task.clone(),
            connections: effective_connections(total, connections),
            cancellation: cancellation.clone(),
        },
    );
    cancel_pending_shutdown(&manager);
    spawn_download(app, manager.inner().clone(), id, cancellation);
    Ok(task)
}

#[tauri::command]
pub(crate) async fn pause_download(manager: State<'_, Manager>, id: String) -> Result<(), String> {
    let _change = manager.bt_changes.lock().await;
    let bt = manager.bt.read().await.get(&id).cloned();
    if let Some(handle) = bt {
        let session = manager
            .bt_session
            .lock()
            .await
            .clone()
            .ok_or("BT 会话未启动")?;
        session
            .pause(&handle)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    let mut tasks = manager.tasks.write().await;
    let task = tasks.get_mut(&id).ok_or("找不到下载任务")?;
    task.cancellation.cancel();
    task.info.status = "paused".into();
    task.info.speed = 0;
    task.info.eta_seconds = None;
    Ok(())
}

#[tauri::command]
pub(crate) async fn resume_download(
    app: AppHandle,
    manager: State<'_, Manager>,
    id: String,
) -> Result<(), String> {
    let _change = manager.bt_changes.lock().await;
    let bt = manager.bt.read().await.get(&id).cloned();
    if let Some(handle) = bt {
        let session = manager
            .bt_session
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
        return Ok(());
    }
    let cancellation = CancellationToken::new();
    {
        let mut tasks = manager.tasks.write().await;
        let task = tasks.get_mut(&id).ok_or("找不到下载任务")?;
        if task.info.status == "completed" || task.info.status == "downloading" {
            return Ok(());
        }
        task.info.status = "downloading".into();
        task.info.error = None;
        task.cancellation = cancellation.clone();
    }
    spawn_download(app, manager.inner().clone(), id, cancellation);
    Ok(())
}

#[tauri::command]
pub(crate) async fn delete_download(manager: State<'_, Manager>, id: String) -> Result<(), String> {
    let _change = manager.bt_changes.lock().await;
    let bt_handle = { manager.bt.read().await.get(&id).cloned() };
    if let Some(handle) = bt_handle {
        let session = manager
            .bt_session
            .lock()
            .await
            .clone()
            .ok_or("BT 会话未启动")?;
        session
            .delete(handle.id().into(), false)
            .await
            .map_err(|error| format!("删除 BT 任务失败：{error}"))?;
        manager.bt.write().await.remove(&id);
    }

    let task = manager
        .tasks
        .write()
        .await
        .remove(&id)
        .ok_or("找不到下载任务")?;
    task.cancellation.cancel();
    cancel_pending_shutdown(&manager);
    Ok(())
}

fn spawn_download(app: AppHandle, manager: Manager, id: String, cancellation: CancellationToken) {
    tauri::async_runtime::spawn(async move {
        if let Err(error) = run_download(&app, &manager, &id, &cancellation).await {
            if cancellation.is_cancelled() {
                return;
            }
            let payload = {
                let mut tasks = manager.tasks.write().await;
                tasks.get_mut(&id).map(|task| {
                    task.info.status = "failed".into();
                    task.info.speed = 0;
                    task.info.eta_seconds = None;
                    task.info.error = Some(error);
                    task.info.clone()
                })
            };
            if let Some(payload) = payload {
                let _ = app.emit("download-progress", payload);
            }
        }
    });
}

async fn run_download(
    app: &AppHandle,
    manager: &Manager,
    id: &str,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let (url, target, total, connections) = {
        let tasks = manager.tasks.read().await;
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
                update_progress(app, manager, id, downloaded, total, speed, "downloading").await;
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
    update_progress(app, manager, id, total, total, 0, "completed").await;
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
) -> Result<(), String> {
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
) -> Result<(), String> {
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
) -> Result<(), String> {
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
        .map_err(friendly_error)?;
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
                return Err(friendly_error(error));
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
        return Err(format!(
            "分片接收不完整：期望 {expected} 字节，实际 {actual} 字节"
        ));
    }
    Ok(())
}

async fn merge_parts(target: &Path, count: usize, total: u64) -> Result<(), String> {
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
        return Err(format!(
            "文件合并校验失败：期望 {total} 字节，实际 {written} 字节"
        ));
    }
    fs::rename(&temp_target, target)
        .await
        .map_err(|error| error.to_string())?;
    for index in 0..count {
        let _ = fs::remove_file(part_path(target, index)).await;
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

pub(crate) async fn update_progress(
    app: &AppHandle,
    manager: &Manager,
    id: &str,
    downloaded: u64,
    total: u64,
    speed: u64,
    status: &str,
) {
    let payload = {
        let mut tasks = manager.tasks.write().await;
        tasks.get_mut(id).map(|task| {
            task.info.downloaded = downloaded;
            task.info.total = total;
            task.info.speed = speed;
            task.info.status = status.into();
            task.info.eta_seconds =
                estimate_eta(task.info.eta_seconds, downloaded, total, speed, status);
            task.info.clone()
        })
    };
    if let Some(payload) = payload {
        let _ = app.emit("download-progress", payload);
    }
    if status == "completed" {
        schedule_shutdown_if_ready(app, manager).await;
    }
}

fn estimate_eta(
    previous: Option<u64>,
    downloaded: u64,
    total: u64,
    speed: u64,
    status: &str,
) -> Option<u64> {
    if status != "downloading" || speed == 0 || downloaded >= total {
        return None;
    }
    let current = total.saturating_sub(downloaded).div_ceil(speed);
    Some(match previous {
        Some(previous) => ((previous as f64 * 0.7) + (current as f64 * 0.3)).round() as u64,
        None => current,
    })
}

fn http_client() -> Result<reqwest::Client, String> {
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
        .map_err(|error| error.to_string())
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

fn friendly_error(error: reqwest::Error) -> String {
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
    use super::{effective_connections, estimate_eta, merge_parts, part_path, segment_count};

    #[test]
    fn calculates_and_smooths_eta() {
        assert_eq!(estimate_eta(None, 500, 1_000, 100, "downloading"), Some(5));
        assert_eq!(
            estimate_eta(Some(10), 500, 1_000, 100, "downloading"),
            Some(9)
        );
        assert_eq!(estimate_eta(Some(10), 500, 1_000, 0, "downloading"), None);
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
