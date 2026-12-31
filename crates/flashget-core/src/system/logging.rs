//! Process-wide observability. A single global subscriber writes an append-only
//! log file under the config dir so failures survive even in a GUI build with
//! no attached console. The BT timeout counter layer is kept in the same
//! subscriber so librqbit's timeout diagnostics continue to work.

use crate::bt_metrics::TimeoutLayer;
use crate::system::config_dir;
use std::{
    fs::{File, OpenOptions},
    path::PathBuf,
    sync::OnceLock,
};
use tracing_subscriber::{
    filter::LevelFilter,
    layer::{Layer, SubscriberExt},
    util::SubscriberInitExt,
    Registry,
};

const LOG_FILE: &str = "flashget.log";
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
static ACTIVE_LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Path of the active log file. Exposed so the Tauri shell can open it from a
/// command; falls back to the configured location when logging is not installed.
pub fn log_file_path() -> Option<PathBuf> {
    ACTIVE_LOG_PATH
        .get()
        .cloned()
        .or_else(|| config_dir().ok().map(|dir| dir.join(LOG_FILE)))
}

/// Install the global subscriber. Must be called once, before any work starts.
/// Returns an error if the log file cannot be opened or a subscriber is already
/// installed, so startup can surface the problem instead of silently losing
/// all diagnostics.
pub fn init() -> Result<(), String> {
    let path = config_dir()?.join(LOG_FILE);
    let file = open_log_file(&path)?;

    rotate_if_needed(&path, &file)?;

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(file)
        .with_ansi(false)
        .compact()
        .with_filter(LevelFilter::INFO);

    Registry::default()
        .with(TimeoutLayer)
        .with(file_layer)
        .try_init()
        .map_err(|error| format!("初始化日志订阅失败：{error}"))?;
    let _ = ACTIVE_LOG_PATH.set(path);
    Ok(())
}

fn open_log_file(path: &std::path::Path) -> Result<File, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("无法创建日志目录 {}: {error}", parent.display()))?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("无法打开日志文件 {}: {error}", path.display()))
}

/// Keep the hot log bounded: once it crosses the cap, move it to a `.old`
/// sidecar on the next launch. Rotation happens at startup only, so a running
/// download never blocks on file juggling.
fn rotate_if_needed(path: &std::path::Path, file: &File) -> Result<(), String> {
    let size = file
        .metadata()
        .map(|meta| meta.len())
        .map_err(|error| format!("无法读取日志文件大小：{error}"))?;
    if size <= MAX_LOG_BYTES {
        return Ok(());
    }
    let old = path.with_extension("log.old");
    std::fs::rename(path, &old).map_err(|error| format!("无法轮转日志文件：{error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn creates_missing_config_directory_before_opening_log() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("flashget-log-test-{}-{unique}", std::process::id()));
        let path = root.join("nested").join(LOG_FILE);

        let file = open_log_file(&path).expect("log file opens on first launch");

        drop(file);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reports_the_active_log_path() {
        let path = log_file_path().expect("log path resolves");
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some(LOG_FILE));
        assert_eq!(path.parent(), config_dir().ok().as_deref());
    }
}
