//! Lolipop! AI Gateway client. Only `GET /v1/key` and `GET /v1/models`.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use ureq::tls::{RootCerts, TlsConfig};

pub const BASE_URL: &str = "https://ai-gateway.lolipop.jp";
const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LABEL_CHARS: usize = 128;

/// Returns true only for loopback URLs (`http(s)://127.0.0.1`, `localhost`, `[::1]`) (S-12).
pub fn is_loopback_url(u: &str) -> bool {
    let Some(rest) = u
        .strip_prefix("http://")
        .or_else(|| u.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    if let Some(after_v6) = authority.strip_prefix("[::1]") {
        return after_v6.is_empty()
            || after_v6
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    let valid_host = host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost");
    let valid_port = port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    valid_host && valid_port
}

/// The gateway. Release builds always use `BASE_URL`; debug builds accept
/// `LOLIPOPER_DEBUG_BASE_URL` only when it targets a loopback address (S-12).
pub fn base_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(u) = std::env::var("LOLIPOPER_DEBUG_BASE_URL") {
        let trimmed = u.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            if is_loopback_url(trimmed) {
                return trimmed.to_string();
            }
            static WARNED: OnceLock<()> = OnceLock::new();
            WARNED.get_or_init(|| {
                eprintln!(
                    "lolipoper: ignoring non-loopback LOLIPOPER_DEBUG_BASE_URL; only 127.0.0.1/localhost/[::1] is allowed"
                );
            });
        }
    }
    BASE_URL.to_string()
}

/// True when a debug build is actively targeting a loopback mock via `LOLIPOPER_DEBUG_BASE_URL`.
pub fn is_debug_base_url() -> bool {
    base_url() != BASE_URL
}

/// Shared TLS configuration honoring the OS certificate store / `SSL_CERT_FILE` (P1-1).
pub fn platform_tls() -> TlsConfig {
    TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .build()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetState {
    NoLimit,
    Ok,
    Low,
    Exhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiryState {
    None,
    Ok,
    Soon,
    Expired,
}

/// `data` of `GET /v1/key` (OpenRouter's `/api/v1/key` shape; amounts in JPY).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KeyInfo {
    #[serde(default)]
    pub label: String,
    pub limit: Option<f64>,
    #[serde(default)]
    pub limit_remaining: Option<f64>,
    #[serde(default)]
    pub limit_reset: Option<String>,
    pub usage: Option<f64>,
    pub expires_at: Option<String>,
}

impl KeyInfo {
    /// Remaining budget under the key's limit, if a limit is set.
    pub fn remaining(&self) -> Option<f64> {
        self.limit_remaining
            .or_else(|| self.limit.map(|l| (l - self.usage.unwrap_or(0.0)).max(0.0)))
    }

    pub fn budget_state(&self) -> BudgetState {
        match (self.limit, self.remaining()) {
            (Some(_), Some(rem)) if rem <= 0.0 => BudgetState::Exhausted,
            (Some(lim), Some(rem)) if (lim > 0.0 && rem / lim <= 0.15) || rem <= 500.0 => {
                BudgetState::Low
            }
            (Some(_), Some(_)) => BudgetState::Ok,
            _ => BudgetState::NoLimit,
        }
    }

    pub fn expiry_state(&self) -> ExpiryState {
        expiry_status(self.expires_at.as_deref())
    }

    pub fn reset_label(&self, ja: bool) -> Option<&str> {
        let r = self.limit_reset.as_deref().filter(|s| !s.is_empty())?;
        if !ja {
            return Some(r);
        }
        Some(match r {
            "monthly" => "毎月",
            "weekly" => "毎週",
            "daily" => "毎日",
            other => other,
        })
    }

    fn sanitize(mut self) -> Self {
        self.label = sanitize_text(&self.label, MAX_LABEL_CHARS);
        self.limit_reset = self.limit_reset.map(|s| sanitize_text(&s, 32));
        self.expires_at = self.expires_at.map(|s| sanitize_text(&s, 64));
        self
    }
}

/// Structured gateway / key-store error that never leaks raw API keys or transport internals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayError {
    InvalidKey,
    Auth(u16),
    RateLimited(Option<u64>),
    Http(u16),
    Network(bool), // true = timeout
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    KeychainLocked,
}

