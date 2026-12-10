//! Lolipop! AI Gateway client. Only `GET /v1/key` and `GET /v1/models`.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const BASE_URL: &str = "https://ai-gateway.lolipop.jp";
const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LABEL_CHARS: usize = 128;

/// The gateway. Release builds always use `BASE_URL`; debug builds accept
/// `LOLIPOPER_DEBUG_BASE_URL` so a local mock can stand in for manual checks.
pub fn base_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(u) = std::env::var("LOLIPOPER_DEBUG_BASE_URL") {
        return u;
    }
    BASE_URL.to_string()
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

    fn sanitize(mut self) -> Self {
        self.label = sanitize_text(&self.label, MAX_LABEL_CHARS);
        self.limit_reset = self.limit_reset.map(|s| sanitize_text(&s, 32));
        self.expires_at = self.expires_at.map(|s| sanitize_text(&s, 64));
        self
    }
}

/// Structured gateway error that never leaks raw API keys or transport internals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayError {
    InvalidKeyFormat,
    AuthInvalid,
    Forbidden,
    RateLimited(Option<u64>),
    ServerError(u16),
    HttpError(u16),
    Timeout,
    Network,
    InvalidResponse,
}

impl GatewayError {
    pub fn is_auth(&self) -> bool {
        matches!(self, Self::AuthInvalid | Self::Forbidden)
    }

    /// Detailed user-facing message (for the add-key sheet / panels).
    pub fn localized(&self, ja: bool) -> String {
        match (self, ja) {
            (Self::InvalidKeyFormat, true) => {
                "API キーに無効な文字が含まれています (ASCII 印字文字のみ)。".into()
            }
            (Self::InvalidKeyFormat, false) => {
                "API key contains invalid characters (printable ASCII only).".into()
            }
            (Self::AuthInvalid, true) => {
                "このキーはゲートウェイに拒否されました (HTTP 401)。".into()
            }
            (Self::AuthInvalid, false) => "Gateway rejected this key (HTTP 401).".into(),
            (Self::Forbidden, true) => "このキーにはアクセス権限がありません (HTTP 403)。".into(),
            (Self::Forbidden, false) => "Access forbidden for this key (HTTP 403).".into(),
            (Self::RateLimited(_), true) => {
                "リクエスト制限中です (HTTP 429)。少し待ってから再試行してください。".into()
            }
            (Self::RateLimited(_), false) => {
                "Rate limited by gateway (HTTP 429). Please retry shortly.".into()
            }
            (Self::ServerError(c), true) => {
                format!("ゲートウェイ側でエラーが発生しました (HTTP {c})。")
            }
            (Self::ServerError(c), false) => format!("Gateway server error (HTTP {c})."),
            (Self::HttpError(c), true) => format!("ゲートウェイがエラーを返しました (HTTP {c})。"),
            (Self::HttpError(c), false) => format!("Gateway returned HTTP {c}."),
            (Self::Timeout, true) => {
                "ゲートウェイへの接続がタイムアウトしました。ネットワークを確認してください。"
                    .into()
            }
            (Self::Timeout, false) => "Connection to gateway timed out. Check your network.".into(),
            (Self::Network, true) => {
                "ゲートウェイに接続できませんでした。ネットワークを確認してください。".into()
            }
            (Self::Network, false) => "Could not reach the gateway. Check your network.".into(),
            (Self::InvalidResponse, true) => "ゲートウェイの応答を解釈できませんでした。".into(),
            (Self::InvalidResponse, false) => "Unexpected response from the gateway.".into(),
        }
    }

    /// Compact status label for list rows and status panes.
    pub fn short_label(&self, ja: bool) -> String {
        match (self, ja) {
            (Self::AuthInvalid | Self::Forbidden, true) => "無効なキー".into(),
            (Self::AuthInvalid | Self::Forbidden, false) => "invalid key".into(),
            (Self::RateLimited(_), true) => "レート制限中".into(),
            (Self::RateLimited(_), false) => "rate limited".into(),
            (Self::Timeout, true) => "タイムアウト (r で再取得)".into(),
            (Self::Timeout, false) => "timeout (r to retry)".into(),
            (Self::ServerError(c), true) => format!("サーバー障害 {c}"),
            (Self::ServerError(c), false) => format!("server error {c}"),
            (_, true) => "取得失敗 (r で再取得)".into(),
            (_, false) => "unavailable (r to retry)".into(),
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

/// Validates an API key before building an `Authorization` header.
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
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(15)))
            .max_redirects(0)
            .http_status_as_error(false);
        #[cfg(not(debug_assertions))]
        let b = b.https_only(true);
        b.build().into()
    })
}

