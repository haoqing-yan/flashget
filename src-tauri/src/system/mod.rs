pub(crate) mod firewall;
pub(crate) mod logging;
pub(crate) mod session;
pub(crate) mod shutdown;

pub(crate) use firewall::warn_if_firewall_blocks_inbound;
pub(crate) use session::BtSession;
pub(crate) use shutdown::Shutdown;
pub(crate) use shutdown::{cancel_pending_shutdown, schedule_shutdown_if_ready};

pub use session::{bt_options, TRACKER_REFRESH_INTERVAL};

use std::path::PathBuf;

#[cfg(test)]
pub(crate) fn config_dir() -> Result<PathBuf, String> {
    thread_local! { static ROOT: tempfile::TempDir = tempfile::tempdir().expect("test config"); }
    Ok(ROOT.with(|dir| dir.path().to_owned()))
}

#[cfg(not(test))]
pub(crate) fn config_dir() -> Result<PathBuf, String> {
    dirs::config_dir()
        .map(|p| p.join("flashget"))
        .ok_or_else(|| "无法确定应用配置目录".into())
}
