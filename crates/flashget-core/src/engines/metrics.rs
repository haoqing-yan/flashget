use librqbit::ManagedTorrent;
use serde::Serialize;
use std::{
    collections::HashMap,
    num::NonZeroU32,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};
#[cfg(test)]
use tracing::Subscriber;
use tracing::{
    field::{Field, Visit},
    span::{Attributes, Id},
    Event, Metadata, Span,
};
#[cfg(test)]
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::{layer::Context, registry::LookupSpan, Layer, Registry};

pub fn upload_bps(kib: u32) -> Result<Option<NonZeroU32>, String> {
    // The engine must be able to acquire one full 16 KiB block at once.
    match kib {
        0 => Ok(None),
        16..=4194303 => Ok(NonZeroU32::new(kib * 1024)),
        _ => Err("请输入 16–4194303 KiB/s，或填 0 取消限速".into()),
    }
}

#[derive(Default)]
struct Timeouts {
    connect: AtomicU64,
    io: AtomicU64,
}
pub(crate) struct TimeoutLayer;
#[derive(Default)]
struct Reason {
    connect: bool,
    io: bool,
}
impl Visit for Reason {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() != "message" {
            return;
        }
        let text = format!("{value:?}");
        if text.starts_with("error managing peer:") && text.contains("timeout at ") {
            self.connect = text.contains("error connecting:");
            self.io = !self.connect;
        }
    }
}

// librqbit 8.1.1 reports explicit deadline errors only through tracing. Keep
// counters on the owning span so reused task IDs cannot inherit old events.
impl Layer<Registry> for TimeoutLayer {
    fn enabled(&self, meta: &Metadata<'_>, _: Context<'_, Registry>) -> bool {
        // Global gate: keep file logging, the torrent span chain and timeout events.
        *meta.level() <= tracing::Level::INFO
            || (meta.is_span()
                && matches!(
                    meta.name(),
                    "torrent" | "manage_peer" | "manage_incoming_peer"
                ))
            || (*meta.level() == tracing::Level::DEBUG
                && meta.target() == "librqbit::torrent_state::live")
    }
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, Registry>) {
        if attrs.metadata().name() == "torrent" {
            if let Some(span) = ctx.span(id) {
                span.extensions_mut().insert(Timeouts::default());
            }
        }
    }
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, Registry>) {
        if event.metadata().target() != "librqbit::torrent_state::live"
            || *event.metadata().level() != tracing::Level::DEBUG
        {
            return;
        }
        let mut reason = Reason::default();
        event.record(&mut reason);
        if !(reason.connect || reason.io) {
            return;
        }
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope {
                if let Some(t) = span.extensions().get::<Timeouts>() {
                    if reason.connect { &t.connect } else { &t.io }.fetch_add(1, Relaxed);
                    break;
                }
            }
        }
    }
}
/// Public entry point kept for examples. Installs the process-wide subscriber.
pub fn init() -> Result<(), String> {
    crate::system::logging::init()
}

#[cfg(test)]
fn subscriber() -> impl Subscriber + Send + Sync {
    Registry::default().with(TimeoutLayer)
}
fn counts(span: &Span) -> Option<(u64, u64)> {
    span.with_subscriber(|(id, dispatch)| {
        let s = dispatch.downcast_ref::<Registry>()?.span(id)?;
        let ext = s.extensions();
        let t = ext.get::<Timeouts>()?;
        Some((t.connect.load(Relaxed), t.io.load(Relaxed)))
    })?
}

#[derive(Default, Clone, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BtStats {
    pub joined: u64,
    pub left: u64,
    pub active: usize,
    pub timeouts: Option<(u64, u64)>,
    pub upload_speed: u64,
    pub restored: bool,
    pub idle_seconds: u64,
    pub reconnects: u32,
    pub info_hash: String,
}
#[derive(Default)]
pub struct PeerMeter {
    last: HashMap<String, u64>,
    pub stats: BtStats,
}
impl PeerMeter {
    fn observe(&mut self, peers: impl IntoIterator<Item = (impl Into<String>, u64)>) {
        let mut next = HashMap::new();
        self.stats.active = 0;
        for (key, bytes) in peers {
            let key = key.into();
            match self.last.remove(&key) {
                None => self.stats.joined += 1,
                Some(old) if bytes > old => self.stats.active += 1,
                _ => {}
            }
            next.insert(key, bytes);
        }
        self.stats.left += self.last.len() as u64;
        self.last = next;
    }
    pub fn sample(&mut self, handle: &ManagedTorrent) {
        if let Some(live) = handle.live() {
            let snapshot = live.per_peer_stats_snapshot(Default::default());
            self.observe(
                snapshot
                    .peers
                    .into_iter()
                    .map(|(addr, p)| (addr, p.counters.fetched_bytes)),
            );
        } else {
            self.reset_live();
        }
        self.stats.timeouts = counts(&handle.shared().span);
    }
    pub fn reset_live(&mut self) {
        self.last.clear();
        self.stats.active = 0;
        self.stats.upload_speed = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct CaptureLayer(std::sync::Arc<std::sync::Mutex<Vec<tracing::Level>>>);

    impl<S> Layer<S> for CaptureLayer
    where
        S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
    {
        fn enabled(&self, _: &tracing::Metadata<'_>, _: Context<'_, S>) -> bool {
            true
        }

        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            self.0.lock().unwrap().push(*event.metadata().level());
        }
    }

