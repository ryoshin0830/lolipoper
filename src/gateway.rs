//! Lolipop! AI Gateway client. Only `GET /v1/key`, `GET /v1/models`, the public catalog
//! `GET /api/models` (which providers serve each model), and `GET /v1/models/{id}/endpoints`
//! (which of them the key may use).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use time::format_description::well_known::{Iso8601, Rfc3339};
use time::{Date, OffsetDateTime, UtcOffset};
use ureq::tls::{RootCerts, TlsConfig};

pub const BASE_URL: &str = "https://ai-gateway.lolipop.jp";
pub(crate) const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LABEL_CHARS: usize = 128;

/// Returns true only for loopback URLs (`http(s)://127.0.0.1`, `localhost`, `[::1]`) (S-12).
#[cfg(any(debug_assertions, test))]
pub fn is_loopback_url(u: &str) -> bool {
    let Ok(uri) = u.parse::<ureq::http::Uri>() else {
        return false;
    };
    let Some(auth) = uri.authority() else {
        return false;
    };
    matches!(uri.scheme_str(), Some("http" | "https"))
        && !auth.as_str().contains('@')
        && (auth.as_str().len() == auth.host().len() || auth.port_u16().is_some())
        && matches!(
            auth.host().to_ascii_lowercase().as_str(),
            "127.0.0.1" | "localhost" | "[::1]"
        )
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

    /// How long to leave the gateway alone after a 429, in seconds.
    pub fn rate_wait(&self) -> Option<u64> {
        match self {
            Self::RateLimited(after) => Some(after.unwrap_or(120).clamp(60, 900)),
            _ => None,
        }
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

/// Validates a gateway model ID against `^[A-Za-z0-9][A-Za-z0-9._:/@-]{0,127}$`
/// (rejecting leading `-` to prevent CLI option injection, Sec #3), with no empty, `.` or
/// `..` part: the ID goes into a URL path.
pub fn is_valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'-')
        })
        && !id.split('/').any(|part| matches!(part, "" | "." | ".."))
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
    #[serde(default)]
    supported_parameters: Option<Vec<String>>,
}

/// The gateway's text models, and those of them that accept `verbosity`.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelList {
    pub ids: Vec<String>,
    pub verbosity: Vec<String>,
}

pub(crate) fn shared_agent() -> &'static ureq::Agent {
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