impl GatewayError {
    pub fn is_auth(&self) -> bool {
        matches!(self, Self::Auth(_))
    }

    /// Detailed user-facing message (add-key sheet / launch errors).
    pub fn localized(&self, ja: bool) -> String {
        let s = |j: &'static str, e: &'static str| if ja { j } else { e };
        match self {
            Self::InvalidKey => s(
                "API キーに無効な文字が含まれています (ASCII 印字文字のみ)。",
                "API key contains invalid characters (printable ASCII only).",
            )
            .into(),
            Self::Auth(c) => format!(
                "{} (HTTP {c})。",
                s(
                    "このキーはゲートウェイに拒否されました",
                    "Gateway rejected this key"
                )
            ),
            Self::RateLimited(_) => s(
                "リクエスト制限中です (HTTP 429)。少し待ってから再試行してください。",
                "Rate limited by gateway (HTTP 429). Please retry shortly.",
            )
            .into(),
            Self::Http(0) => s(
                "ゲートウェイの応答を解釈できませんでした。",
                "Unexpected response from the gateway.",
            )
            .into(),
            Self::Http(c) => format!(
                "{} (HTTP {c})",
                s("ゲートウェイがエラーを返しました", "Gateway returned")
            ),
            Self::Network(true) => s(
                "ゲートウェイへの接続がタイムアウトしました。ネットワークを確認してください。",
                "Connection to gateway timed out. Check your network.",
            )
            .into(),
            Self::Network(false) => s(
                "ゲートウェイに接続できませんでした。ネットワークを確認してください。",
                "Could not reach the gateway. Check your network.",
            )
            .into(),
            Self::KeychainLocked => s(
                "キーチェーンがロックされています (`security unlock-keychain`)。",
                "Keychain is locked (`security unlock-keychain`).",
            )
            .into(),
        }
    }

    /// Compact status label for list rows and status panes.
    pub fn short_label(&self, ja: bool) -> String {
        let s = |j: &'static str, e: &'static str| if ja { j } else { e };
        match self {
            Self::Auth(_) => s("無効なキー", "invalid key").into(),
            Self::RateLimited(_) => s("レート制限中", "rate limited").into(),
            Self::Network(true) => s("タイムアウト (r で再取得)", "timeout (r to retry)").into(),
            Self::Http(c) if *c >= 500 => {
                format!("{} {c}", s("サーバー障害", "server error"))
            }
            Self::KeychainLocked => s("キーチェーンロック", "keychain locked").into(),
            _ => s("取得失敗 (r で再取得)", "unavailable (r to retry)").into(),
        }
    }
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.localized(crate::is_ja()))
    }
}

impl std::error::Error for GatewayError {}

/// Strips all control characters (preventing terminal escape injection) and truncates.
pub fn sanitize_text(s: &str, max_chars: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

/// Validates a gateway model ID against the strict safe allowlist (`^[A-Za-z0-9._:/@-]{1,128}$`).
pub fn is_valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'-')
        })
}

pub fn is_valid_api_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 512 && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize)]
struct Model {
    id: String,
    output_modality: Option<String>,
}

fn shared_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let b = ureq::Agent::config_builder()
            .tls_config(platform_tls())
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(10)))
            .max_redirects(0)
            .http_status_as_error(false);
        #[cfg(not(debug_assertions))]
        let b = b.https_only(true);
        b.build().into()
    })
}