    #[test]
    fn timeout_layer_does_not_block_other_subscriber_layers() {
        let capture = CaptureLayer::default();
        let subscriber = Registry::default().with(TimeoutLayer).with(capture.clone());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("应用启动");
        });
        assert_eq!(*capture.0.lock().unwrap(), vec![tracing::Level::INFO]);
    }

    #[test]
    fn perf_skips_unrelated_per_block_tracing() {
        let file = tracing_subscriber::fmt::layer()
            .with_writer(std::io::sink)
            .with_filter(tracing_subscriber::filter::LevelFilter::INFO);
        tracing::subscriber::with_default(
            Registry::default().with(TimeoutLayer).with(file),
            || {
                let started = std::time::Instant::now();
                for block in 0..100_000 {
                    tracing::trace!(target: "librqbit::torrent_state::live", block, "received block");
                }
                eprintln!("100k trace events: {:?}", started.elapsed());
                assert!(
                    !tracing::enabled!(target: "librqbit::torrent_state::live", tracing::Level::TRACE)
                );
                assert!(!tracing::enabled!(target: "hyper::proto", tracing::Level::DEBUG));
                assert!(
                    tracing::enabled!(target: "librqbit::torrent_state::live", tracing::Level::DEBUG)
                );
                assert!(tracing::enabled!(tracing::Level::INFO));
            },
        );
    }

    #[test]
    fn tracks_replacements_even_with_constant_live_count() {
        let mut meter = PeerMeter::default();
        meter.observe([("a", 3), ("b", 0)]);
        meter.observe([("a", 8), ("c", 0)]);
        assert_eq!(
            (meter.stats.joined, meter.stats.left, meter.stats.active),
            (3, 1, 1)
        );
        meter.observe([("a", 8), ("c", 0)]);
        assert_eq!(meter.stats.active, 0);
    }

    #[test]
    fn timeout_attribution_is_per_torrent() {
        tracing::subscriber::with_default(subscriber(), || {
            let first = tracing::error_span!(target: "librqbit::session", "torrent", id=1);
            let second = tracing::error_span!(target: "librqbit::session", "torrent", id=2);
            let _guard = first.enter();
            tracing::debug!(target: "librqbit::torrent_state::live", "error managing peer: error connecting: timeout at 8s");
            tracing::debug!(target: "librqbit::torrent_state::live", "error managing peer: connection refused");
            tracing::debug!(target: "librqbit::torrent_state::live", "error managing peer: error reading message: timeout at 30s");
            assert_eq!(counts(&first), Some((1, 1)));
            assert_eq!(counts(&second), Some((0, 0)));
        });
    }

    #[tokio::test]
    async fn upload_limit_changes_without_throttling_download() {
        use librqbit::limits::{Limits, LimitsConfig};
        use std::time::Duration;
        let limits = Limits::new(LimitsConfig::default());
        let block = NonZeroU32::new(16384).unwrap();
        let deadline = Duration::from_millis(100);
        limits.set_upload_bps(upload_bps(16).unwrap());
        limits.prepare_for_upload(block).await.unwrap();
        assert!(
            tokio::time::timeout(deadline, limits.prepare_for_upload(block))
                .await
                .is_err()
        );
        tokio::time::timeout(deadline, limits.prepare_for_download(block))
            .await
            .unwrap()
            .unwrap();
        limits.set_upload_bps(upload_bps(0).unwrap());
        tokio::time::timeout(deadline, limits.prepare_for_upload(block))
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn validates_upload_quota() {
        assert_eq!(upload_bps(0).unwrap(), None);
        assert!(upload_bps(15).is_err());
        assert_eq!(upload_bps(16).unwrap().unwrap().get(), 16384);
        assert!(upload_bps(u32::MAX).is_err());
    }
}
