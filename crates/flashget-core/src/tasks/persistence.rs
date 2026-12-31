use crate::{
    error::{AppError, AppResult},
    system::config_dir,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::{fs, io::AsyncWriteExt};
use uuid::Uuid;

use super::TaskStatus;

/// Persisted form of an HTTP task. BT tasks are restored by librqbit's own
/// session persistence, so only HTTP tasks live here.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HttpTaskRecord {
    pub(crate) id: String,
    pub(crate) url: String,
    pub(crate) file_name: String,
    pub(crate) destination: String,
    pub(crate) total: u64,
    pub(crate) status: TaskStatus,
    pub(crate) connections: usize,
    /// `ETag` (preferred) or `Last-Modified` from the probe. Sent as `If-Range`
    /// on resume so a file swapped server-side never gets stitched onto stale
    /// part files. `None` for records written before this field existed.
    #[serde(default)]
    pub(crate) validator: Option<String>,
}

static SAVE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) fn records_path() -> AppResult<PathBuf> {
    Ok(config_dir()?.join("tasks.json"))
}

pub(crate) fn serialize_http_tasks(records: &[HttpTaskRecord]) -> AppResult<String> {
    serde_json::to_string_pretty(records)
        .map_err(|err| AppError::Other(format!("序列化任务记录失败：{err}")))
}

/// A damaged tasks.json must never make the whole task list unavailable. Move
/// it aside so the user can inspect it, and start from an empty record set.
async fn quarantine_broken(path: &Path, error: String) {
    let broken = PathBuf::from(format!("{}.broken", path.display()));
    match fs::rename(path, &broken).await {
        Ok(()) => {
            tracing::warn!(
                path = %path.display(),
                backup = %broken.display(),
                %error,
                "任务记录损坏，已备份并重置任务记录"
            );
        }
        Err(rename_err) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                %rename_err,
                "任务记录损坏且无法备份，已忽略该文件"
            );
        }
    }
}

/// Remove leftover `.tmp` snapshots from crashed writes.
pub(crate) async fn cleanup_temp_files(dir: &Path) {
    let Ok(mut entries) = fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("tasks-") && name.ends_with(".tmp") {
            if let Err(err) = fs::remove_file(entry.path()).await {
                tracing::warn!(path = %entry.path().display(), %err, "清理残留任务临时文件失败");
            }
        }
    }
}

pub(crate) async fn load_http_tasks() -> AppResult<Vec<HttpTaskRecord>> {
    let path = records_path()?;
    let text = match fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            quarantine_broken(&path, err.to_string()).await;
            return Ok(Vec::new());
        }
    };
    match serde_json::from_str(&text) {
        Ok(records) => Ok(records),
        Err(err) => {
            quarantine_broken(&path, err.to_string()).await;
            Ok(Vec::new())
        }
    }
}

pub(crate) async fn save_http_tasks(records: &[HttpTaskRecord]) -> AppResult<()> {
    let _save = SAVE_LOCK.lock().await;
    let dir = config_dir()?;
    fs::create_dir_all(&dir)
        .await
        .map_err(|err| format!("无法创建配置目录：{err}"))?;
    cleanup_temp_files(&dir).await;
    let target = records_path()?;
    let temp = dir.join(format!("tasks-{}.tmp", Uuid::new_v4()));
    let json = serialize_http_tasks(records)?;
    let result = async {
        let mut file = fs::File::create(&temp)
            .await
            .map_err(|err| format!("写入任务记录失败：{err}"))?;
        file.write_all(json.as_bytes())
            .await
            .map_err(|err| format!("写入任务记录失败：{err}"))?;
        file.sync_all()
            .await
            .map_err(|err| format!("刷新任务记录失败：{err}"))?;
        drop(file);
        fs::rename(&temp, &target)
            .await
            .map_err(|err| format!("保存任务记录失败：{err}"))?;
        Ok::<(), AppError>(())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&temp).await;
    }
    result
}

/// Non-fatal persistence helper: log-style best effort so a disk failure never
/// interrupts a download command.
pub(crate) async fn save_http_tasks_quiet(records: &[HttpTaskRecord]) -> bool {
    match save_http_tasks(records).await {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(count = records.len(), %err, "任务记录保存失败");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{cleanup_temp_files, load_http_tasks, save_http_tasks, HttpTaskRecord};
    use crate::{system::config_dir, tasks::TaskStatus};

    fn sample() -> HttpTaskRecord {
        HttpTaskRecord {
            id: "abc".into(),
            url: "https://example.com/file.zip".into(),
            file_name: "file.zip".into(),
            destination: "C:/Downloads".into(),
            total: 10_000,
            status: TaskStatus::Paused,
            connections: 8,
            validator: Some("\"v1\"".into()),
        }
    }

    #[test]
    fn record_round_trips_through_json() {
        let record = sample();
        let json = serde_json::to_string(&record).unwrap();
        let decoded: HttpTaskRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.id, record.id);
        assert_eq!(decoded.status, TaskStatus::Paused);
        assert_eq!(decoded.connections, 8);
        assert_eq!(decoded.validator.as_deref(), Some("\"v1\""));
    }

    #[test]
    fn record_without_validator_still_loads() {
        // tasks.json written by a version before If-Range support.
        let legacy = r#"{"id":"old","url":"https://example.com/a","fileName":"a","destination":"C:/Downloads","total":1,"status":"paused","connections":8}"#;
        let decoded: HttpTaskRecord = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.id, "old");
        assert_eq!(decoded.validator, None);
    }

    #[tokio::test]
    async fn corrupted_records_are_quarantined_and_tolerated() -> anyhow::Result<()> {
        let dir = config_dir().map_err(anyhow::Error::msg)?;
        let path = dir.join("tasks.json");
        let broken = dir.join("tasks.json.broken");
        let _ = tokio::fs::remove_file(&broken).await;
        save_http_tasks(&[sample()]).await?;
        tokio::fs::write(&path, b"{not valid json").await?;
        assert!(load_http_tasks().await?.is_empty());
        assert_eq!(tokio::fs::read(&broken).await?, b"{not valid json");
        // A subsequent save succeeds cleanly after quarantine.
        save_http_tasks(&[sample()]).await?;
        assert_eq!(load_http_tasks().await?.len(), 1);
        assert!(broken.exists(), "backup must remain for inspection");
        Ok(())
    }

    #[tokio::test]
    async fn stale_temp_files_are_cleaned_up() -> anyhow::Result<()> {
        let dir = config_dir().map_err(anyhow::Error::msg)?;
        let stale = dir.join("tasks-stale.tmp");
        tokio::fs::write(&stale, b"partial").await?;
        cleanup_temp_files(&dir).await;
        assert!(!stale.exists());
        save_http_tasks(&[]).await?;
        assert!(!stale.exists());
        Ok(())
    }
}
