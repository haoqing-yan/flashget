use crate::{
    error::{AppError, AppResult},
    system::config_dir,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::fs;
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

fn records_path() -> AppResult<PathBuf> {
    Ok(config_dir()?.join("tasks.json"))
}

pub(crate) async fn load_http_tasks() -> AppResult<Vec<HttpTaskRecord>> {
    let path = records_path()?;
    let text = match fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(AppError::Config(format!("读取任务记录失败：{err}"))),
    };
    serde_json::from_str(&text).map_err(|err| AppError::caused("任务记录格式无效", err))
}

pub(crate) async fn save_http_tasks(records: &[HttpTaskRecord]) -> AppResult<()> {
    let dir = config_dir()?;
    fs::create_dir_all(&dir)
        .await
        .map_err(|err| format!("无法创建配置目录：{err}"))?;
    let target = records_path()?;
    let temp = dir.join(format!("tasks-{}.tmp", Uuid::new_v4()));
    let json = serde_json::to_string_pretty(records)
        .map_err(|err| format!("序列化任务记录失败：{err}"))?;
    fs::write(&temp, json)
        .await
        .map_err(|err| format!("写入任务记录失败：{err}"))?;
    fs::rename(&temp, &target)
        .await
        .map_err(|err| format!("保存任务记录失败：{err}"))?;
    Ok(())
}

/// Non-fatal persistence helper: log-style best effort so a disk failure never
/// interrupts a download command.
pub(crate) async fn save_http_tasks_quiet(records: &[HttpTaskRecord]) {
    if let Err(err) = save_http_tasks(records).await {
        tracing::warn!(count = records.len(), %err, "任务记录保存失败");
    }
}

#[cfg(test)]
mod tests {
    use super::HttpTaskRecord;
    use crate::tasks::TaskStatus;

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
}