fn get_with_timeout<T: serde::de::DeserializeOwned>(
    base: &str,
    path: &str,
    key: &str,
    timeout: Option<Duration>,
) -> std::result::Result<T, GatewayError> {
    if !is_valid_api_key(key) {
        return Err(GatewayError::InvalidKeyFormat);
    }
    let mut req = shared_agent()
        .get(format!("{base}{path}"))
        .header("Authorization", format!("Bearer {key}"))
        .header(
            "User-Agent",
            concat!("lolipoper/", env!("CARGO_PKG_VERSION")),
        );
    if let Some(t) = timeout {
        req = req.config().timeout_global(Some(t)).build();
    }
    let mut res = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Timeout(_)) => return Err(GatewayError::Timeout),
        Err(_) => return Err(GatewayError::Network),
    };
    let status = res.status().as_u16();
    match status {
        200..=299 => {
            let bytes = res
                .body_mut()
                .with_config()
                .limit(MAX_BODY_BYTES)
                .read_to_vec()
                .map_err(|_| GatewayError::InvalidResponse)?;
            let parsed: Data<T> =
                serde_json::from_slice(&bytes).map_err(|_| GatewayError::InvalidResponse)?;
            Ok(parsed.data)
        }
        401 => Err(GatewayError::AuthInvalid),
        403 => Err(GatewayError::Forbidden),
        429 => {
            let retry = res
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            Err(GatewayError::RateLimited(retry))
        }
        500..=599 => Err(GatewayError::ServerError(status)),
        c => Err(GatewayError::HttpError(c)),
    }
}

pub fn key_info(base: &str, key: &str) -> std::result::Result<KeyInfo, GatewayError> {
    get_with_timeout::<KeyInfo>(base, "/v1/key", key, None).map(KeyInfo::sanitize)
}

pub fn key_info_fast(base: &str, key: &str) -> std::result::Result<KeyInfo, GatewayError> {
    get_with_timeout::<KeyInfo>(base, "/v1/key", key, Some(Duration::from_secs(10)))
        .map(KeyInfo::sanitize)
}

/// IDs of valid text models only (`auto` has no `output_modality`, image models and
/// malformed IDs are dropped).
pub fn models(base: &str, key: &str) -> std::result::Result<Vec<String>, GatewayError> {
    Ok(
        get_with_timeout::<Vec<Model>>(base, "/v1/models", key, None)?
            .into_iter()
            .filter(|m| m.output_modality.as_deref() == Some("text"))
            .map(|m| m.id)
            .filter(|id| is_valid_model_id(id))
            .collect(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiryState {
    None,
    Ok,
    Soon,
    Expired,
}

/// Compares `YYYY-MM-DD...` against today's UTC date.
pub fn expiry_status(expires_at: Option<&str>) -> ExpiryState {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let today = (secs / 86_400) as i64;
    expiry_status_at(expires_at, today)
}

fn expiry_status_at(expires_at: Option<&str>, today_days: i64) -> ExpiryState {
    let Some(s) = expires_at else {
        return ExpiryState::None;
    };
    let Some(date) = s.get(..10) else {
        return ExpiryState::Ok;
    };
    let Some(exp_days) = parse_ymd_days(date) else {
        return ExpiryState::Ok;
    };
    let diff = exp_days - today_days;
    if diff < 0 {
        ExpiryState::Expired
    } else if diff <= 7 {
        ExpiryState::Soon
    } else {
        ExpiryState::Ok
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn parse_ymd_days(ymd: &str) -> Option<i64> {
    let mut parts = ymd.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y - if m <= 2 { 1 } else { 0 };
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

    /// Serves `count` requests with the same status and body.
    /// Returns the base URL and a receiver of each request's `Authorization` header.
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(k.limit_remaining, Some(750.5));
        assert_eq!(k.limit_reset.as_deref(), Some("monthly"));
        assert_eq!(k.usage, Some(249.5));
        assert_eq!(k.remaining(), Some(750.5));
        assert_eq!(k.expires_at.as_deref(), Some("2027-01-01T00:00:00Z"));
    }

    #[test]
    fn key_info_null_limit() {
        let (base, _rx) = mock::serve(
            1,
            200,
            r#"{"data":{"label":"x","limit":null,"limit_remaining":null,"usage":0,"expires_at":null}}"#,
        );
        let k = key_info(&base, "k").unwrap();
        assert_eq!(k.limit, None);
        assert_eq!(k.remaining(), None);
        assert_eq!(k.expires_at, None);
    }

    #[test]
    fn rejected_and_rate_limited_errors_are_structured() {
        let (base, _rx) = mock::serve(1, 401, r#"{"error":{"message":"no"}}"#);
        assert_eq!(key_info(&base, "bad"), Err(GatewayError::AuthInvalid));

        let (base, _rx) = mock::serve(1, 403, r#"{"error":{"message":"no"}}"#);
        assert_eq!(key_info(&base, "bad"), Err(GatewayError::Forbidden));

        let (base, _rx) = mock::serve_with_headers(1, 429, "retry-after: 90\r\n", r#"{}"#);
        assert_eq!(
            key_info(&base, "k"),
            Err(GatewayError::RateLimited(Some(90)))
        );

        assert_eq!(
            key_info(&base, "bad\nkey"),
            Err(GatewayError::InvalidKeyFormat)
        );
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
            expiry_status_at(Some("2026-12-10T00:00:00Z"), today),
            ExpiryState::Soon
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
