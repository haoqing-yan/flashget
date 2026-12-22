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
const PUBLIC_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://tracker.publictracker.xyz:6969/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.wildkat.net:6969/announce",
    "udp://tracker.tryhackx.org:6969/announce",
    "udp://tracker.qu.ax:6969/announce",
    "udp://tracker.peerfect.org:6969/announce",
];

/// Owns the BT session and its serialized mutation lock. All session-level
/// changes pass through `changes` so pause/resume/delete cannot race session
/// creation or upload-limit updates.
#[derive(Default)]
pub(crate) struct BtSession {
    pub(crate) torrents: RwLock<HashMap<String, Arc<ManagedTorrent>>>,
    pub(crate) session: Mutex<Option<Arc<Session>>>,
    pub(crate) changes: Mutex<()>,
    pub(crate) upload_kib: Mutex<Option<u32>>,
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
