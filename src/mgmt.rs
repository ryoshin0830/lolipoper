//! Lolipop! AI Gateway management API client (`/console/v1`).
//!
//! Strictly limited to read-only status/cost queries and API key issuance + confirmation:
//! - `GET  /console/v1/accounts/{accountId}`
//! - `GET  /console/v1/accounts/{accountId}/projects`
//! - `GET  /console/v1/accounts/{accountId}/projects/{projectId}/keys`
//! - `GET  /console/v1/accounts/{accountId}/activity?start=YYYY-MM-DD&end=YYYY-MM-DD`
//! - `POST /console/v1/accounts/{accountId}/projects/{projectId}/keys`
//! - `POST /console/v1/accounts/{accountId}/projects/{projectId}/keys/provisioning/{operationId}/confirm`
//!
//! Destructive operations (delete, revoke, block, member/project/rule edits) are intentionally
//! not implemented.

use crate::browser;
use crate::gateway::{self, GatewayError};
use crate::store::{CostTotals, MgmtCache, MgmtKeyMeta, MgmtProject};
use crate::{Result, SecretString};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

const MAX_PROJECTS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenParseError {
    LooksLikeApiKey,
    InvalidFormat,
}

impl TokenParseError {
    pub fn localized(self, ja: bool) -> &'static str {
        match (self, ja) {
            (Self::LooksLikeApiKey, true) => {
                "これは API キーのようです。メイン画面の a から追加してください。"
            }
            (Self::LooksLikeApiKey, false) => {
                "This looks like an API key. Press a on the main screen to add it."
            }
            (Self::InvalidFormat, true) => {
                "マネジメントトークンの形式が正しくありません (mgmt_... で始まります)。"
            }
            (Self::InvalidFormat, false) => {
                "Invalid management token format (must start with mgmt_...)."
            }
        }
    }
}

/// Parses `mgmt_<accountId>_g<generation>_<random>` and validates `accountId` (`^[A-Za-z0-9_-]{1,64}$`).
/// Rejects `sk-...` API keys with a dedicated error so the UI can guide the user.
pub fn parse_mgmt_account_id(token: &str) -> std::result::Result<String, TokenParseError> {
    if token.starts_with("sk-") {
        return Err(TokenParseError::LooksLikeApiKey);
    }
    if !gateway::is_valid_api_key(token) {
        return Err(TokenParseError::InvalidFormat);
    }
    let Some(rest) = token.strip_prefix("mgmt_") else {
        return Err(TokenParseError::InvalidFormat);
    };
    let bytes = rest.as_bytes();
    for i in 0..bytes.len() {
        if bytes.get(i..i + 2) != Some(b"_g") {
            continue;
        }
        let mut j = i + 2;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j == i + 2 || bytes.get(j) != Some(&b'_') || j + 1 >= bytes.len() {
            continue;
        }
        let account_id = &rest[..i];
        if browser::is_valid_id(account_id) {
            return Ok(account_id.to_string());
        }
    }
    Err(TokenParseError::InvalidFormat)
}

/// Generates a random UUID v4 using `/dev/urandom` (no extra crate).
pub fn new_uuid_v4() -> Result<String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    ))
}

/// Howard Hinnant's days-since-1970-01-01 to civil `(year, month, day)`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y as i32, m as u32, d as u32)
}

/// Returns today's JST (`UTC+9`) civil date `(year, month, day)`.
pub fn jst_today_ymd(now_unix: u64) -> (i32, u32, u32) {
    let jst_days = ((now_unix.saturating_add(9 * 3600)) / 86_400) as i64;
    civil_from_days(jst_days)
}

/// Returns `(YYYY-MM-01, YYYY-MM-DD)` in JST for the current calendar month.
pub fn jst_month_range(now_unix: u64) -> (String, String) {
    let (y, m, d) = jst_today_ymd(now_unix);
    (format!("{y:04}-{m:02}-01"), format!("{y:04}-{m:02}-{d:02}"))
}

