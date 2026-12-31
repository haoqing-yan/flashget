//! Windows Firewall self-check and one-click inbound allow helper. Without an
//! inbound allow rule, BT peers cannot connect to us; outbound-only
//! participation crawls even when the engine is healthy. Detection is
//! best-effort: any failure is silent and never blocks startup.

use crate::events::{AppEvent, SharedEventSink};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Emit `FirewallWarning` when no enabled inbound allow rule matches our
/// executable. Runs on a background thread; never blocks the caller.
pub fn warn_if_firewall_blocks_inbound(sink: &SharedEventSink) {
    #[cfg(target_os = "windows")]
    {
        let Some(program) = std::env::current_exe().ok().and_then(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        }) else {
            return;
        };
        let sink = sink.clone();
        std::thread::spawn(move || {
            if has_inbound_allow_rule(&program) == Some(true) {
                return;
            }
            tracing::warn!(
                program = %program,
                "Windows 防火墙未放行本程序入站连接，BT 下载速度会明显变慢"
            );
            let message = format!(
                "系统防火墙未放行“{program}”的入站连接，BT 下载会明显变慢。可点击右侧“一键放行”通过系统授权自动添加规则。"
            );
            sink.emit(AppEvent::FirewallWarning(message));
        });
    }
    #[cfg(not(target_os = "windows"))]
    {
        // No self-check on other platforms; keep the signature uniform so
        // callers do not need a cfg of their own.
        let _ = sink;
    }
}

/// Prompt for Windows UAC elevation and add an inbound Windows Firewall allow
/// rule for the currently running executable. Blocking; call from a background
/// thread or `spawn_blocking`.
pub fn allow_inbound_in_firewall() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
        let exe_str = exe.to_string_lossy();
        let stem = exe
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "FlashGet".to_owned());

        // Single-quoted PowerShell literal: only single quotes need doubling.
        let escaped_exe = exe_str.replace('\'', "''");
        let escaped_stem = stem.replace('\'', "''");
        let netsh_args = format!(
            "advfirewall firewall add rule name=\"FlashGet ({escaped_stem})\" dir=in action=allow program=\"{escaped_exe}\" enable=yes profile=any"
        );
        let script = format!(
            "$ErrorActionPreference = 'Stop'; \
             $p = Start-Process -FilePath 'netsh.exe' -Verb RunAs -WindowStyle Hidden -PassThru -Wait -ArgumentList '{netsh_args}'; \
             exit $p.ExitCode"
        );

        let output = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("无法启动系统授权流程：{e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("canceled")
                || stderr.contains("cancelled")
                || stderr.contains("取消")
            {
                return Err("已取消管理员授权，未添加防火墙规则".to_owned());
            }
            return Err("未能完成防火墙授权，请重试或在 Windows 防火墙中手动放行".to_owned());
        }

        if has_inbound_allow_rule(&stem) == Some(true) {
            tracing::info!(program = %exe_str, "已通过一键放行添加 Windows 防火墙入站规则");
            Ok(())
        } else {
            Err("授权已执行但未检测到生效规则，请检查 Windows 防火墙设置".to_owned())
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

/// `Some(true)` when an enabled inbound allow rule matches `program`,
/// `Some(false)` when detection ran and found none, `None` when detection
/// itself failed. Only stdout from our own PowerShell pipeline is parsed.
#[cfg(target_os = "windows")]
fn has_inbound_allow_rule(program: &str) -> Option<bool> {
    use std::os::windows::process::CommandExt;

    let pattern = program.replace('\'', "''");
    let script = format!(
        "Get-NetFirewallApplicationFilter -Program '*{pattern}*' -ErrorAction SilentlyContinue | \
         ForEach-Object {{ $_ | Get-NetFirewallRule }} | \
         Where-Object {{ $_.Enabled -eq 'True' -and $_.Direction -eq 'Inbound' -and $_.Action -eq 'Allow' }} | \
         Measure-Object | Select-Object -ExpandProperty Count"
    );
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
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
