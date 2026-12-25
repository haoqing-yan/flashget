pub(crate) mod lifecycle;
pub(crate) mod model;
pub(crate) mod persistence;
pub(crate) mod scheduler;
pub(crate) mod status;
pub(crate) mod store;

pub(crate) use model::{DownloadTask, TargetProbe, TorrentFileInfo, TorrentMetadata};
pub(crate) use persistence::HttpTaskRecord;
pub(crate) use status::TaskStatus;
pub(crate) use store::{ManagedTask, TaskEngine, TaskStore};
