use flashget_core::{DownloadTask, TaskStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    Http,
    Magnet,
}

#[derive(Clone, Debug)]
pub struct ParsedLink {
    pub line: usize,
    pub source: String,
    pub kind: LinkKind,
}

pub fn split_links(raw: &str) -> Vec<ParsedLink> {
    raw.lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let lower = trimmed.to_ascii_lowercase();
            let kind = if lower.starts_with("magnet:") {
                LinkKind::Magnet
            } else {
                LinkKind::Http
            };
            Some(ParsedLink {
                line: idx + 1,
                source: trimmed.to_owned(),
                kind,
            })
        })
        .collect()
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes == 0 {
        return "0 B".to_owned();
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

pub fn format_speed(bytes_per_sec: u64) -> String {
    if bytes_per_sec == 0 {
        "0 B/s".to_owned()
    } else {
        format!("{}/s", format_bytes(bytes_per_sec))
    }
}

pub fn format_eta(seconds: Option<u64>) -> String {
    let Some(secs) = seconds else {
        return "--".to_owned();
    };
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

pub fn status_label(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Queued => "排队中",
        TaskStatus::Checking => "校验中",
        TaskStatus::Downloading => "下载中",
        TaskStatus::Paused => "已暂停",
        TaskStatus::Completed => "已完成",
        TaskStatus::Failed => "失败",
    }
}

pub fn source_link(task: &DownloadTask) -> String {
    if let Some(bt) = &task.bt {
        if task.url.to_ascii_lowercase().starts_with("magnet:") {
            task.url.clone()
        } else {
            format!("magnet:?xt=urn:btih:{}", bt.info_hash)
        }
    } else {
        task.url.clone()
    }
}

pub fn can_pause(status: TaskStatus) -> bool {
    matches!(status, TaskStatus::Queued | TaskStatus::Downloading)
}

pub fn can_resume(status: TaskStatus) -> bool {
    matches!(status, TaskStatus::Paused | TaskStatus::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_mixed_http_and_magnet_links() {
        let items = split_links("  https://example.com/a.zip \n\n magnet:?xt=urn:btih:abc \n");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, LinkKind::Http);
        assert_eq!(items[0].line, 1);
        assert_eq!(items[1].kind, LinkKind::Magnet);
        assert_eq!(items[1].line, 3);
    }

    #[test]
    fn formats_bytes_and_eta() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(format_eta(None), "--");
        assert_eq!(format_eta(Some(65)), "1m 05s");
        assert_eq!(format_eta(Some(3665)), "1h 01m");
    }
}
