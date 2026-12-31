use crate::tasks::model::DownloadTask;
use librqbit::ManagedTorrent;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

pub(crate) fn same_target(a: &std::path::Path, b: &std::path::Path) -> bool {
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        let key = |path: &std::path::Path| {
            path.components()
                .collect::<std::path::PathBuf>()
                .to_string_lossy()
                .to_lowercase()
        };
        key(a) == key(b)
    } else {
        a == b
    }
}

/// The protocol-specific slot behind a task. HTTP and BT differ only here;
/// lifecycle operations dispatch on this enum in one place. Each variant
/// carries its own cancellation token so delete can stop the progress loop.
#[derive(Clone)]
pub enum TaskEngine {
    Http {
        cancellation: CancellationToken,
        /// ETag or Last-Modified captured at probe time. Resumed part requests
        /// send it as `If-Range`; a 200 reply then means the file changed and
        /// the stale parts must be discarded.
        validator: Option<String>,
    },
    Bt {
        handle: Arc<ManagedTorrent>,
        cancellation: CancellationToken,
    },
}

impl TaskEngine {
    pub(crate) fn cancellation(&self) -> &CancellationToken {
        match self {
            Self::Http { cancellation, .. } | Self::Bt { cancellation, .. } => cancellation,
        }
    }
}

pub struct ManagedTask {
    pub info: DownloadTask,
    pub(crate) engine: TaskEngine,
    pub(crate) connections: usize,
    pub(crate) order: u64,
    pub(crate) transfer: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
pub struct TaskStore {
    pub tasks: RwLock<HashMap<String, ManagedTask>>,
    pub(crate) saving_http: tokio::sync::Mutex<()>,
    /// Last serialized HTTP snapshot written to disk, used to skip redundant
    /// full rewrites when no lifecycle field changed.
    pub(crate) persisted_http: tokio::sync::Mutex<Option<(std::path::PathBuf, String)>>,
}
