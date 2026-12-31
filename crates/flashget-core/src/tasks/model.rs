use crate::{bt_metrics::BtStats, tasks::TaskStatus};
use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};

/// Unix milliseconds, used to give tasks a stable creation order.
pub fn unix_now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadTask {
    pub id: String,
    pub url: String,
    pub file_name: String,
    pub destination: String,
    pub downloaded: u64,
    pub total: u64,
    pub speed: u64,
    pub eta_seconds: Option<u64>,
    pub peers_connected: usize,
    pub peers_seen: usize,
    pub bt: Option<BtStats>,
    pub status: TaskStatus,
    pub error: Option<String>,
    /// Creation timestamp (Unix milliseconds). Zero for tasks restored from
    /// legacy records that did not store it.
    #[serde(default)]
    pub created_at: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetProbe {
    pub probe_id: String,
    pub file_name: String,
    pub exists: bool,
    pub suggested_name: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TorrentFileInfo {
    pub path: String,
    pub length: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TorrentMetadata {
    pub name: String,
    pub info_hash: String,
    pub total_size: u64,
    pub piece_length: u64,
    pub piece_count: usize,
    pub trackers: Vec<String>,
    pub files: Vec<TorrentFileInfo>,
    pub source_path: String,
}
