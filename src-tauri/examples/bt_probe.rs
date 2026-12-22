use flashget_lib::{
    bt_metrics::{self, PeerMeter},
    bt_options, TRACKER_REFRESH_INTERVAL,
};
use librqbit::{AddTorrent, AddTorrentOptions, Session};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or_else(|| {
        anyhow::anyhow!("bt_probe FILE.torrent [seconds] [upload_kib] [baseline]")
    })?;
    let seconds: u64 = args.next().unwrap_or_else(|| "60".into()).parse()?;
    anyhow::ensure!((1..=600).contains(&seconds), "duration must be 1..600 s");
    let limit = args.next().unwrap_or_else(|| "512".into()).parse()?;
    let baseline = args.next().as_deref() == Some("baseline");
    let bytes = tokio::fs::read(path).await?;
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/bt-bench");
    tokio::fs::create_dir_all(&base).await?;
    let temp = tempfile::Builder::new().prefix("probe-").tempdir_in(base)?;
    let root = temp.path().to_path_buf();
    let _ = bt_metrics::init();
    let mut options = bt_options(&root, limit).map_err(anyhow::Error::msg)?;
    options.enable_upnp_port_forwarding = false;
    if baseline {
        options.peer_opts = None;
    }
    let session = Session::new_with_opts(root.join("data"), options).await?;
    let started = Instant::now();
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(bytes),
            Some(AddTorrentOptions {
                force_tracker_interval: Some(TRACKER_REFRESH_INTERVAL),
                ..Default::default()
            }),
        )
        .await?
        .into_handle()
        .ok_or_else(|| anyhow::anyhow!("missing torrent handle"))?;
    println!(
        "hash={} limit={} KiB/s baseline={baseline} listen={:?} dir={}",
        handle.info_hash().as_string(),
        limit,
        session.tcp_listen_port(),
        root.display()
    );
    let mut meter = PeerMeter::default();
    let mut last = 0;
    let mut quiet = 0;
    let mut longest = 0;
    for tick in 1..=seconds {
        tokio::time::sleep_until((started + Duration::from_secs(tick)).into()).await;
        let s = handle.stats();
        if let Some(err) = s.error {
            session.stop().await;
            anyhow::bail!("{err}");
        }
        meter.sample(&handle);
        let live = s.live.as_ref();
        let fetched = live.map_or(0, |l| l.snapshot.fetched_bytes);
        if last > 0 && fetched == last {
            quiet += 1;
        } else {
            quiet = 0;
        }
        longest = longest.max(quiet);
        last = fetched;
        // During initialization progress_bytes is scanned disk space, not received data.
        let verified = if live.is_some() || s.finished {
            s.progress_bytes
        } else {
            0
        };
        let end = tick == seconds || s.finished || verified >= 512 * 1024 * 1024;
        if tick == 1 || tick % 10 == 0 || end {
            let elapsed = started.elapsed().as_secs_f64();
            let peers = live.map(|l| (l.snapshot.peer_stats.live, l.snapshot.peer_stats.seen));
            let mean = verified as f64 / elapsed / 1048576.;
            println!(
                "{elapsed:.2}s {:?} verified={verified} up={} mean={mean:.3}MiB/s peers={peers:?} \
                 active={} joined={} left={} timeouts={:?} max_stall={longest}s",
                s.state,
                s.uploaded_bytes,
                meter.stats.active,
                meter.stats.joined,
                meter.stats.left,
                meter.stats.timeouts,
            );
        }
        if end {
            break;
        }
    }
    session.stop().await;
    Ok(())
}
