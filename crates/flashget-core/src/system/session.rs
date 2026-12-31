use librqbit::{
    dht::PersistentDhtConfig, limits::LimitsConfig, ManagedTorrent, PeerConnectionOptions, Session,
    SessionOptions, SessionPersistenceConfig,
};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, RwLock};

pub const TRACKER_REFRESH_INTERVAL: Duration = Duration::from_secs(3 * 60);
// Probed live via UDP tracker connect (BEP-15) on 2026-12-23. The dead
// publictracker.xyz was removed; three live replacements were added.
const PUBLIC_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.wildkat.net:6969/announce",
    "udp://tracker.tryhackx.org:6969/announce",
    "udp://tracker.qu.ax:6969/announce",
    "udp://tracker.peerfect.org:6969/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://tracker.bittor.pw:1337/announce",
    "udp://tracker.gmi.gd:6969/announce",
];

/// Owns the BT session and its serialized mutation lock. All session-level
/// changes pass through `changes` so pause/resume/delete cannot race session
/// creation or upload-limit updates.
#[derive(Default)]
pub(crate) struct BtSession {
    pub(crate) torrents: RwLock<HashMap<String, Arc<ManagedTorrent>>>,
    pub(crate) session: Mutex<Option<Arc<Session>>>,
    /// Serializes BT session initialization; `session` itself is only held for
    /// short clone/store operations so slow startups never block task control.
    pub(crate) creating: Mutex<()>,
    pub(crate) changes: Mutex<()>,
    pub(crate) resolving: RwLock<()>,
    pub(crate) discovery: DiscoveryQueue,
    pub(crate) upload_kib: Mutex<Option<u32>>,
}

// Register before waiting for a slot, so duplicates never occupy the queue.
// A dropped future (including cancellation) must release both reservations.
pub(crate) struct DiscoveryQueue {
    hashes: std::sync::Mutex<HashSet<String>>,
    slots: tokio::sync::Semaphore,
}

impl Default for DiscoveryQueue {
    fn default() -> Self {
        Self {
            hashes: Default::default(),
            slots: tokio::sync::Semaphore::new(4),
        }
    }
}

pub(crate) struct Reservation<'a>(&'a DiscoveryQueue, &'a str);

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.0
            .hashes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(self.1);
    }
}

impl DiscoveryQueue {
    pub(crate) async fn acquire<'a>(
        &'a self,
        hash: &'a str,
    ) -> crate::error::AppResult<(Reservation<'a>, tokio::sync::SemaphorePermit<'a>)> {
        use crate::error::AppError;
        if !self
            .hashes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hash.to_owned())
        {
            return Err(AppError::InvalidInput(
                "该磁力任务已在排队或解析中，请勿重复添加".into(),
            ));
        }
        let reservation = Reservation(self, hash);
        let slot = self
            .slots
            .acquire()
            .await
            .map_err(|_| AppError::Torrent("解析队列已关闭".into()))?;
        Ok((reservation, slot))
    }
}

pub fn bt_options(config_dir: &Path, kib: u32) -> Result<SessionOptions, String> {
    use crate::bt_metrics::upload_bps;

    Ok(SessionOptions {
        ratelimits: LimitsConfig {
            upload_bps: upload_bps(kib)?,
            download_bps: None,
        },
        disable_dht_persistence: false,
        dht_config: Some(PersistentDhtConfig {
            dump_interval: Some(Duration::from_secs(5 * 60)),
            config_filename: Some(config_dir.join("dht.json")),
        }),
        listen_port_range: Some(49152..49162),
        enable_upnp_port_forwarding: true,
        fastresume: true,
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(config_dir.join("session")),
        }),
        defer_writes_up_to: Some(256),
        concurrent_init_limit: Some(4),
        peer_opts: Some(PeerConnectionOptions {
            connect_timeout: Some(Duration::from_secs(8)),
            read_write_timeout: Some(Duration::from_secs(30)),
            keep_alive_interval: None,
        }),
        trackers: public_trackers(),
        ..Default::default()
    })
}

fn public_trackers() -> HashSet<url::Url> {
    PUBLIC_TRACKERS
        .iter()
        .filter_map(|tracker| url::Url::parse(tracker).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{public_trackers, PUBLIC_TRACKERS};

    #[test]
    fn parses_all_public_trackers() {
        assert_eq!(public_trackers().len(), PUBLIC_TRACKERS.len());
    }
}
