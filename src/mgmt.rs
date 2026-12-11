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
use crate::store::{self, CostTotals, MgmtCache, MgmtKeyMeta, MgmtProject, State};
use crate::{Result, SecretString};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

const MAX_PROJECTS: usize = 50;
pub const REFRESH_SECS: u64 = 300;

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
    let rest = token
        .strip_prefix("mgmt_")
        .ok_or(TokenParseError::InvalidFormat)?;
    for (i, _) in rest.match_indices("_g") {
        let Some((generation, tail)) = rest[i + 2..].split_once('_') else {
            continue;
        };
        if !generation.is_empty()
            && generation.bytes().all(|b| b.is_ascii_digit())
            && !tail.is_empty()
        {
            let account_id = &rest[..i];
            if browser::is_valid_id(account_id) {
                return Ok(account_id.to_string());
            }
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
    let h = crate::hex_encode(&b);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountInfo {
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsResp {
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

#[derive(Debug, PartialEq)]
pub struct IssuedKey {
    pub key_id: String,
    pub key_alias: String,
    pub secret: SecretString,
}

fn mgmt_get<T: serde::de::DeserializeOwned>(
    base: &str,
    path: &str,
    token: &str,
) -> std::result::Result<T, GatewayError> {
    let bytes = gateway::get_bytes(base, path, token)?;
    serde_json::from_slice::<T>(&bytes).map_err(|_| GatewayError::Http(0))
}

pub fn get_account(
    base: &str,
    token: &str,
    account_id: &str,
) -> std::result::Result<AccountInfo, GatewayError> {
    if !browser::is_valid_id(account_id) {
        return Err(GatewayError::InvalidKey);
    }
    let resp: AccountInfo = mgmt_get(base, &format!("/console/v1/accounts/{account_id}"), token)?;
    if !resp.account_id.is_empty() && resp.account_id != account_id {
        return Err(GatewayError::Http(0));
    }
    let id = account_id.to_owned();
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
    projects_for_snapshot(base, token, account_id).map(|(projects, _)| projects)
}

fn projects_for_snapshot(
    base: &str,
    token: &str,
    account_id: &str,
) -> std::result::Result<(Vec<MgmtProject>, bool), GatewayError> {
    if !browser::is_valid_id(account_id) {
        return Err(GatewayError::InvalidKey);
    }
    let resp: ProjectsResp = mgmt_get(
        base,
        &format!("/console/v1/accounts/{account_id}/projects"),
        token,
    )?;
    let count = resp.projects.len();
    let projects: Vec<_> = resp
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
        .collect();
    let complete = projects.len() == count;
    Ok((projects, complete))
}

fn list_project_keys(
    base: &str,
    token: &str,
    account_id: &str,
    project_id: &str,
) -> std::result::Result<(Vec<MgmtKeyMeta>, bool), GatewayError> {
    if !browser::is_valid_id(account_id) || !browser::is_valid_id(project_id) {
        return Err(GatewayError::InvalidKey);
    }
    let resp: KeysResp = mgmt_get(
        base,
        &format!("/console/v1/accounts/{account_id}/projects/{project_id}/keys"),
        token,
    )?;
    let count = resp.keys.len();
    let keys: Vec<_> = resp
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
        .collect();
    let complete = keys.len() == count;
    Ok((keys, complete))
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
/// non-secret `MgmtCache` snapshot. A rate limit ends the entire pass.
fn fetch_snapshot(
    base: &str,
    token: &str,
    account_id: &str,
    prev: Option<&MgmtCache>,
    now_unix: u64,
) -> std::result::Result<MgmtCache, GatewayError> {
    let acct = get_account(base, token, account_id)?;
    let (projects, mut keys_complete) = projects_for_snapshot(base, token, &acct.account_id)?;
    let mut keys = Vec::new();
    for p in &projects {
        match list_project_keys(base, token, &acct.account_id, &p.project_id) {
            Ok((mut pkeys, complete)) => {
                keys_complete &=
                    complete && p.key_count.is_none_or(|count| pkeys.len() as u64 >= count);
                keys.append(&mut pkeys);
            }
            Err(e @ (GatewayError::Auth(_) | GatewayError::RateLimited(_))) => return Err(e),
            Err(_) => keys_complete = false,
        }
    }
    let (org_cost, project_costs, cost_updated_at) =
        match get_activity_costs(base, token, &acct.account_id, now_unix) {
            Ok((org, by_proj)) => (Some(org), by_proj, Some(now_unix)),
            Err(e @ (GatewayError::Auth(_) | GatewayError::RateLimited(_))) => return Err(e),
            Err(_) => (
                prev.and_then(|c| c.org_cost.clone()),
                prev.map(|c| c.project_costs.clone()).unwrap_or_default(),
                prev.and_then(|c| c.cost_updated_at),
            ),
        };
    Ok(MgmtCache {
        account_id: acct.account_id,
        display_name: acct.display_name,
        keys,
        org_cost,
        cost_updated_at,
        project_costs,
        auth_error: None,
        keys_complete,
        ..MgmtCache::default()
    })
}

/// Shared by the launcher and the sidebar's short-lived refresh command.
pub fn refresh_cache(dir: &Path, manual: bool) -> Result<Option<MgmtCache>> {
    // Single-flight refreshes, while registration and deletion remain free to acquire mgmt.lock.
    let refresh = store::open_lock(dir, "mgmt-refresh.lock")?;
    match refresh.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(e) => return Err(std::io::Error::from(e).into()),
    }
    let lock = store::open_lock(dir, "mgmt.lock")?;
    lock.lock()?;
    let Some(meta) = State::load(dir)?.mgmt else {
        return Ok(None);
    };
    let prior = store::load_mgmt_cache(dir).filter(|cache| cache.belongs_to(&meta));
    if !manual
        && prior
            .as_ref()
            .is_some_and(|cache| !cache.can_auto_refresh(store::now_unix()))
    {
        return Ok(prior);
    }
    let token = store::get_mgmt_token(dir);
    lock.unlock()?;

    let result = token.and_then(|token| {
        fetch_snapshot(
            &gateway::base_url(),
            &token,
            &meta.account_id,
            prior.as_ref(),
            store::now_unix(),
        )
    });
    lock.lock()?;
    if State::load(dir)?.mgmt.as_ref() != Some(&meta) {
        return Ok(None);
    }
    let mut cache = match result {
        Ok(cache) => cache,
        Err(error @ (GatewayError::Auth(_) | GatewayError::RateLimited(_))) => {
            let mut cache = prior.unwrap_or_default();
            cache.account_id = meta.account_id;
            cache.display_name = meta.display_name;
            cache.auth_error = match error {
                GatewayError::Auth(code) => Some(code),
                _ => None,
            };
            cache.keys_complete = false;
            cache.rate_limited = matches!(error, GatewayError::RateLimited(_));
            if let GatewayError::RateLimited(retry_after) = error {
                let streak = cache.rate_limit_streak.saturating_add(1);
                let now = store::now_unix();
                let delay = crate::panel::jittered(REFRESH_SECS << (streak - 1).min(3), now)
                    .as_secs()
                    .max(retry_after.unwrap_or_default());
                cache.retry_at = now.saturating_add(delay);
                cache.rate_limit_streak = streak;
            }
            cache
        }
        Err(error) => return Err(error.into()),
    };
    cache.revision = meta.revision;
    store::save_mgmt_cache(dir, &cache)?;
    Ok(Some(cache))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateKeyReq {
    #[serde(skip_serializing)]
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
    let mut raw = gateway::post_bytes(
        base,
        &format!(
            "/console/v1/accounts/{account_id}/projects/{}/keys",
            req.project_id
        ),
        token,
        req,
    )?;
    let parsed = serde_json::from_slice::<CreateKeyResp>(&raw);
    crate::zeroize_slice(&mut raw);
    raw.clear();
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
    let body = serde_json::json!({ "attemptId": attempt_id });
    gateway::post_bytes(
        base,
        &format!(
            "/console/v1/accounts/{account_id}/projects/{project_id}/keys/provisioning/{operation_id}/confirm"
        ),
        token,
        &body,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::mock::serve_detailed;

    fn serve_json(
        responses: Vec<(u16, String)>,
    ) -> (
        String,
        std::sync::mpsc::Receiver<crate::gateway::mock::RecordedReq>,
    ) {
        serve_detailed(
            responses
                .into_iter()
                .map(|(status, body)| (status, String::new(), body))
                .collect(),
        )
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
        let (base, rx) = serve_json(vec![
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
        assert_eq!(cache.keys.len(), 3);
        assert!(
            cache
                .keys
                .iter()
                .any(|k| k.key_id == "key-002" && k.blocked)
        );
        assert!((cache.org_cost.as_ref().unwrap().today_jpy - 120.0).abs() < 1e-6);
        assert!((cache.org_cost.as_ref().unwrap().month_jpy - 1275.0).abs() < 1e-6);
        let pj1_cost = cache.project_costs.get(pj1).unwrap();
        assert!((pj1_cost.today_jpy - 85.0).abs() < 1e-6);
        assert!((pj1_cost.month_jpy - 1240.0).abs() < 1e-6);

        let mut reqs = Vec::new();
        while let Ok(r) = rx.try_recv() {
            reqs.push(r);
        }
        assert_eq!(reqs.len(), 5);
        assert!(reqs[4].line.contains("start=2026-12-01&end=2026-12-11"));
        assert!(reqs.iter().all(|r| r.auth == format!("Bearer {tok}")));
    }

    #[test]
    fn project_rate_limit_stops_snapshot_and_preserves_retry_after() {
        let (base, _) = gateway::mock::serve_detailed(vec![
            (200, String::new(), r#"{"accountId":"test-org"}"#.into()),
            (
                200,
                String::new(),
                r#"{"projects":[{"projectId":"first"},{"projectId":"second"}]}"#.into(),
            ),
            (429, "Retry-After: 900\r\n".into(), "{}".into()),
        ]);
        assert!(matches!(
            fetch_snapshot(&base, "mgmt_test-org_g1_dummy", "test-org", None, 100),
            Err(GatewayError::RateLimited(Some(900)))
        ));
    }

    #[test]
    fn partial_project_keys_allow_only_exact_id_matches() {
        let (base, _) = serve_json(vec![
            (200, r#"{"accountId":"test-org"}"#.into()),
            (
                200,
                r#"{"projects":[{"projectId":"first"},{"projectId":"second"}]}"#.into(),
            ),
            (400, "{}".into()),
            (
                200,
                r#"{"keys":[{"keyId":"key-second","keyAlias":"dev","blocked":true}]}"#.into(),
            ),
            (200, r#"{"data":[]}"#.into()),
        ]);
        let cache = fetch_snapshot(&base, "mgmt_test-org_g1_dummy", "test-org", None, 100).unwrap();
        let mut key = store::SavedKey {
            id: "k1".into(),
            label: "dev".into(),
            remote_key_id: None,
            project_id: None,
        };
        assert!(!cache.keys_complete);
        assert!(cache.match_key(&key).is_none());
        key.remote_key_id = Some("key-second".into());
        assert!(cache.match_key(&key).unwrap().blocked);
    }

    #[test]
    fn create_recovery_and_confirm_reuse_same_operation_and_attempt_ids() {
        let acc = "00000000-0000-4000-8000-000000000001";
        let pj = "00000000-0000-4000-8000-000000000011";
        let op = "11111111-1111-4111-8111-111111111111";
        let att = "22222222-2222-4222-8222-222222222222";
        let (base, rx) = serve_json(vec![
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
            req1.line.starts_with(&format!(
                "POST /console/v1/accounts/{acc}/projects/{pj}/keys"
            )),
            "{}",
            req1.line
        );
        let j1: serde_json::Value = serde_json::from_str(&req1.body).unwrap();
        assert_eq!(j1["operationId"], op);
        assert_eq!(j1["attemptId"], att);
        assert_eq!(j1["recovery"], true);
        assert_eq!(j1["expiresInDays"], 30);
        assert!(j1.get("projectId").is_none());
        assert!(
            req2.line.starts_with(&format!(
                "POST /console/v1/accounts/{acc}/projects/{pj}/keys/provisioning/{op}/confirm"
            )),
            "{}",
            req2.line
        );
        let j2: serde_json::Value = serde_json::from_str(&req2.body).unwrap();
        assert_eq!(j2["attemptId"], att);
    }
}
