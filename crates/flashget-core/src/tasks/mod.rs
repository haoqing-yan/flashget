pub mod lifecycle;
pub mod model;
pub(crate) mod persistence;
pub mod scheduler;
pub mod status;
pub mod store;

pub use model::{unix_now_millis, DownloadTask, TargetProbe, TorrentFileInfo, TorrentMetadata};
pub(crate) use persistence::HttpTaskRecord;
pub use status::TaskStatus;
pub use store::{ManagedTask, TaskEngine, TaskStore};
