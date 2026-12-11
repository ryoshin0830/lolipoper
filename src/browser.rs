//! Opening the Lolipop! AI Gateway console in the user's browser (no shell interpolation).

use crate::gateway;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Validates a console account / project / operation ID (`^[A-Za-z0-9_-]{1,64}$`).
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Builds the console URL on the fixed production origin (`https://ai-gateway.lolipop.jp`).
pub fn console_url(account_id: Option<&str>, tokens_page: bool) -> String {
    match account_id.filter(|id| is_valid_id(id)) {
        Some(id) if tokens_page => format!("{}/accounts/{id}/tokens", gateway::BASE_URL),
        Some(id) => format!("{}/accounts/{id}", gateway::BASE_URL),
        None => gateway::BASE_URL.to_string(),
    }
}

/// Returns candidate OS browser launcher executables in priority order.
pub fn browser_commands(os: &str, is_wsl: bool) -> &'static [&'static str] {
    match os {
        "macos" => &["/usr/bin/open"],
        "linux" if is_wsl => &["wslview", "explorer.exe"],
        _ => &["xdg-open"],
    }
}

fn detect_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some_and(|v| !v.is_empty())
        || std::fs::read_to_string("/proc/version").is_ok_and(|v| {
            let lower = v.to_ascii_lowercase();
            lower.contains("microsoft") || lower.contains("wsl")
        })
}

fn is_safe_console_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix(gateway::BASE_URL) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let Some(after) = rest.strip_prefix("/accounts/") else {
        return false;
    };
    let id = after.strip_suffix("/tokens").unwrap_or(after);
    is_valid_id(id)
}

fn open_with_commands(url: &str, cmds: &[&str]) -> Result<(), String> {
    if !is_safe_console_url(url) {
        return Err("invalid console URL".into());
    }
    let mut last_err = String::from("no browser launcher available");
    for bin in cmds {
        match Command::new(bin)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                // Poll briefly so immediate failures (headless/SSH/non-zero exit) surface as a
                // copyable URL toast, while a blocking launcher (e.g. xdg-open) never freezes TUI.
                let deadline = Instant::now() + Duration::from_millis(800);
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) if status.success() => return Ok(()),
                        Ok(Some(status)) => {
                            last_err = format!("{bin} exited with {status}");
                            break;
                        }
                        Ok(None) if Instant::now() >= deadline => return Ok(()),
                        Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                        Err(e) => {
                            last_err = e.to_string();
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                last_err = format!("{bin}: {e}");
            }
        }
    }
    Err(last_err)
}

/// Opens `url` in the OS browser without invoking a shell.
pub fn open_in_browser(url: &str) -> Result<(), String> {
    if !is_safe_console_url(url) {
        return Err("invalid console URL".into());
    }
    let cmds = browser_commands(std::env::consts::OS, detect_wsl());
    #[cfg(debug_assertions)]
    if let Ok(target) = std::env::var("LOLIPOPER_DEBUG_BROWSER_LOG") {
        let trimmed = target.trim();
        if trimmed == "FAIL" {
            return Err("debug simulated failure".into());
        }
        if !trimmed.is_empty() {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(trimmed)
                .map_err(|e| e.to_string())?;
            writeln!(f, "{} {url}", cmds[0]).map_err(|e| e.to_string())?;
            return Ok(());
        }
    }
    open_with_commands(url, cmds)
}

/// Opens the console URL and returns a localized `(toast_message, is_error)` pair.
pub fn open_console_toast(account_id: Option<&str>, tokens_page: bool, ja: bool) -> (String, bool) {
    let url = console_url(account_id, tokens_page);
    match open_in_browser(&url) {
        Ok(()) => (
            if ja {
                "✓ コンソールをブラウザーで開きました"
            } else {
                "✓ Opened console in browser"
            }
            .into(),
            false,
        ),
        Err(_) => {
            let prefix = if ja {
                "開けませんでした"
            } else {
                "Could not open browser"
            };
            (format!("{prefix}:\n{url}"), true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_url_rules_and_validation() {
        assert_eq!(console_url(None, false), "https://ai-gateway.lolipop.jp");
        assert_eq!(console_url(None, true), "https://ai-gateway.lolipop.jp");
        assert_eq!(
            console_url(Some("acc_01JXYZ-9"), false),
            "https://ai-gateway.lolipop.jp/accounts/acc_01JXYZ-9"
        );
        assert_eq!(
            console_url(Some("acc_01JXYZ-9"), true),
            "https://ai-gateway.lolipop.jp/accounts/acc_01JXYZ-9/tokens"
        );
        // Invalid account IDs fall back to the top URL.
        for bad in ["", "../etc", "acc/evil", "acc?x=1", "acc;rm", "a b"] {
            assert_eq!(
                console_url(Some(bad), false),
                "https://ai-gateway.lolipop.jp",
                "bad id: {bad}"
            );
        }
    }

    #[test]
    fn browser_commands_match_os_matrix() {
        assert_eq!(browser_commands("macos", false), &["/usr/bin/open"]);
        assert_eq!(
            browser_commands("linux", true),
            &["wslview", "explorer.exe"]
        );
        assert_eq!(browser_commands("linux", false), &["xdg-open"]);
    }

    #[test]
    fn open_with_commands_handles_fallback_and_errors() {
        let ok_url = "https://ai-gateway.lolipop.jp/accounts/acc_01";
        assert!(
            open_with_commands(ok_url, &["/nonexistent-lolipoper-cmd", "/usr/bin/true"]).is_ok()
        );
        assert!(
            open_with_commands(ok_url, &["/nonexistent-lolipoper-cmd", "/usr/bin/false"]).is_err()
        );
        assert!(open_with_commands("https://evil.example/x", &["true"]).is_err());
        assert!(
            open_with_commands("https://ai-gateway.lolipop.jp.evil.example", &["true"]).is_err()
        );
        // Shell metacharacters / arbitrary paths under BASE_URL are also rejected (Sec 推奨-2).
        for bad in [
            "https://ai-gateway.lolipop.jp/accounts/acc_01;rm",
            "https://ai-gateway.lolipop.jp/accounts/acc_01&calc",
            "https://ai-gateway.lolipop.jp/other/path",
            "https://ai-gateway.lolipop.jp/accounts/acc_01/extra",
        ] {
            assert!(
                open_with_commands(bad, &["true"]).is_err(),
                "should reject {bad}"
            );
        }
    }
}
