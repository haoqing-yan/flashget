use crate::tasks::DownloadTask;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Events emitted by the core download engine to any UI frontend (native GUI, Tauri, CLI).
#[derive(Clone, Debug)]
pub enum AppEvent {
    DownloadProgress(Box<DownloadTask>),
    ShutdownScheduled(u64),
    ShutdownError(String),
    FirewallWarning(String),
}

impl AppEvent {
    pub fn download_progress(task: DownloadTask) -> Self {
        Self::DownloadProgress(Box::new(task))
    }
}

/// Frontend-agnostic sink for core events.
pub trait EventSink: Send + Sync + 'static {
    fn emit(&self, event: AppEvent);
}

pub type SharedEventSink = Arc<dyn EventSink>;

/// Drops all events. Useful for headless execution and unit tests.
#[derive(Default)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn emit(&self, _event: AppEvent) {}
}

pub fn noop_sink() -> SharedEventSink {
    Arc::new(NoopEventSink)
}

/// Forwards events to an unbounded Tokio channel.
pub struct ChannelEventSink {
    tx: mpsc::UnboundedSender<AppEvent>,
}

impl ChannelEventSink {
    pub fn channel() -> (SharedEventSink, mpsc::UnboundedReceiver<AppEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Arc::new(Self { tx }), rx)
    }
}

impl EventSink for ChannelEventSink {
    fn emit(&self, event: AppEvent) {
        let _ = self.tx.send(event);
    }
}
