use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const PREFS_FILE: &str = "native-prefs.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub destination: String,
    pub connections: usize,
    pub max_concurrent: usize,
    pub download_limit_kib: u32,
}

impl Default for Preferences {
    fn default() -> Self {
        let destination = dirs::download_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            destination,
            connections: 16,
            max_concurrent: 0,
            download_limit_kib: 0,
        }
    }
}

fn prefs_path() -> Option<PathBuf> {
    flashget_core::system::config_dir()
        .ok()
        .map(|dir| dir.join(PREFS_FILE))
}

pub fn load_preferences() -> Preferences {
    let Some(path) = prefs_path() else {
        return Preferences::default();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Preferences::default();
    };
    let mut prefs: Preferences = serde_json::from_str(&raw).unwrap_or_default();
    prefs.connections = prefs.connections.clamp(1, 32);
    prefs.max_concurrent = prefs.max_concurrent.min(64);
    prefs
}

pub fn save_preferences(prefs: &Preferences) -> Result<(), String> {
    let path = prefs_path().ok_or_else(|| "无法确定配置目录".to_owned())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
    }
    let json = serde_json::to_string_pretty(prefs).map_err(|e| format!("序列化配置失败：{e}"))?;
    std::fs::write(path, json).map_err(|e| format!("保存配置失败：{e}"))
}