fn get<T: serde::de::DeserializeOwned>(
    base: &str,
    path: &str,
    key: &str,
) -> std::result::Result<T, GatewayError> {
    if !is_valid_api_key(key) {
        return Err(GatewayError::InvalidKey);
    }
    let auth = crate::SecretString::new(format!("Bearer {key}"));
    let mut last_err = GatewayError::Network(false);
    // One brief retry on transient 502/503/504 gateway errors (P2-1).
    for attempt in 0..2 {
        let res = shared_agent()
            .get(format!("{base}{path}"))
            .header("Authorization", auth.as_str())
            .header(
                "User-Agent",
                concat!("lolipoper/", env!("CARGO_PKG_VERSION")),
            )
            .call();
        let mut res = match res {
            Ok(r) => r,
            Err(ureq::Error::Timeout(_)) => return Err(GatewayError::Network(true)),
            Err(_) => return Err(GatewayError::Network(false)),
        };
        match res.status().as_u16() {
            200..=299 => {
                let bytes = res
                    .body_mut()
                    .with_config()
                    .limit(MAX_BODY_BYTES)
                    .read_to_vec()
                    .map_err(|_| GatewayError::Http(0))?;
                return Ok(serde_json::from_slice::<Data<T>>(&bytes)
                    .map_err(|_| GatewayError::Http(0))?
                    .data);
            }
            c @ (401 | 403) => return Err(GatewayError::Auth(c)),
            429 => {
                let retry = res
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok());
                return Err(GatewayError::RateLimited(retry));
            }
            c @ 502..=504 if attempt == 0 => {
                last_err = GatewayError::Http(c);
                let delay = res
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(|s| Duration::from_secs(s.min(2)))
                    .unwrap_or(Duration::from_millis(400));
                std::thread::sleep(delay);
            }
            c => return Err(GatewayError::Http(c)),
        }
    }
    Err(last_err)
}

pub fn key_info(base: &str, key: &str) -> std::result::Result<KeyInfo, GatewayError> {
    get::<KeyInfo>(base, "/v1/key", key).map(KeyInfo::sanitize)
}

/// IDs of valid text models only (`auto` has no `output_modality`, image models and
/// malformed IDs are dropped).
pub fn models(base: &str, key: &str) -> std::result::Result<Vec<String>, GatewayError> {
    Ok(get::<Vec<Model>>(base, "/v1/models", key)?
        .into_iter()
        .filter(|m| m.output_modality.as_deref() == Some("text"))
        .map(|m| m.id)
        .filter(|id| is_valid_model_id(id))
        .collect())
}

/// Compares `YYYY-MM-DD...` against today's UTC date.
pub fn expiry_status(expires_at: Option<&str>) -> ExpiryState {
    let today = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400) as i64;
    expiry_status_at(expires_at, today)
}