/// Returns `YYYYMMDD` in JST (used for the default issued key name `lolipoper-YYYYMMDD`).
pub fn jst_today_compact(now_unix: u64) -> String {
    let (y, m, d) = jst_today_ymd(now_unix);
    format!("{y:04}{m:02}{d:02}")
}

/// Returns `YYYY-MM-DD` for JST today + `days`.
pub fn jst_date_plus_days(now_unix: u64, days: u32) -> String {
    let jst_days = ((now_unix.saturating_add(9 * 3600)) / 86_400) as i64 + i64::from(days);
    let (y, m, d) = civil_from_days(jst_days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Formats `YYYY-MM-DD...` as compact `M/D` (e.g. `2027-01-01T00:00:00Z` -> `1/1`).
pub fn format_reset_short(iso: &str) -> Option<String> {
    let ymd = iso.get(..10)?;
    let mut parts = ymd.split('-');
    let _y: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(format!("{m}/{d}"))
}

/// Formats `YYYY-MM-DD...` as `YYYY-MM-DD`.
pub fn format_reset_ymd(iso: &str) -> Option<&str> {
    let ymd = iso.get(..10)?;
    (format_reset_short(ymd).is_some()).then_some(ymd)
}

/// Localized management-API error message (never echoes token values).
pub fn mgmt_error_message(err: &GatewayError, ja: bool) -> String {
    match err {
        GatewayError::Auth(401) => if ja {
            "このトークンは無効または有効期限切れです (HTTP 401)。"
        } else {
            "This token is invalid or expired (HTTP 401)."
        }
        .into(),
        GatewayError::Auth(403) => if ja {
            "オーナー権限がありません (HTTP 403)。組織オーナー発行のトークンが必要です。"
        } else {
            "Owner role required (HTTP 403). Use a token issued by an org owner."
        }
        .into(),
        _ => err.localized(ja),
    }
}

fn de_opt_f64<'de, D>(de: D) -> std::result::Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Num(f64),
        Str(String),
    }
    Ok(Option::<NumOrStr>::deserialize(de)?.and_then(|v| match v {
        NumOrStr::Num(n) if n.is_finite() => Some(n),
        NumOrStr::Str(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
        _ => None,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountInfo {
    pub account_id: String,
    pub display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountResp {
    #[serde(default)]
    account_id: String,
    #[serde(default)]
    display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsResp {
    #[serde(default)]
    projects: Vec<ProjectItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectItem {
    project_id: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    metadata: Option<ProjectItemMeta>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectItemMeta {
    #[serde(default)]
    key_count: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeysResp {
    #[serde(default)]
    keys: Vec<RemoteKeyItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteKeyItem {
    key_id: String,
    #[serde(default)]
    key_alias: Option<String>,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default)]
    blocked: bool,
    #[serde(default)]
    next_budget_reset_at: Option<String>,
}

#[derive(Deserialize)]
struct ActivityResp {
    #[serde(default)]
    data: Vec<ActivityRow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityRow {
    #[serde(default)]
    date: String,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    totals: ActivityTotals,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityTotals {
    #[serde(default)]
    charge: Option<ActivityCharge>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityCharge {
    #[serde(default, deserialize_with = "de_opt_f64")]
    jpy_cost: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateKeyBody<'a> {
    key_alias: &'a str,
    expires_in_days: u32,
    operation_id: &'a str,
    attempt_id: &'a str,
    recovery: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfirmKeyBody<'a> {
    attempt_id: &'a str,
}

#[derive(Deserialize)]
struct CreateKeyResp {
    key: CreatedKeyBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatedKeyBody {
    key_id: String,
    #[serde(default)]
    key_alias: Option<String>,
    key: String,
}

pub struct IssuedKey {
    pub key_id: String,
    pub key_alias: String,
    pub secret: SecretString,
}

fn read_response_bytes(
    res: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> std::result::Result<Vec<u8>, (GatewayError, Option<u64>)> {
    let mut res = match res {
        Ok(r) => r,
        Err(ureq::Error::Timeout(_)) => return Err((GatewayError::Network(true), None)),
        Err(_) => return Err((GatewayError::Network(false), None)),
    };
    let ra = gateway::retry_after(&res);
    match res.status().as_u16() {
        200..=299 => res
            .body_mut()
            .with_config()
            .limit(gateway::MAX_BODY_BYTES)
            .read_to_vec()
            .map_err(|_| (GatewayError::Http(0), None)),
        c @ (401 | 403) => Err((GatewayError::Auth(c), None)),
        429 => Err((GatewayError::RateLimited(ra), ra)),
        c => Err((GatewayError::Http(c), ra)),
    }
}

fn mgmt_get<T: serde::de::DeserializeOwned>(
    base: &str,
    path: &str,
    token: &str,
) -> std::result::Result<T, GatewayError> {
    if !gateway::is_valid_api_key(token) {
        return Err(GatewayError::InvalidKey);
    }
    let auth = SecretString::new(format!("Bearer {token}"));
    let mut last_err = GatewayError::Network(false);
    for attempt in 0..2 {
        let res = gateway::shared_agent()
            .get(format!("{base}{path}"))
            .header("Authorization", &*auth)
            .header(
                "User-Agent",
                concat!("lolipoper/", env!("CARGO_PKG_VERSION")),
            )
            .call();
        match read_response_bytes(res) {
            Ok(bytes) => {
                return serde_json::from_slice::<T>(&bytes).map_err(|_| GatewayError::Http(0));
            }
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

/// Sends a single non-retried POST to `/console/v1/...`, returning raw bytes so callers
/// can zeroize secret responses immediately after parsing.
fn mgmt_post_raw<B: Serialize>(
    base: &str,
    path: &str,
    token: &str,
    body: &B,
) -> std::result::Result<Vec<u8>, GatewayError> {
    if !gateway::is_valid_api_key(token) {
        return Err(GatewayError::InvalidKey);
    }
    let auth = SecretString::new(format!("Bearer {token}"));
    let res = gateway::shared_agent()
        .post(format!("{base}{path}"))
        .header("Authorization", &*auth)
        .header(
            "User-Agent",
            concat!("lolipoper/", env!("CARGO_PKG_VERSION")),
        )
        .send_json(body);
    read_response_bytes(res).map_err(|(e, _)| e)
}

fn zeroize_bytes(buf: &mut Vec<u8>) {
    for b in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    buf.clear();
}

pub fn get_account(
    base: &str,
    token: &str,
    account_id: &str,
) -> std::result::Result<AccountInfo, GatewayError> {
    if !browser::is_valid_id(account_id) {
        return Err(GatewayError::InvalidKey);
    }
    let resp: AccountResp = mgmt_get(base, &format!("/console/v1/accounts/{account_id}"), token)?;
    let id = if browser::is_valid_id(&resp.account_id) {
        resp.account_id
    } else {
        account_id.to_string()
    };
    let name = gateway::sanitize_text(&resp.display_name, 128);
    let display_name = if name.trim().is_empty() {
        id.clone()
    } else {
        name
    };
    Ok(AccountInfo {
        account_id: id,
        display_name,
    })
}

pub fn list_projects(
    base: &str,
    token: &str,
    account_id: &str,
) -> std::result::Result<Vec<MgmtProject>, GatewayError> {
    if !browser::is_valid_id(account_id) {
        return Err(GatewayError::InvalidKey);
    }
    let resp: ProjectsResp = mgmt_get(
        base,
        &format!("/console/v1/accounts/{account_id}/projects"),
        token,
    )?;
    Ok(resp
        .projects
        .into_iter()
        .filter(|p| {
            browser::is_valid_id(&p.project_id)
                && !matches!(p.status.as_deref(), Some("deleted" | "archived"))
        })
        .take(MAX_PROJECTS)
        .map(|p| {
            let name = gateway::sanitize_text(&p.display_name, 128);
            MgmtProject {
                display_name: if name.trim().is_empty() {
                    p.project_id.clone()
                } else {
                    name
                },
                project_id: p.project_id,
                key_count: p.metadata.and_then(|m| m.key_count),
            }
        })
        .collect())
}

pub fn list_project_keys(
    base: &str,
    token: &str,
    account_id: &str,
    project_id: &str,
) -> std::result::Result<Vec<MgmtKeyMeta>, GatewayError> {
    if !browser::is_valid_id(account_id) || !browser::is_valid_id(project_id) {
        return Err(GatewayError::InvalidKey);
    }
    let resp: KeysResp = mgmt_get(
        base,
        &format!("/console/v1/accounts/{account_id}/projects/{project_id}/keys"),
        token,
    )?;
    Ok(resp
        .keys
        .into_iter()
        .filter(|k| browser::is_valid_id(&k.key_id))
        .map(|k| MgmtKeyMeta {
            key_id: k.key_id,
            project_id: project_id.to_string(),
            key_alias: k
                .key_alias
                .map(|a| gateway::sanitize_text(&a, 128))
                .unwrap_or_default(),
            blocked: k.blocked,
            next_budget_reset_at: k
                .next_budget_reset_at
                .map(|s| gateway::sanitize_text(&s, 64)),
            expires_at: k.expires_at.map(|s| gateway::sanitize_text(&s, 64)),
        })
        .collect())
}

fn aggregate_activity(
    rows: &[ActivityRow],
    today_ymd: &str,
) -> (CostTotals, HashMap<String, CostTotals>) {
    let mut org = CostTotals::default();
    let mut by_project: HashMap<String, CostTotals> = HashMap::new();
    for row in rows {
        let jpy = row
            .totals
            .charge
            .as_ref()
            .and_then(|c| c.jpy_cost)
            .unwrap_or(0.0);
        if !jpy.is_finite() || jpy <= 0.0 {
            continue;
        }
        let is_today = row.date.get(..10) == Some(today_ymd);
        org.month_jpy += jpy;
        if is_today {
            org.today_jpy += jpy;
        }
        if let Some(pid) = row
            .project_id
            .as_deref()
            .filter(|id| browser::is_valid_id(id))
        {
            let entry = by_project.entry(pid.to_string()).or_default();
            entry.month_jpy += jpy;
            if is_today {
                entry.today_jpy += jpy;
            }
        }
    }
    (org, by_project)
}

pub fn get_activity_costs(
    base: &str,
    token: &str,
    account_id: &str,
    now_unix: u64,
) -> std::result::Result<(CostTotals, HashMap<String, CostTotals>), GatewayError> {
    if !browser::is_valid_id(account_id) {
        return Err(GatewayError::InvalidKey);
    }
    let (start, today) = jst_month_range(now_unix);
    let resp: ActivityResp = mgmt_get(
        base,
        &format!("/console/v1/accounts/{account_id}/activity?start={start}&end={today}"),
        token,
    )?;
    Ok(aggregate_activity(&resp.data, &today))
}

/// Fetches account, projects, per-project keys, and JST month/today activity costs into a
/// non-secret `MgmtCache` snapshot (preserving previous costs on activity 429).
pub fn fetch_snapshot(
    base: &str,
    token: &str,
    account_id: &str,
    prev: Option<&MgmtCache>,
    now_unix: u64,
) -> std::result::Result<MgmtCache, GatewayError> {
    let acct = get_account(base, token, account_id)?;
    let projects = list_projects(base, token, &acct.account_id)?;
    let mut keys = Vec::new();
    for p in &projects {
        match list_project_keys(base, token, &acct.account_id, &p.project_id) {
            Ok(mut pkeys) => keys.append(&mut pkeys),
            Err(e @ GatewayError::Auth(_)) => return Err(e),
            Err(_) => {}
        }
    }
    let (org_cost, project_costs, rate_limited) =
        match get_activity_costs(base, token, &acct.account_id, now_unix) {
            Ok((org, by_proj)) => (org, by_proj, false),
            Err(e @ GatewayError::Auth(_)) => return Err(e),
            Err(GatewayError::RateLimited(_)) => (
                prev.map(|c| c.org_cost.clone()).unwrap_or_default(),
                prev.map(|c| c.project_costs.clone()).unwrap_or_default(),
                true,
            ),
            Err(_) => (
                prev.map(|c| c.org_cost.clone()).unwrap_or_default(),
                prev.map(|c| c.project_costs.clone()).unwrap_or_default(),
                false,
            ),
        };
    Ok(MgmtCache {
        account_id: acct.account_id,
        display_name: acct.display_name,
        projects,
        keys,
        org_cost,
        project_costs,
        auth_error: None,
        rate_limited,
        updated_at: now_unix,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateKeyReq {
    pub project_id: String,
    pub key_alias: String,
    pub expires_in_days: u32,
    pub operation_id: String,
    pub attempt_id: String,
    pub recovery: bool,
}

/// Issues a new API key (`POST .../keys`). Supports `recovery: true` with the same
/// `operation_id` and `attempt_id` to recover safely from an unanswered response.
pub fn create_api_key(
    base: &str,
    token: &str,
    account_id: &str,
    req: &CreateKeyReq,
) -> std::result::Result<IssuedKey, GatewayError> {
    if !browser::is_valid_id(account_id)
        || !browser::is_valid_id(&req.project_id)
        || !browser::is_valid_id(&req.operation_id)
        || !browser::is_valid_id(&req.attempt_id)
        || !(1..=3650).contains(&req.expires_in_days)
    {
        return Err(GatewayError::InvalidKey);
    }
    let body = CreateKeyBody {
        key_alias: &req.key_alias,
        expires_in_days: req.expires_in_days,
        operation_id: &req.operation_id,
        attempt_id: &req.attempt_id,
        recovery: req.recovery,
    };
    let mut raw = mgmt_post_raw(
        base,
        &format!(
            "/console/v1/accounts/{account_id}/projects/{}/keys",
            req.project_id
        ),
        token,
        &body,
    )?;
    let parsed = serde_json::from_slice::<CreateKeyResp>(&raw);
    zeroize_bytes(&mut raw);
    let resp = parsed.map_err(|_| GatewayError::Http(0))?;
    let secret = SecretString::new(resp.key.key);
    if !gateway::is_valid_api_key(&secret) {
        return Err(GatewayError::Http(0));
    }
    let alias = resp
        .key
        .key_alias
        .map(|s| gateway::sanitize_text(&s, 128))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| gateway::sanitize_text(&req.key_alias, 128));
    Ok(IssuedKey {
        key_id: gateway::sanitize_text(&resp.key.key_id, 64),
        key_alias: alias,
        secret,
    })
}

/// Confirms a provisioned API key (`POST .../keys/provisioning/{operationId}/confirm`).
pub fn confirm_api_key(
    base: &str,
    token: &str,
    account_id: &str,
    project_id: &str,
    operation_id: &str,
    attempt_id: &str,
) -> std::result::Result<(), GatewayError> {
    if !browser::is_valid_id(account_id)
        || !browser::is_valid_id(project_id)
        || !browser::is_valid_id(operation_id)
        || !browser::is_valid_id(attempt_id)
    {
        return Err(GatewayError::InvalidKey);
    }
    let body = ConfirmKeyBody { attempt_id };
    let mut raw = mgmt_post_raw(
        base,
        &format!(
            "/console/v1/accounts/{account_id}/projects/{project_id}/keys/provisioning/{operation_id}/confirm"
        ),
        token,
        &body,
    )?;
    zeroize_bytes(&mut raw);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn serve_requests(
        responses: Vec<(u16, String)>,
    ) -> (String, mpsc::Receiver<(String, String, String)>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for (stream, (status, body)) in l.incoming().zip(responses) {
                let mut s = stream.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                r.read_line(&mut req_line).unwrap();
                let mut content_len = 0usize;
                let mut auth = String::new();
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization") {
                            auth = v.trim().to_string();
                        }
                    }
                }
                let mut req_body = vec![0u8; content_len];
                if content_len > 0 {
                    r.read_exact(&mut req_body).unwrap();
                }
                let _ = tx.send((
                    req_line.trim().to_string(),
                    auth,
                    String::from_utf8_lossy(&req_body).into_owned(),
                ));
                write!(
                    s,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (base, rx)
    }

    #[test]
    fn token_parsing_extracts_account_id_and_rejects_bad_inputs() {
        assert_eq!(
            parse_mgmt_account_id("mgmt_acc_01JXYZ_g1_abc123def456"),
            Ok("acc_01JXYZ".into())
        );
        assert_eq!(
            parse_mgmt_account_id("mgmt_00000000-0000-4000-8000-000000000001_g2_rand_tail"),
            Ok("00000000-0000-4000-8000-000000000001".into())
        );
        assert_eq!(
            parse_mgmt_account_id("sk-test-api-key-12345"),
            Err(TokenParseError::LooksLikeApiKey)
        );
        for bad in [
            "",
            "mgmt_",
            "mgmt__g1_abc",
            "mgmt_acc_g_abc",
            "mgmt_acc_g1_",
            "mgmt_bad/id_g1_abc",
            "mgmt_acc_g1_bad\nline",
            "other_acc_g1_abc",
        ] {
            assert_eq!(
                parse_mgmt_account_id(bad),
                Err(TokenParseError::InvalidFormat),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn uuid_v4_and_jst_date_helpers() {
        let u1 = new_uuid_v4().unwrap();
        let u2 = new_uuid_v4().unwrap();
        assert_ne!(u1, u2);
        assert_eq!(u1.len(), 36);
        assert_eq!(&u1[14..15], "4");
        assert!(matches!(&u1[19..20], "8" | "9" | "a" | "b"));
        assert!(browser::is_valid_id(&u1));

        // 2026-12-10T16:00:00Z == 2026-12-11T01:00:00+09:00 (JST crosses midnight!)
        // Unix timestamp for 2026-12-10T16:00:00Z = 1796918400
        let ts = 1_796_918_400u64;
        assert_eq!(jst_today_ymd(ts), (2026, 12, 11));
        assert_eq!(
            jst_month_range(ts),
            ("2026-12-01".into(), "2026-12-11".into())
        );
        assert_eq!(jst_today_compact(ts), "20261211");
        assert_eq!(jst_date_plus_days(ts, 30), "2027-01-10");
        assert_eq!(
            format_reset_short("2027-01-01T00:00:00Z"),
            Some("1/1".into())
        );
        assert_eq!(
            format_reset_short("2026-12-15T15:00:00Z"),
            Some("12/15".into())
        );
        assert_eq!(format_reset_ymd("2027-01-01T00:00:00Z"), Some("2027-01-01"));
    }

    #[test]
    fn fetch_snapshot_aggregates_projects_keys_and_jst_activity() {
        let acc = "00000000-0000-4000-8000-000000000001";
        let pj1 = "00000000-0000-4000-8000-000000000011";
        let pj2 = "00000000-0000-4000-8000-000000000022";
        let (base, rx) = serve_requests(vec![
            (
                200,
                format!(r#"{{"accountId":"{acc}","displayName":"Example Org","kind":"team","status":"active"}}"#),
            ),
            (
                200,
                format!(
                    r#"{{"projects":[{{"projectId":"{pj1}","displayName":"default-project","status":"active","metadata":{{"keyCount":2}}}},{{"projectId":"{pj2}","displayName":"sandbox","status":"active","metadata":{{"keyCount":1}}}}]}}"#
                ),
            ),
            (
                200,
                r#"{"keys":[{"keyId":"key-001","keyAlias":"dev-key","blocked":false,"nextBudgetResetAt":"2027-01-01T00:00:00Z"},{"keyId":"key-002","keyAlias":"paused-key","blocked":true}]}"#.into(),
            ),
            (
                200,
                r#"{"keys":[{"keyId":"key-003","keyAlias":"sandbox-key","blocked":false}]}"#.into(),
            ),
            (
                200,
                format!(
                    r#"{{"data":[{{"date":"2026-12-11","projectId":"{pj1}","totals":{{"charge":{{"jpyCost":85.0}}}}}},{{"date":"2026-12-03","projectId":"{pj1}","totals":{{"charge":{{"jpyCost":"1155.0"}}}}}},{{"date":"2026-12-11","projectId":"{pj2}","totals":{{"charge":{{"jpyCost":35.0}}}}}}]}}"#
                ),
            ),
        ]);
        let tok = format!("mgmt_{acc}_g1_dummysecret");
        let cache = fetch_snapshot(&base, &tok, acc, None, 1_796_918_400).unwrap();
        assert_eq!(cache.display_name, "Example Org");
        assert_eq!(cache.projects.len(), 2);
        assert_eq!(cache.keys.len(), 3);
        assert!(
            cache
                .keys
                .iter()
                .any(|k| k.key_id == "key-002" && k.blocked)
        );
        assert!((cache.org_cost.today_jpy - 120.0).abs() < 1e-6);
        assert!((cache.org_cost.month_jpy - 1275.0).abs() < 1e-6);
        let pj1_cost = cache.project_costs.get(pj1).unwrap();
        assert!((pj1_cost.today_jpy - 85.0).abs() < 1e-6);
        assert!((pj1_cost.month_jpy - 1240.0).abs() < 1e-6);

        let mut reqs = Vec::new();
        while let Ok(r) = rx.try_recv() {
            reqs.push(r);
        }
        assert_eq!(reqs.len(), 5);
        assert!(reqs[4].0.contains("start=2026-12-01&end=2026-12-11"));
        assert!(
            reqs.iter()
                .all(|(_, auth, _)| auth == &format!("Bearer {tok}"))
        );
    }

    #[test]
    fn create_recovery_and_confirm_reuse_same_operation_and_attempt_ids() {
        let acc = "00000000-0000-4000-8000-000000000001";
        let pj = "00000000-0000-4000-8000-000000000011";
        let op = "11111111-1111-4111-8111-111111111111";
        let att = "22222222-2222-4222-8222-222222222222";
        let (base, rx) = serve_requests(vec![
            (
                201,
                r#"{"key":{"keyId":"key-new-1","keyAlias":"lolipoper-20261210","key":"sk-dummy-issued-secret"}}"#.into(),
            ),
            (200, r#"{"ok":true}"#.into()),
        ]);
        let tok = format!("mgmt_{acc}_g1_dummysecret");
        let issued = create_api_key(
            &base,
            &tok,
            acc,
            &CreateKeyReq {
                project_id: pj.into(),
                key_alias: "lolipoper-20261210".into(),
                expires_in_days: 30,
                operation_id: op.into(),
                attempt_id: att.into(),
                recovery: true,
            },
        )
        .unwrap();
        assert_eq!(issued.key_id, "key-new-1");
        assert_eq!(&*issued.secret, "sk-dummy-issued-secret");
        confirm_api_key(&base, &tok, acc, pj, op, att).unwrap();

        let req1 = rx.recv().unwrap();
        let req2 = rx.recv().unwrap();
        assert!(
            req1.0.starts_with(&format!(
                "POST /console/v1/accounts/{acc}/projects/{pj}/keys"
            )),
            "{req1:?}"
        );
        let j1: serde_json::Value = serde_json::from_str(&req1.2).unwrap();
        assert_eq!(j1["operationId"], op);
        assert_eq!(j1["attemptId"], att);
        assert_eq!(j1["recovery"], true);
        assert_eq!(j1["expiresInDays"], 30);
        assert!(
            req2.0.starts_with(&format!(
                "POST /console/v1/accounts/{acc}/projects/{pj}/keys/provisioning/{op}/confirm"
            )),
            "{req2:?}"
        );
        let j2: serde_json::Value = serde_json::from_str(&req2.2).unwrap();
        assert_eq!(j2["attemptId"], att);
    }
}
