//! Windows Firewall self-check. Without an inbound allow rule, BT peers
//! cannot connect to us; outbound-only participation crawls even when the
//! engine is healthy. Detection is best-effort: any failure is silent and
//! never blocks startup.

/// Emit `firewall-warning` when no enabled inbound allow rule matches our
/// executable. Runs on a background thread; never blocks the caller.
pub(crate) fn warn_if_firewall_blocks_inbound(app: &tauri::AppHandle<impl tauri::Runtime>) {
    #[cfg(target_os = "windows")]
    {
        use tauri::Emitter;
        let Some(program) = std::env::current_exe().ok().and_then(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        }) else {
            return;
        };
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if has_inbound_allow_rule(&program) == Some(true) {
                return;
            }
            tracing::warn!(
                program = %program,
                "Windows 防火墙未放行本程序入站连接，BT 下载速度会明显变慢"
            );
            let message = format!(
                "系统防火墙未放行“{program}”的入站连接，BT 下载会明显变慢。请在 Windows 防火墙中允许本程序，或重新运行安装程序以自动添加规则。"
            );
            if let Err(error) = app.emit("firewall-warning", message) {
                tracing::warn!(%error, "发送防火墙告警事件失败");
            }
        });
    }
    #[cfg(not(target_os = "windows"))]
    {
        // No self-check on other platforms; keep the signature uniform so
        // callers do not need a cfg of their own.
        let _ = app;
    }
}

/// `Some(true)` when an enabled inbound allow rule matches `program`,
/// `Some(false)` when detection ran and found none, `None` when detection
/// itself failed. Only stdout from our own PowerShell pipeline is parsed.
#[cfg(target_os = "windows")]
fn has_inbound_allow_rule(program: &str) -> Option<bool> {
    let pattern = program.replace('\'', "''");
    let script = format!(
        "Get-NetFirewallApplicationFilter -Program '*{pattern}*' -ErrorAction SilentlyContinue | \
         ForEach-Object {{ $_ | Get-NetFirewallRule }} | \
         Where-Object {{ $_.Enabled -eq 'True' -and $_.Direction -eq 'Inbound' -and $_.Action -eq 'Allow' }} | \
         Measure-Object | Select-Object -ExpandProperty Count"
    );
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()
        .ok()
        .map(|count| count > 0)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::has_inbound_allow_rule;

    #[test]
    fn detection_runs_and_reports_missing_rule_for_random_program() {
        // A name that cannot exist as a rule must report false, not error.
        assert_eq!(has_inbound_allow_rule("no-such-flashget-rule"), Some(false));
    }
}