pub(crate) fn retry_after(res: &ureq::http::Response<ureq::Body>) -> Option<u64> {
    res.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

fn read_response_bytes(
    res: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> std::result::Result<Vec<u8>, (GatewayError, Option<u64>)> {
    let mut res = match res {
        Ok(r) => r,
        Err(ureq::Error::Timeout(_)) => return Err((GatewayError::Network(true), None)),
        Err(_) => return Err((GatewayError::Network(false), None)),
    };
    let ra = retry_after(&res);
    match res.status().as_u16() {
        200..=299 => res
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_vec()
            .map_err(|_| (GatewayError::Http(0), None)),
        c @ (401 | 403) => Err((GatewayError::Auth(c), None)),
        429 => Err((GatewayError::RateLimited(ra), ra)),
        c => Err((GatewayError::Http(c), ra)),
    }
}

/// Authenticated `GET` returning raw response bytes with one brief retry on 502-504 (P2-1).
pub(crate) fn get_bytes(
    base: &str,
    path: &str,
    key: &str,
) -> std::result::Result<Vec<u8>, GatewayError> {
    if !is_valid_api_key(key) {
        return Err(GatewayError::InvalidKey);
    }
    let auth = crate::SecretString::new(format!("Bearer {key}"));
    let mut last_err = GatewayError::Network(false);
    for attempt in 0..2 {
        let res = shared_agent()
            .get(format!("{base}{path}"))
            .header("Authorization", &*auth)
            .header(
                "User-Agent",
                concat!("lolipoper/", env!("CARGO_PKG_VERSION")),
            )
            .call();
        match read_response_bytes(res) {
            Ok(bytes) => return Ok(bytes),
            Err((GatewayError::Http(c @ 502..=504), ra)) if attempt == 0 => {
                last_err = GatewayError::Http(c);
                let delay = ra
                    .map(|s| Duration::from_secs(s.min(2)))
                    .unwrap_or(Duration::from_millis(400));
                std::thread::sleep(delay);
            }
            Err((e, _)) => return Err(e),
        }
    }
    Err(last_err)
}

/// Authenticated single-shot `POST` with JSON body, returning raw response bytes.
pub(crate) fn post_bytes<B: Serialize>(
    base: &str,
    path: &str,
    key: &str,
    body: &B,
) -> std::result::Result<Vec<u8>, GatewayError> {
    if !is_valid_api_key(key) {
        return Err(GatewayError::InvalidKey);
    }
    let auth = crate::SecretString::new(format!("Bearer {key}"));
    let res = shared_agent()
        .post(format!("{base}{path}"))
        .header("Authorization", &*auth)
        .header(
            "User-Agent",
            concat!("lolipoper/", env!("CARGO_PKG_VERSION")),
        )
        .send_json(body);
    read_response_bytes(res).map_err(|(e, _)| e)
}

fn get<T: serde::de::DeserializeOwned>(
    base: &str,
    path: &str,
    key: &str,
) -> std::result::Result<T, GatewayError> {
    let bytes = get_bytes(base, path, key)?;
    Ok(serde_json::from_slice::<Data<T>>(&bytes)
        .map_err(|_| GatewayError::Http(0))?
        .data)
}

pub fn key_info(base: &str, key: &str) -> std::result::Result<KeyInfo, GatewayError> {
    get::<KeyInfo>(base, "/v1/key", key).map(KeyInfo::sanitize)
}

/// Models known to be unusable on production (e.g. HTTP 404) are silently hidden from lists.
pub fn is_excluded_model(id: &str) -> bool {
    matches!(id, "openai/gpt-oss-20b")
}

/// Models with small (~32k) context windows that may overflow Claude Code's prompt.
pub fn is_small_context_model(id: &str) -> bool {
    id.to_ascii_lowercase().contains("qwen3-32b")
}

/// IDs of valid text models only (`auto` has no `output_modality`, image models,
/// excluded models, and malformed IDs are dropped). A list with none left is an error, so
/// an empty answer never replaces a list that works.
pub fn models(base: &str, key: &str) -> std::result::Result<ModelList, GatewayError> {
    let models: Vec<Model> = get::<Vec<Model>>(base, "/v1/models", key)?
        .into_iter()
        .filter(|m| m.output_modality.as_deref() == Some("text"))
        .filter(|m| is_valid_model_id(&m.id) && !is_excluded_model(&m.id))
        .collect();
    if models.is_empty() {
        return Err(GatewayError::Http(0));
    }
    let verbosity = models
        .iter()
        .filter(|m| {
            m.supported_parameters
                .iter()
                .flatten()
                .any(|p| p == "verbosity")
        })
        .map(|m| m.id.clone())
        .collect();
    Ok(ModelList {
        ids: models.into_iter().map(|m| m.id).collect(),
        verbosity,
    })
}

/// Which providers serve each model with no key of the user's own: model name ->
/// provider names, in catalog order (the order the gateway tries them in).
pub type Providers = BTreeMap<String, Vec<String>>;

#[derive(Deserialize)]
struct Catalog {
    models: Vec<CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    name: String,
    #[serde(default)]
    deployments: Vec<Deployment>,
}

#[derive(Deserialize)]
struct Deployment {
    provider: String,
    #[serde(rename = "credentialMode")]
    credential_mode: Option<String>,
}

/// A provider name we can put in front of a model ID (`vertex`, `anthropic`, ...).
pub fn is_valid_provider(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 32
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `/v1/models` lists Claude by short IDs (`claude-opus-5-5`); the catalog and a provider
/// prefix need the full `anthropic/claude-opus-5-5`.
pub fn canonical_model_id(id: &str) -> String {
    if !id.contains('/') && id.to_ascii_lowercase().starts_with("claude-") {
        format!("anthropic/{id}")
    } else {
        id.to_string()
    }
}

/// `<provider>/<vendor>/<model>`, which pins the request to that provider.
pub fn routed_model_id(id: &str, provider: &str) -> String {
    format!("{provider}/{}", canonical_model_id(id))
}

/// The providers serving `id` (a `/v1/models` ID); empty when the catalog does not list it.
pub fn providers_for<'a>(providers: &'a Providers, id: &str) -> &'a [String] {
    providers
        .get(id)
        .or_else(|| providers.get(&canonical_model_id(id)))
        .map_or(&[], Vec::as_slice)
}

/// Unauthenticated `GET /api/models`, keeping only `credentialMode: platform` deployments
/// (BYOK-only providers would fail with 403 without the user's own provider key).
/// A catalog with nothing usable is an error, like an empty model list.
pub fn providers(base: &str) -> std::result::Result<Providers, GatewayError> {
    let res = shared_agent()
        .get(format!("{base}/api/models"))
        .header(
            "User-Agent",
            concat!("lolipoper/", env!("CARGO_PKG_VERSION")),
        )
        .call();
    let bytes = read_response_bytes(res).map_err(|(e, _)| e)?;
    let catalog: Catalog = serde_json::from_slice(&bytes).map_err(|_| GatewayError::Http(0))?;
    let mut out = Providers::new();
    for m in catalog.models {
        if !is_valid_model_id(&m.name) {
            continue;
        }
        let mut names: Vec<String> = Vec::new();
        for d in m.deployments {
            if d.credential_mode.as_deref() == Some("platform")
                && is_valid_provider(&d.provider)
                && !names.contains(&d.provider)
            {
                names.push(d.provider);
            }
        }
        if !names.is_empty() {
            out.insert(m.name, names);
        }
    }
    if out.is_empty() {
        return Err(GatewayError::Http(0));
    }
    Ok(out)
}

#[derive(Deserialize)]
struct Endpoints {
    endpoints: Vec<Endpoint>,
}

#[derive(Deserialize)]
struct Endpoint {
    provider_name: String,
}

/// `/endpoints` requests in flight at once.
const ACCESS_WORKERS: usize = 4;

/// The providers in `catalog` that `key` may not use (the gateway answers a pin to one with
/// 404), for the models of `ids` that have a choice (two or more providers); the rest are not
/// asked about. A model that could not be checked is left out, like one with nothing denied. A
/// rate limit, a rejected key or a broken connection ends the whole check; after a rate limit
/// the seconds to wait come along.
pub fn denied_providers(
    base: &str,
    key: &str,
    ids: &[String],
    catalog: &Providers,
) -> (Providers, Option<u64>) {
    let ask: Vec<&String> = ids
        .iter()
        .filter(|id| providers_for(catalog, id).len() >= 2)
        .collect();
    let next = AtomicUsize::new(0);
    let out = Mutex::new((Providers::new(), None));
    std::thread::scope(|s| {
        for _ in 0..ACCESS_WORKERS.min(ask.len()) {
            s.spawn(|| {
                while let Some(id) = ask.get(next.fetch_add(1, Ordering::Relaxed)) {
                    match get::<Endpoints>(base, &format!("/v1/models/{id}/endpoints"), key) {
                        Ok(res) => {
                            let names: Vec<String> =
                                res.endpoints.into_iter().map(|e| e.provider_name).collect();
                            let (known, denied): (Vec<_>, Vec<_>) = providers_for(catalog, id)
                                .iter()
                                .cloned()
                                .partition(|p| names.contains(p));
                            // No name in common with the catalog: the names cannot be compared.
                            if !known.is_empty() && !denied.is_empty() {
                                out.lock().unwrap().0.insert(id.to_string(), denied);
                            }
                        }
                        Err(GatewayError::Http(_)) => {}
                        Err(e) => {
                            next.store(ask.len(), Ordering::Relaxed);
                            let wait = &mut out.lock().unwrap().1;
                            *wait = (*wait).max(e.rate_wait());
                        }
                    }
                }
            });
        }
    });
    out.into_inner().unwrap()
}

const JST: UtcOffset = match UtcOffset::from_hms(9, 0, 0) {
    Ok(offset) => offset,
    Err(_) => unreachable!(),
};

/// Converts a gateway timestamp to its JST date. Date-only values are already calendar dates.
pub(crate) fn jst_date(value: &str) -> Option<Date> {
    if value.len() == 10 {
        return Date::parse(value, &Iso8601::DATE).ok();
    }
    Some(
        OffsetDateTime::parse(value, &Rfc3339)
            .ok()?
            .checked_to_offset(JST)?
            .date(),
    )
}

/// Compares the expiry calendar date against today's JST date.
pub fn expiry_status(expires_at: Option<&str>) -> ExpiryState {
    expiry_status_at(expires_at, OffsetDateTime::now_utc().to_offset(JST).date())
}

fn expiry_status_at(expires_at: Option<&str>, today: Date) -> ExpiryState {
    let Some(s) = expires_at else {
        return ExpiryState::None;
    };
    let Some(date) = jst_date(s) else {
        return ExpiryState::Ok;
    };
    match date.to_julian_day() - today.to_julian_day() {
        ..0 => ExpiryState::Expired,
        0..=7 => ExpiryState::Soon,
        _ => ExpiryState::Ok,
    }
}

#[cfg(test)]
pub mod mock {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    pub struct RecordedReq {
        pub line: String,
        pub auth: String,
        pub body: String,
    }

    pub fn serve_detailed(
        responses: Vec<(u16, String, String)>,
    ) -> (String, mpsc::Receiver<RecordedReq>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for (s, (status, extra_headers, body)) in l.incoming().zip(responses) {
                let mut s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                r.read_line(&mut req_line).unwrap();
                let mut auth = Vec::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("authorization") {
                            auth.push(v.trim().to_string());
                        } else if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut req_body = vec![0u8; content_len];
                if content_len > 0 {
                    r.read_exact(&mut req_body).unwrap();
                }
                let _ = tx.send(RecordedReq {
                    line: req_line.trim().to_string(),
                    auth: auth.join(","),
                    body: String::from_utf8_lossy(&req_body).into_owned(),
                });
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

    fn serve_responses(
        responses: Vec<(u16, &'static str, &'static str)>,
    ) -> (String, mpsc::Receiver<String>) {
        let (base, det_rx) = serve_detailed(
            responses
                .into_iter()
                .map(|(s, h, b)| (s, h.to_string(), b.to_string()))
                .collect(),
        );
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(req) = det_rx.recv() {
                if tx.send(req.auth).is_err() {
                    break;
                }
            }
        });
        (base, rx)
    }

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
        serve_responses(vec![(status, extra_headers, body); count])
    }

    pub fn serve_sequence(responses: Vec<(u16, &'static str)>) -> String {
        serve_responses(responses.into_iter().map(|(s, b)| (s, "", b)).collect()).0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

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
               {"id":"openai/gpt-oss-20b","output_modality":"text"},
               {"id":"bad\nmodel","output_modality":"text"},
               {"id":"x/image","output_modality":"image"},{"id":"openai/gpt-6-sol","output_modality":"text",
               "supported_parameters":["tools","verbosity"]}]}"#,
        );
        let list = models(&base, "k").unwrap();
        assert_eq!(list.ids, vec!["claude-a", "openai/gpt-6-sol"]);
        assert_eq!(list.verbosity, vec!["openai/gpt-6-sol"]);
        assert!(is_excluded_model("openai/gpt-oss-20b"));
        assert!(is_small_context_model("alibaba/qwen3-32b"));
        assert!(!is_small_context_model("claude-sonnet-5-5"));
        assert!(!is_valid_model_id("--dangerously-skip-permissions"));
        assert!(!is_valid_model_id("-m"));
        for id in ["a/../b", "a/./b", "a/..", "a//b", "a/", ".."] {
            assert!(!is_valid_model_id(id), "{id}");
        }
        assert!(is_valid_model_id("vertex/openai/gpt-5.4..x"));
        assert!(is_valid_model_id("openai/gpt-6-sol"));
    }

    #[test]
    fn providers_keep_platform_only_in_catalog_order() {
        let (base, rx) = mock::serve(
            1,
            200,
            r#"{"models":[
              {"name":"anthropic/claude-opus-5-5","providers":["anthropic","vertex"],"deployments":[
                {"provider":"vertex","credentialMode":"platform"},
                {"provider":"anthropic","credentialMode":"project"},
                {"provider":"vertex","credentialMode":"project"}]},
              {"name":"deepseek/deepseek-v4-1-flash-1214","deployments":[
                {"provider":"alibaba","credentialMode":"platform"},
                {"provider":"deepinfra","credentialMode":"platform"}]},
              {"name":"openai/gpt-5-4","deployments":[{"provider":"openai","credentialMode":"project"}]},
              {"name":"x/bad","deployments":[{"provider":"Bad/Name","credentialMode":"platform"}]}
            ],"aliases":[]}"#,
        );
        let p = providers(&base).unwrap();
        assert_eq!(rx.recv().unwrap(), "", "no Authorization header");
        assert_eq!(providers_for(&p, "claude-opus-5-5"), ["vertex"]);
        assert_eq!(
            providers_for(&p, "deepseek/deepseek-v4-1-flash-1214"),
            ["alibaba", "deepinfra"]
        );
        assert!(providers_for(&p, "openai/gpt-5-4").is_empty(), "BYOK only");
        assert!(providers_for(&p, "x/bad").is_empty());
        assert_eq!(
            routed_model_id("claude-opus-5-5", "vertex"),
            "vertex/anthropic/claude-opus-5-5"
        );
        assert_eq!(
            routed_model_id("openai/gpt-5-4", "bedrock"),
            "bedrock/openai/gpt-5-4"
        );

        for body in [r#"{"unexpected":true}"#, r#"{"models":[]}"#] {
            let (base, _rx) = mock::serve(1, 200, body);
            assert_eq!(providers(&base), Err(GatewayError::Http(0)), "{body}");
        }
    }

    /// Answers `/v1/models/<id>/endpoints` from `answer`, until the test ends. Returns what was
    /// asked for, and the most requests seen at once.
    fn serve_endpoints(
        answer: fn(&str) -> (u16, &'static str),
    ) -> (String, Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let (asked, most) = (Arc::new(Mutex::new(vec![])), Arc::new(AtomicUsize::new(0)));
        let (a, m, now) = (asked.clone(), most.clone(), Arc::new(AtomicUsize::new(0)));
        std::thread::spawn(move || {
            for s in l.incoming() {
                let (a, m, now) = (a.clone(), m.clone(), now.clone());
                std::thread::spawn(move || {
                    let mut s = s.unwrap();
                    m.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    let mut lines = BufReader::new(s.try_clone().unwrap()).lines();
                    let line = lines.next().unwrap().unwrap();
                    while lines.next().is_some_and(|l| !l.unwrap().is_empty()) {}
                    let path = line.split(' ').nth(1).unwrap();
                    let id = path
                        .strip_prefix("/v1/models/")
                        .and_then(|p| p.strip_suffix("/endpoints"))
                        .unwrap()
                        .to_string();
                    let (status, body) = answer(&id);
                    a.lock().unwrap().push(id);
                    std::thread::sleep(Duration::from_millis(20));
                    now.fetch_sub(1, Ordering::SeqCst);
                    write!(
                        s,
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                });
            }
        });
        (base, asked, most)
    }

    #[test]
    fn denied_providers_asks_only_about_choices_and_leaves_out_what_it_cannot_tell() {
        let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let two = strings(&["alibaba", "deepinfra"]);
        let mut catalog: Providers = [
            "m/ok",
            "m/404",
            "m/empty",
            "m/odd",
            "m/names",
            "m/not-listed",
        ]
        .map(|m| (m.to_string(), two.clone()))
        .into();
        catalog.insert(
            "anthropic/claude-x".into(),
            strings(&["vertex", "anthropic"]),
        );
        catalog.insert("m/one".into(), strings(&["alibaba"]));
        let ids = strings(&[
            "m/ok", "m/404", "m/empty", "m/odd", "m/names", "m/one", "m/new", "claude-x",
        ]);
        let (base, asked, most) = serve_endpoints(|id| match id {
            "m/ok" => (
                200,
                r#"{"data":{"id":"m/ok","endpoints":[{"provider_name":"alibaba","region":null}]}}"#,
            ),
            "claude-x" => (
                200,
                r#"{"data":{"endpoints":[{"provider_name":"vertex"},{"provider_name":"anthropic"}]}}"#,
            ),
            "m/empty" => (200, r#"{"data":{"endpoints":[]}}"#),
            "m/odd" => (200, r#"{"data":{"endpoints":[{"name":"alibaba"}]}}"#),
            "m/names" => (
                200,
                r#"{"data":{"endpoints":[{"provider_name":"Alibaba Cloud"}]}}"#,
            ),
            _ => (404, r#"{"error":{"code":"model_not_found"}}"#),
        });
        assert_eq!(
            denied_providers(&base, "k", &ids, &catalog),
            ([("m/ok".to_string(), strings(&["deepinfra"]))].into(), None)
        );
        let mut asked = asked.lock().unwrap().clone();
        asked.sort();
        assert_eq!(
            asked,
            ["claude-x", "m/404", "m/empty", "m/names", "m/odd", "m/ok"]
        );
        assert!(most.load(Ordering::SeqCst) <= ACCESS_WORKERS);

        // 429: nothing more is sent.
        let many: Vec<String> = (0..40).map(|i| format!("m/{i}")).collect();
        let catalog = many.iter().map(|m| (m.clone(), two.clone())).collect();
        let (base, asked, most) = serve_endpoints(|_| (429, "{}"));
        assert_eq!(
            denied_providers(&base, "k", &many, &catalog),
            (Providers::new(), Some(120))
        );
        assert!(asked.lock().unwrap().len() <= 2 * ACCESS_WORKERS);
        assert!(most.load(Ordering::SeqCst) <= ACCESS_WORKERS);
    }

    #[test]
    fn empty_or_broken_model_lists_are_errors() {
        for body in [
            r#"{"data":[]}"#,
            r#"{"data":[{"id":"auto"},{"id":"x/image","output_modality":"image"}]}"#,
            r#"{"data":[{"id":"claude-a","output_mod"#,
            r#"{}"#,
            "",
        ] {
            let (base, _rx) = mock::serve(1, 200, body);
            assert_eq!(models(&base, "k"), Err(GatewayError::Http(0)), "{body}");
        }
    }

    #[test]
    fn expiry_classification() {
        let today = jst_date("2026-12-10").unwrap();
        assert_eq!(expiry_status_at(None, today), ExpiryState::None);
        assert_eq!(
            expiry_status_at(Some("2026-12-08T15:00:00.000Z"), today),
            ExpiryState::Expired
        );
        assert_eq!(
            expiry_status_at(Some("2026-12-16T15:00:00.000Z"), today),
            ExpiryState::Soon
        );
        assert_eq!(
            expiry_status_at(Some("2026-12-17T15:00:00.000Z"), today),
            ExpiryState::Ok
        );
    }
}