fn expiry_status_at(expires_at: Option<&str>, today_days: i64) -> ExpiryState {
    let Some(s) = expires_at else {
        return ExpiryState::None;
    };
    let Some(exp_days) = s.get(..10).and_then(parse_ymd_days) else {
        return ExpiryState::Ok;
    };
    match exp_days - today_days {
        ..0 => ExpiryState::Expired,
        0..=7 => ExpiryState::Soon,
        _ => ExpiryState::Ok,
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn parse_ymd_days(ymd: &str) -> Option<i64> {
    let mut parts = ymd.split('-');
    let (y, m, d): (i64, i64, i64) = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[cfg(test)]
pub mod mock {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    pub fn serve(
        count: usize,
        status: u16,
        body: &'static str,
    ) -> (String, mpsc::Receiver<String>) {
        serve_with_headers(count, status, "", body)
    }

    pub fn serve_with_headers(
        count: usize,
        status: u16,
        extra_headers: &'static str,
        body: &'static str,
    ) -> (String, mpsc::Receiver<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for s in l.incoming().take(count) {
                let mut s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut auth = Vec::new();
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("authorization")
                    {
                        auth.push(v.trim().to_string());
                    }
                }
                let _ = tx.send(auth.join(","));
                write!(
                    s,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra_headers}connection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (base, rx)
    }

    pub fn serve_sequence(responses: Vec<(u16, &'static str)>) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for (s, (status, body)) in l.incoming().zip(responses) {
                let mut s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                }
                write!(
                    s,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_url_validation() {
        for good in [
            "http://127.0.0.1:8080",
            "http://127.0.0.1",
            "https://127.0.0.1:8443/v1",
            "http://localhost:3000",
            "http://LOCALHOST",
            "http://[::1]:8080",
            "http://[::1]",
        ] {
            assert!(is_loopback_url(good), "should allow {good}");
        }
        for bad in [
            "http://attacker.example",
            "https://ai-gateway.lolipop.jp",
            "http://localhost.attacker.example:8080",
            "http://127.0.0.1.attacker.example",
            "http://127.0.0.1@attacker.example",
            "http://127.0.0.1:abc",
            "ftp://127.0.0.1",
            "",
        ] {
            assert!(!is_loopback_url(bad), "should reject {bad}");
        }
    }

    #[test]
    fn key_info_parses_and_sends_one_bearer_header() {
        let (base, rx) = mock::serve(
            1,
            200,
            r#"{"data":{"label":"dev\u001b[31m","limit":1000,"limit_remaining":750.5,"limit_reset":"monthly",
               "include_byok_in_limit":false,"budgets":[],"effective_budget":null,
               "usage":249.5,"expires_at":"2027-01-01T00:00:00Z"}}"#,
        );
        let k = key_info(&base, "test-key").unwrap();
        assert_eq!(rx.recv().unwrap(), "Bearer test-key");
        assert_eq!(k.label, "dev[31m", "control chars stripped");
        assert_eq!(k.limit, Some(1000.0));
        assert_eq!(k.remaining(), Some(750.5));
        assert_eq!(k.budget_state(), BudgetState::Ok);
        assert_eq!(k.reset_label(true), Some("毎月"));
        assert_eq!(k.reset_label(false), Some("monthly"));
    }

    #[test]
    fn transient_503_retries_once() {
        let base = mock::serve_sequence(vec![
            (503, r#"{"error":"busy"}"#),
            (200, r#"{"data":{"label":"recovered","usage":0}}"#),
        ]);
        let k = key_info(&base, "test-key").unwrap();
        assert_eq!(k.label, "recovered");
    }

    #[test]
    fn key_info_null_limit() {
        let (base, _rx) = mock::serve(
            1,
            200,
            r#"{"data":{"label":"x","limit":null,"limit_remaining":null,"usage":0,"expires_at":null}}"#,
        );
        let k = key_info(&base, "k").unwrap();
        assert_eq!(k.budget_state(), BudgetState::NoLimit);
        assert_eq!(k.expires_at, None);
    }

    #[test]
    fn rejected_and_rate_limited_errors_are_structured() {
        let (base, _rx) = mock::serve(1, 401, r#"{"error":{"message":"no"}}"#);
        assert_eq!(key_info(&base, "bad"), Err(GatewayError::Auth(401)));

        let (base, _rx) = mock::serve(1, 403, r#"{"error":{"message":"no"}}"#);
        assert_eq!(key_info(&base, "bad"), Err(GatewayError::Auth(403)));

        let (base, _rx) = mock::serve_with_headers(1, 429, "retry-after: 90\r\n", r#"{}"#);
        assert_eq!(
            key_info(&base, "k"),
            Err(GatewayError::RateLimited(Some(90)))
        );

        assert_eq!(key_info(&base, "bad\nkey"), Err(GatewayError::InvalidKey));
    }

    #[test]
    fn models_lists_valid_text_models_in_order() {
        let (base, _rx) = mock::serve(
            1,
            200,
            r#"{"object":"list","data":[{"id":"auto","object":"model","created":0,"owned_by":"x",
               "byokRequired":false,"zdr":false},{"id":"claude-a","output_modality":"text"},
               {"id":"bad\nmodel","output_modality":"text"},
               {"id":"x/image","output_modality":"image"},{"id":"openai/gpt-6-sol","output_modality":"text"}]}"#,
        );
        assert_eq!(
            models(&base, "k").unwrap(),
            vec!["claude-a", "openai/gpt-6-sol"]
        );
    }

    #[test]
    fn expiry_classification() {
        let today = parse_ymd_days("2026-12-10").unwrap();
        assert_eq!(expiry_status_at(None, today), ExpiryState::None);
        assert_eq!(
            expiry_status_at(Some("2026-12-09T00:00:00Z"), today),
            ExpiryState::Expired
        );
        assert_eq!(
            expiry_status_at(Some("2026-12-17T00:00:00Z"), today),
            ExpiryState::Soon
        );
        assert_eq!(
            expiry_status_at(Some("2026-12-18T00:00:00Z"), today),
            ExpiryState::Ok
        );
    }
}
