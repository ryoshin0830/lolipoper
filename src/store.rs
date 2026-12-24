//! Saved keys, model choices, and local caches.
//! Key metadata lives in `state.json` (read-only inside herdr panes).
//! Model choices live in `models-state.json`, caches in `*-cache.json`.
//! Secrets live in the macOS Keychain or, elsewhere, in a 0600 file.

use crate::gateway::{self, GatewayError, KeyInfo, Providers};
use crate::{Result, SecretString, t};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Resolves the lolipoper config directory (`LOLIPOPER_DIR`, or `$XDG_CONFIG_HOME/lolipoper`,
/// or `$HOME/.config/lolipoper`). Rejects relative paths and unset `HOME` (S-04).
pub fn config_dir() -> Result<PathBuf> {
    config_dir_from(
        std::env::var_os("LOLIPOPER_DIR").map(PathBuf::from),
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

pub fn require_abs_dir(name: &str, path: PathBuf) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(if crate::is_ja() {
            format!("{name} には絶対パスを指定してください。")
        } else {
            format!("{name} must be an absolute path.")
        }
        .into());
    }
    Ok(path)
}

fn config_dir_from(
    lolipoper_dir: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Result<PathBuf> {
    if let Some(d) = lolipoper_dir.filter(|p| !p.as_os_str().is_empty()) {
        return require_abs_dir("LOLIPOPER_DIR", d);
    }
    // XDG Base Directory Specification: ignore relative XDG_CONFIG_HOME.
    if let Some(xdg) = xdg_config_home.filter(|p| !p.as_os_str().is_empty() && p.is_absolute()) {
        return Ok(xdg.join("lolipoper"));
    }
    match home.filter(|p| !p.as_os_str().is_empty() && p.is_absolute()) {
        Some(h) => Ok(h.join(".config").join("lolipoper")),
        None => Err(t(
            "HOME 環境変数が未設定または絶対パスではないため、設定ディレクトリを決定できません。",
            "HOME is unset or not an absolute path; cannot determine config directory.",
        )
        .into()),
    }
}

/// Validates a key ID against `^k[0-9a-f]{1,32}$` to prevent path traversal and
/// `security -i` command injection (S-01).
pub fn validate_id(id: &str) -> Result<()> {
    let Some(hex) = id.strip_prefix('k') else {
        return Err("invalid key id".into());
    };
    if hex.is_empty()
        || hex.len() > 32
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("invalid key id".into());
    }
    Ok(())
}

/// Ensures `path` exists as a private `0700` directory, tightening permissions if it already exists (S-05).
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Tightens `~/.config/lolipoper` and all managed subdirectories to `0700` (S-05).
pub fn harden_dir_tree(dir: &Path) -> Result<()> {
    ensure_private_dir(dir)?;
    for sub in [
        "keys", "bin", "shims", "herdr", "pi", "codex", "dsh", "state",
    ] {
        let p = dir.join(sub);
        if p.exists() {
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// Opens a stable lock file. Keep the returned handle alive for the duration of the lock.
pub fn open_lock(dir: &Path, name: &str) -> Result<fs::File> {
    ensure_private_dir(dir)?;
    Ok(fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(name))?)
}

/// Atomically writes to `path` via a unique sibling temp file (`create_new`, `mode`).
pub fn atomic_write_with<T>(
    path: &Path,
    mode: u32,
    write_fn: impl FnOnce(&mut fs::File) -> Result<T>,
) -> Result<T> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| -> Result<T> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        let out = write_fn(&mut f)?;
        f.sync_all().ok();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, path)?;
        Ok(out)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Atomically writes `data` to `path` via `atomic_write_with`.
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    atomic_write_with(path, mode, |f| Ok(f.write_all(data)?))
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(value)?, 0o600)
}

const MGMT_TOKEN_SLOT: &str = "mgmt-token";

fn validate_slot(slot: &str) -> Result<()> {
    if slot == MGMT_TOKEN_SLOT {
        return Ok(());
    }
    validate_id(slot)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedKey {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MgmtMeta {
    pub account_id: String,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub display_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MgmtProject {
    pub project_id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_count: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MgmtKeyMeta {
    pub key_id: String,
    pub project_id: String,
    #[serde(default)]
    pub key_alias: String,
    #[serde(default)]
    pub blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_budget_reset_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CostTotals {
    #[serde(default)]
    pub today_jpy: f64,
    #[serde(default)]
    pub month_jpy: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MgmtCache {
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub keys_complete: bool,
    #[serde(default)]
    pub retry_at: u64,
    #[serde(default)]
    pub rate_limit_streak: u32,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub keys: Vec<MgmtKeyMeta>,
    #[serde(default)]
    pub org_cost: Option<CostTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_updated_at: Option<u64>,
    #[serde(default)]
    pub project_costs: std::collections::HashMap<String, CostTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_error: Option<u16>,
    #[serde(default)]
    pub rate_limited: bool,
}

impl MgmtCache {
    pub fn belongs_to(&self, meta: &MgmtMeta) -> bool {
        self.account_id == meta.account_id && self.revision == meta.revision
    }

    pub fn can_auto_refresh(&self, now: u64) -> bool {
        self.auth_error.is_none() && self.retry_at <= now
    }

    /// Matches a saved API key to management API key metadata:
    /// 1. Exact `remote_key_id` match (for keys issued via lolipoper).
    /// 2. Unique `key_alias == saved.label` match across all projects (avoids ambiguous binding
    ///    when multiple projects share an identical key alias).
    pub fn match_key(&self, saved: &SavedKey) -> Option<&MgmtKeyMeta> {
        if let Some(rkid) = saved.remote_key_id.as_deref() {
            return self.keys.iter().find(|k| {
                k.key_id == rkid
                    && saved
                        .project_id
                        .as_deref()
                        .is_none_or(|pid| k.project_id == pid)
            });
        }
        if !self.keys_complete || saved.label.is_empty() {
            return None;
        }
        let mut iter = self.keys.iter().filter(|k| k.key_alias == saved.label);
        let first = iter.next()?;
        if iter.next().is_some() {
            return None;
        }
        Some(first)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub keys: Vec<SavedKey>,
    /// Id of the key used last; also the key the shims and panels use.
    #[serde(default)]
    pub last: Option<String>,
    /// Legacy fallback for model choices (new writes go to `models-state.json`).
    #[serde(default)]
    pub models: Models,
    /// Optional non-secret metadata for the configured management token (secret lives in key store).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mgmt: Option<MgmtMeta>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Models {
    /// Single active model ID applied across all harnesses (Claude Code, Codex, pi).
    /// Reads legacy `claude` field from pre-v2 `models-state.json` transparently.
    #[serde(default, alias = "claude")]
    pub active: Option<String>,
    /// Provider pinned for `active` (`None`: the gateway picks, as before). Only one
    /// (model, provider) pair is kept: picking another model clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// True once `/v1/models` has succeeded at least once for the current setup.
    #[serde(default)]
    pub fetched: bool,
}

impl Models {
    /// The model ID handed to the harnesses: `active`, or `<provider>/<vendor>/<model>`
    /// when a provider is pinned.
    pub fn routed(&self) -> Option<String> {
        let id = self.active.as_deref()?;
        Some(match self.provider.as_deref() {
            Some(p) if gateway::is_valid_provider(p) && !gateway::is_excluded_provider(p) => {
                gateway::routed_model_id(id, p)
            }
            _ => id.to_string(),
        })
    }

    /// Drops a pin to a provider the gateway cannot route.
    pub fn sanitized(mut self) -> Self {
        if self
            .provider
            .as_deref()
            .is_some_and(gateway::is_excluded_provider)
        {
            self.provider = None;
        }
        self
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct StatusCache {
    #[serde(default)]
    pub key_id: String,
    #[serde(default)]
    pub label: String,
    pub info: Option<KeyInfo>,
    pub error_short: Option<String>,
    #[serde(default)]
    pub auth_failed: bool,
    #[serde(default)]
    pub updated_at: u64,
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Relative age string from a Unix timestamp (no `date` subprocess needed).
pub fn age_label(updated_at: u64, ja: bool) -> String {
    let diff = now_unix().saturating_sub(updated_at);
    if diff < 60 {
        if ja {
            "たった今".into()
        } else {
            "now".into()
        }
    } else if diff < 3600 {
        let m = diff / 60;
        if ja {
            format!("{m}分前")
        } else {
            format!("{m}m ago")
        }
    } else {
        let h = diff / 3600;
        if ja {
            format!("{h}時間前")
        } else {
            format!("{h}h ago")
        }
    }
}

pub fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

impl State {
    pub fn load(dir: &Path) -> Result<State> {
        let path = dir.join("state.json");
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(e.into()),
        };
        let mut st: State = match serde_json::from_slice(&bytes) {
            Ok(s) => s,
            Err(_) => {
                // Back up corrupt state.json so the user can inspect or recover it (P1-3).
                let bak = dir.join(format!("state.json.corrupt.{}.bak", now_unix()));
                let _ = atomic_write(&bak, &bytes, 0o600);
                let _ = fs::remove_file(&path);
                return Err(if crate::is_ja() {
                    format!(
                        "{} が破損していたため {} に退避しました。もう一度 lolipoper を実行してください。",
                        path.display(),
                        bak.display()
                    )
                } else {
                    format!(
                        "{} was corrupt and has been backed up to {}. Please run lolipoper again.",
                        path.display(),
                        bak.display()
                    )
                }
                .into());
            }
        };
        // Validate all key IDs and sanitize labels loaded from disk (S-01, S-15).
        for k in &mut st.keys {
            validate_id(&k.id)?;
            k.label = crate::gateway::sanitize_text(&k.label, 128);
            k.remote_key_id = k
                .remote_key_id
                .take()
                .filter(|id| crate::browser::is_valid_id(id));
            k.project_id = k
                .project_id
                .take()
                .filter(|id| crate::browser::is_valid_id(id));
        }
        if let Some(last) = st.last.as_deref() {
            validate_id(last)?;
        }
        if let Some(m) = &mut st.mgmt {
            if !crate::browser::is_valid_id(&m.account_id) {
                return Err("invalid management account id".into());
            }
            m.display_name = crate::gateway::sanitize_text(&m.display_name, 128);
        }
        st.models = st.models.sanitized();
        Ok(st)
    }

    pub fn save_mgmt_token(
        &mut self,
        dir: &Path,
        token: &str,
        account_id: &str,
        display_name: &str,
    ) -> Result<()> {
        let lock = open_lock(dir, "mgmt.lock")?;
        lock.lock()?;
        let previous = self.mgmt.replace(MgmtMeta {
            account_id: account_id.into(),
            display_name: display_name.into(),
            revision: new_id()?,
        });
        if let Err(e) = self.save(dir) {
            self.mgmt = previous;
            return Err(e);
        }
        if let Err(e) = secret::set(dir, MGMT_TOKEN_SLOT, token, true) {
            self.mgmt = previous;
            self.save(dir)?;
            return Err(e);
        }
        // The previous cache's revision is invalid even if cleanup fails.
        let _ = remove_mgmt_cache(dir);
        Ok(())
    }

    pub fn delete_mgmt_token(&mut self, dir: &Path) -> Result<()> {
        let lock = open_lock(dir, "mgmt.lock")?;
        lock.lock()?;
        // Keep the registration available for retry until the secret is gone.
        secret::delete(dir, MGMT_TOKEN_SLOT)?;
        let previous = self.mgmt.take();
        if let Err(e) = self.save(dir) {
            self.mgmt = previous;
            return Err(e);
        }
        remove_mgmt_cache(dir)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        harden_dir_tree(dir)?;
        write_json(&dir.join("state.json"), self)
    }

    /// Stores the secret first, then the label, so a failed secret write leaves no entry.
    /// Rejects duplicate keys already stored in the key backend (P2-4).
    pub fn add(&mut self, dir: &Path, label: &str, secret: &str) -> Result<String> {
        self.add_with_meta(dir, label, secret, None, None)
    }

    /// Stores a new key along with optional management-API remote identifiers (used by the
    /// built-in key issuance wizard).
    pub fn add_with_meta(
        &mut self,
        dir: &Path,
        label: &str,
        secret: &str,
        remote_key_id: Option<String>,
        project_id: Option<String>,
    ) -> Result<String> {
        for existing in &self.keys {
            if let Ok(stored) = get_secret(dir, &existing.id)
                && &*stored == secret
            {
                return Err(if crate::is_ja() {
                    format!("このキーは既に登録されています ({})。", existing.label)
                } else {
                    format!("This key is already saved ({}).", existing.label)
                }
                .into());
            }
        }
        let mut id = new_id()?;
        while self.keys.iter().any(|k| k.id == id) {
            id = new_id()?;
        }
        secret::set(dir, &id, secret, false)?;
        let clean_label = crate::gateway::sanitize_text(label, 128);
        let label = if clean_label.trim().is_empty() {
            id.clone()
        } else {
            clean_label
        };
        self.keys.push(SavedKey {
            id: id.clone(),
            label,
            remote_key_id: remote_key_id.filter(|s| crate::browser::is_valid_id(s)),
            project_id: project_id.filter(|s| crate::browser::is_valid_id(s)),
        });
        if let Err(e) = self.save(dir) {
            self.keys.pop();
            secret::delete(dir, &id)?;
            return Err(e);
        }
        Ok(id)
    }

    pub fn delete(&mut self, dir: &Path, id: &str) -> Result<()> {
        validate_id(id)?;
        secret::delete(dir, id)?;
        self.keys.retain(|k| k.id != id);
        if self.last.as_deref() == Some(id) {
            self.last = None;
        }
        self.save(dir)
    }

    pub fn key_label(&self, id: &str) -> Option<&str> {
        self.keys
            .iter()
            .find(|k| k.id == id)
            .map(|k| k.label.as_str())
    }
}

fn read_models_state(dir: &Path) -> Models {
    read_json(&dir.join("models-state.json"))
        .unwrap_or_else(|| State::load(dir).map(|s| s.models).unwrap_or_default())
}

pub fn load_models(dir: &Path) -> Models {
    read_models_state(dir).sanitized()
}

/// The stored models before `sanitized()` drops an excluded provider pin, for migrations
/// that need to know a pin was there.
pub fn load_models_raw(dir: &Path) -> Models {
    read_models_state(dir)
}

pub fn save_models(dir: &Path, m: &Models) -> Result<()> {
    write_json(&dir.join("models-state.json"), &m.clone().sanitized())
}

pub fn load_providers_cache(dir: &Path) -> Providers {
    read_json(&dir.join("providers-cache.json"))
        .map(gateway::sanitize_providers)
        .unwrap_or_default()
}

pub fn save_providers_cache(dir: &Path, p: &Providers) -> Result<()> {
    write_json(
        &dir.join("providers-cache.json"),
        &gateway::sanitize_providers(p.clone()),
    )
}

pub fn load_status_cache(dir: &Path) -> Option<StatusCache> {
    read_json(&dir.join("status-cache.json"))
}

/// Updates and saves `status-cache.json` from either a fresh `KeyInfo` or a `GatewayError`
/// (preserving stale `info` on transient failures).
pub fn update_status_cache(
    dir: &Path,
    key_id: &str,
    fallback_label: &str,
    prev: Option<KeyInfo>,
    res: std::result::Result<&KeyInfo, &GatewayError>,
    ja: bool,
) -> StatusCache {
    let cache = match res {
        Ok(info) => StatusCache {
            key_id: key_id.to_string(),
            label: if info.label.is_empty() {
                fallback_label.to_string()
            } else {
                info.label.clone()
            },
            info: Some(info.clone()),
            error_short: None,
            auth_failed: false,
            updated_at: now_unix(),
        },
        Err(e) => StatusCache {
            key_id: key_id.to_string(),
            label: fallback_label.to_string(),
            info: prev,
            error_short: Some(e.short_label(ja)),
            auth_failed: e.is_auth(),
            updated_at: now_unix(),
        },
    };
    let _ = write_json(&dir.join("status-cache.json"), &cache);
    cache
}

/// Records recent user/session activity so panels pause polling when detached/idle.
pub fn touch_activity(dir: &Path) {
    let _ = atomic_write(
        &dir.join("state").join("activity"),
        now_unix().to_string().as_bytes(),
        0o600,
    );
}

/// Returns true if the session was active within the last 30 minutes (or has no marker yet).
pub fn is_session_active(dir: &Path) -> bool {
    let Ok(s) = fs::read_to_string(dir.join("state").join("activity")) else {
        return true;
    };
    s.trim()
        .parse::<u64>()
        .is_ok_and(|ts| now_unix().saturating_sub(ts) < 1800)
}

fn clean_cost(c: &mut CostTotals) {
    if !c.today_jpy.is_finite() || c.today_jpy < 0.0 {
        c.today_jpy = 0.0;
    }
    if !c.month_jpy.is_finite() || c.month_jpy < 0.0 {
        c.month_jpy = 0.0;
    }
}

/// Loads `mgmt-cache.json` and validates/sanitizes all fields consistently with `State::load` (Sec 推奨-3).
pub fn load_mgmt_cache(dir: &Path) -> Option<MgmtCache> {
    let mut c: MgmtCache = read_json(&dir.join("mgmt-cache.json"))?;
    if !crate::browser::is_valid_id(&c.account_id) {
        return None;
    }
    c.display_name = crate::gateway::sanitize_text(&c.display_name, 128);
    let key_count = c.keys.len();
    c.keys.retain(|k| {
        crate::browser::is_valid_id(&k.key_id) && crate::browser::is_valid_id(&k.project_id)
    });
    c.keys_complete &= c.keys.len() == key_count;
    for k in &mut c.keys {
        k.key_alias = crate::gateway::sanitize_text(&k.key_alias, 128);
        k.next_budget_reset_at = k
            .next_budget_reset_at
            .take()
            .map(|s| crate::gateway::sanitize_text(&s, 64));
        k.expires_at = k
            .expires_at
            .take()
            .map(|s| crate::gateway::sanitize_text(&s, 64));
    }
    if let Some(cost) = &mut c.org_cost {
        clean_cost(cost);
        // Older rate-limited snapshots used an all-zero placeholder.
        if c.rate_limited
            && c.cost_updated_at.is_none()
            && c.project_costs.is_empty()
            && *cost == CostTotals::default()
        {
            c.org_cost = None;
        }
    }
    c.project_costs
        .retain(|pid, _| crate::browser::is_valid_id(pid));
    for cost in c.project_costs.values_mut() {
        clean_cost(cost);
    }
    Some(c)
}

pub fn save_mgmt_cache(dir: &Path, cache: &MgmtCache) -> Result<()> {
    write_json(&dir.join("mgmt-cache.json"), cache)
}

pub fn remove_mgmt_cache(dir: &Path) -> Result<()> {
    match fs::remove_file(dir.join("mgmt-cache.json")) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Reads the optional management token for the launcher and the refresh command.
pub fn get_mgmt_token(dir: &Path) -> std::result::Result<SecretString, GatewayError> {
    secret::get_typed(dir, MGMT_TOKEN_SLOT)
}

pub fn get_secret(dir: &Path, id: &str) -> Result<SecretString> {
    validate_id(id)?;
    secret::get(dir, id)
}

/// Reads a secret and maps failures into `GatewayError` directly (preserving Keychain lock).
pub fn get_secret_gateway(dir: &Path, id: &str) -> std::result::Result<SecretString, GatewayError> {
    validate_id(id).map_err(|_| GatewayError::InvalidKey)?;
    secret::get_typed(dir, id)
}

/// Generates a 128-bit cryptographically random key ID (`k` + 32 hex chars) from `/dev/urandom` (S-06).
fn new_id() -> Result<String> {
    let mut buf = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(format!("k{}", crate::hex_encode(&buf)))
}

#[cfg(target_os = "macos")]
mod secret {
    use super::validate_slot;
    use crate::gateway::GatewayError;
    use crate::{Result, SecretString};
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    pub(super) fn service(dir: &Path, id: &str) -> Result<String> {
        use sha2::{Digest, Sha256};
        if id == super::MGMT_TOKEN_SLOT {
            let dir = dir.canonicalize()?;
            let hash = Sha256::digest(dir.as_os_str().as_encoded_bytes());
            Ok(format!("lolipoper-mgmt-{}", crate::hex_encode(&hash)))
        } else {
            Ok("lolipoper".into())
        }
    }

    #[cfg(debug_assertions)]
    fn use_file_backend() -> bool {
        std::env::var_os("LOLIPOPER_DEBUG_FILE_SECRET").is_some_and(|v| v == "1")
    }

    pub fn set(dir: &Path, id: &str, value: &str, allow_update: bool) -> Result<()> {
        #[cfg(debug_assertions)]
        if use_file_backend() {
            return super::file_secret::set(dir, id, value, allow_update);
        }
        validate_slot(id)?;
        let service = service(dir, id)?;
        let hex = SecretString::new(crate::hex_encode(value.as_bytes()));
        // `-U` is only permitted for the fixed singleton `mgmt-token` slot; API keys omit `-U` (S-06).
        let u_flag = if allow_update { "-U " } else { "" };
        let cmd_line = SecretString::new(format!(
            "add-generic-password {u_flag}-s {service} -a {id} -X {}\n",
            &*hex
        ));
        drop(hex);
        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("no stdin")?
            .write_all(cmd_line.as_bytes())?;
        drop(cmd_line);
        let _ = child.wait_with_output()?;
        if get(dir, id).ok().as_deref() != Some(value) {
            return Err(crate::t(
                "キーチェーンに保存できませんでした (ロックされている場合は `security unlock-keychain` を実行してください)",
                "could not save the key to Keychain (if locked, run `security unlock-keychain`)",
            )
            .into());
        }
        Ok(())
    }

    pub fn get_typed(dir: &Path, id: &str) -> std::result::Result<SecretString, GatewayError> {
        #[cfg(debug_assertions)]
        if use_file_backend() {
            return super::file_secret::get_typed(dir, id);
        }
        validate_slot(id).map_err(|_| GatewayError::InvalidKey)?;
        let service = service(dir, id).map_err(|_| GatewayError::Network(false))?;
        let out = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", &service, "-a", id, "-w"])
            .stderr(Stdio::piped())
            .output()
            .map_err(|_| GatewayError::Network(false))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(
                if err.contains("User interaction is not allowed") || err.contains("locked") {
                    GatewayError::KeychainLocked
                } else {
                    GatewayError::Auth(401)
                },
            );
        }
        let mut s =
            SecretString::new(String::from_utf8(out.stdout).map_err(|_| GatewayError::InvalidKey)?);
        if s.ends_with('\n') {
            s.pop();
        }
        Ok(s)
    }

    pub fn get(dir: &Path, id: &str) -> Result<SecretString> {
        get_typed(dir, id).map_err(|e| match e {
            GatewayError::KeychainLocked => e.to_string().into(),
            _ => "key not found in Keychain".into(),
        })
    }

    pub fn delete(dir: &Path, id: &str) -> Result<()> {
        #[cfg(debug_assertions)]
        if use_file_backend() {
            return super::file_secret::delete(dir, id);
        }
        validate_slot(id)?;
        let service = service(dir, id)?;
        let out = Command::new("/usr/bin/security")
            .args(["delete-generic-password", "-s", &service, "-a", id])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()?;
        if out.status.success() || out.status.code() == Some(44) {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("could not be found") {
            return Ok(());
        }
        if err.contains("User interaction is not allowed") || err.contains("locked") {
            return Err(GatewayError::KeychainLocked.to_string().into());
        }
        Err(crate::t(
            "キーチェーンから削除できませんでした。",
            "could not delete item from Keychain.",
        )
        .into())
    }
}

#[cfg(not(target_os = "macos"))]
use file_secret as secret;

#[cfg_attr(target_os = "macos", allow(dead_code))]
mod file_secret {
    use super::{atomic_write_with, ensure_private_dir, validate_slot};
    use crate::gateway::GatewayError;
    use crate::{Result, SecretString};
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    fn path(dir: &Path, id: &str) -> Result<PathBuf> {
        validate_slot(id)?;
        Ok(dir.join("keys").join(id))
    }

    pub fn set(dir: &Path, id: &str, value: &str, allow_update: bool) -> Result<()> {
        let keys = dir.join("keys");
        ensure_private_dir(&keys)?;
        let p = path(dir, id)?;
        if allow_update {
            return atomic_write_with(&p, 0o600, |file| {
                if file.metadata()?.permissions().mode() & 0o077 != 0 {
                    return Err(crate::t(
                        "権限を 0600 にできないため保存を中止しました。Linux 側に XDG_CONFIG_HOME を設定してください。",
                        "Storage could not enforce mode 0600. Point XDG_CONFIG_HOME to a Linux filesystem.",
                    ).into());
                }
                Ok(file.write_all(value.as_bytes())?)
            });
        } else {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&p)?;
            f.write_all(value.as_bytes())?;
            f.sync_all().ok();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
        }
        if let Ok(meta) = fs::metadata(&p)
            && meta.permissions().mode() & 0o077 != 0
        {
            eprintln!(
                "lolipoper: {}",
                crate::t(
                    "警告: 鍵ファイルの権限を 0600 に設定できませんでした (WSL2 の /mnt/c 等では Linux 側ディレクトリを XDG_CONFIG_HOME に指定してください)",
                    "warning: could not restrict key file permissions to 0600 (on WSL2 /mnt/c, point XDG_CONFIG_HOME to a Linux filesystem)"
                )
            );
        }
        Ok(())
    }

    pub fn get(dir: &Path, id: &str) -> Result<SecretString> {
        let p = path(dir, id)?;
        let meta = fs::metadata(&p)?;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(if crate::is_ja() {
                format!(
                    "鍵ファイル {} のパーミッションが広すぎます (0600 にしてください: chmod 600 {})",
                    p.display(),
                    p.display()
                )
            } else {
                format!(
                    "key file {} has overly broad permissions (run `chmod 600 {}`)",
                    p.display(),
                    p.display()
                )
            }
            .into());
        }
        let mut s = SecretString::new(fs::read_to_string(&p)?);
        s.trim_end_in_place();
        Ok(s)
    }

    pub fn get_typed(dir: &Path, id: &str) -> std::result::Result<SecretString, GatewayError> {
        get(dir, id).map_err(|_| GatewayError::Auth(401))
    }

    pub fn delete(dir: &Path, id: &str) -> Result<()> {
        let p = path(dir, id)?;
        match fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lolipoper-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn config_dir_rejects_relative_and_missing_home() {
        assert!(config_dir_from(Some("rel/dir".into()), None, Some("/home/u".into())).is_err());
        assert_eq!(
            config_dir_from(Some("/abs/lp".into()), None, None).unwrap(),
            PathBuf::from("/abs/lp")
        );
        // Relative XDG_CONFIG_HOME is ignored per XDG spec, falling back to absolute HOME.
        assert_eq!(
            config_dir_from(None, Some("rel/xdg".into()), Some("/home/u".into())).unwrap(),
            PathBuf::from("/home/u/.config/lolipoper")
        );
        assert_eq!(
            config_dir_from(None, Some("/etc/xdg".into()), Some("/home/u".into())).unwrap(),
            PathBuf::from("/etc/xdg/lolipoper")
        );
        // Unset or relative HOME errors instead of falling back to CWD.
        assert!(config_dir_from(None, None, None).is_err());
        assert!(config_dir_from(None, None, Some("".into())).is_err());
        assert!(config_dir_from(None, None, Some("relative".into())).is_err());
    }

    #[test]
    fn validate_id_blocks_traversal_and_injection() {
        assert!(validate_id("k1").is_ok());
        assert!(validate_id("k0123456789abcdef0123456789abcdef").is_ok());
        for bad in [
            "",
            "k",
            "../etc/passwd",
            "/etc/passwd",
            "k1/../k2",
            "k1 -X evil",
            "k1\nadd-generic-password",
            "K1",
            "k1g",
            "k0123456789abcdef0123456789abcdef0",
        ] {
            assert!(validate_id(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn new_id_is_random_and_valid() {
        let a = new_id().unwrap();
        let b = new_id().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.len(), 33);
        assert!(validate_id(&a).is_ok());
    }

    #[test]
    fn file_secret_roundtrip_and_mode_enforcement() {
        let dir = tmpdir("file");
        // Pre-create loose 0755 keys dir to confirm ensure_private_dir tightens it to 0700.
        fs::create_dir_all(dir.join("keys")).unwrap();
        fs::set_permissions(dir.join("keys"), fs::Permissions::from_mode(0o755)).unwrap();

        file_secret::set(&dir, "k1", "dummy-secret", false).unwrap();
        let p = dir.join("keys/k1");
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dir.join("keys")).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(&*file_secret::get(&dir, "k1").unwrap(), "dummy-secret");
        // Reject key files with overly broad permissions (S-05).
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(file_secret::get(&dir, "k1").is_err());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();

        // Management token fixed slot supports atomic replace and 0600 enforcement, while
        // `validate_id` still rejects `mgmt-token` so API key APIs never touch it.
        assert!(validate_id(MGMT_TOKEN_SLOT).is_err());
        file_secret::set(&dir, MGMT_TOKEN_SLOT, "mgmt_acc1_g1_first", true).unwrap();
        assert_eq!(
            &*file_secret::get(&dir, MGMT_TOKEN_SLOT).unwrap(),
            "mgmt_acc1_g1_first"
        );
        file_secret::set(&dir, MGMT_TOKEN_SLOT, "mgmt_acc1_g2_second", true).unwrap();
        assert_eq!(
            &*file_secret::get(&dir, MGMT_TOKEN_SLOT).unwrap(),
            "mgmt_acc1_g2_second"
        );
        file_secret::delete(&dir, MGMT_TOKEN_SLOT).unwrap();
        assert!(file_secret::get(&dir, MGMT_TOKEN_SLOT).is_err());

        // Reject path traversal IDs (S-01).
        assert!(file_secret::get(&dir, "../state.json").is_err());
        assert!(file_secret::set(&dir, "/tmp/evil", "x", false).is_err());
        assert!(file_secret::delete(&dir, "../state.json").is_err());

        file_secret::delete(&dir, "k1").unwrap();
        file_secret::delete(&dir, "k1").unwrap();
        assert!(file_secret::get(&dir, "k1").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn state_corrupt_backup_and_id_validation() {
        let dir = tmpdir("state");
        assert!(State::load(&dir).unwrap().keys.is_empty());
        let s = State {
            keys: vec![SavedKey {
                id: "k1".into(),
                label: "dev".into(),
                remote_key_id: None,
                project_id: None,
            }],
            last: Some("k1".into()),
            ..State::default()
        };
        s.save(&dir).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(dir.join("state.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let t = State::load(&dir).unwrap();
        assert_eq!(t.keys, s.keys);
        assert_eq!(t.last.as_deref(), Some("k1"));

        // Tampered key ID in state.json is rejected on load (S-01).
        fs::write(
            dir.join("state.json"),
            r#"{"keys":[{"id":"../etc/passwd","label":"x"}],"last":"../etc/passwd"}"#,
        )
        .unwrap();
        assert!(State::load(&dir).is_err());

        // Corrupt JSON is backed up and removed so next launch recovers (P1-3).
        fs::write(dir.join("state.json"), b"{not valid json").unwrap();
        assert!(State::load(&dir).is_err());
        assert!(!dir.join("state.json").exists());
        let has_bak = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".corrupt."));
        assert!(has_bak);
        assert!(State::load(&dir).unwrap().keys.is_empty());

        let m = Models {
            active: Some("claude-opus-5-5".into()),
            provider: None,
            fetched: true,
        };
        save_models(&dir, &m).unwrap();
        assert_eq!(load_models(&dir), m);

        // Legacy v1 models-state.json falls back to `claude` as `active`.
        fs::write(
            dir.join("models-state.json"),
            r#"{"claude":"claude-sonnet-5-5","codex":"gpt-6-sol","pi":"claude-sonnet-5-5","fetched":true}"#,
        )
        .unwrap();
        assert_eq!(
            load_models(&dir),
            Models {
                active: Some("claude-sonnet-5-5".into()),
                provider: None,
                fetched: true,
            }
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn excluded_provider_is_dropped_from_models_and_provider_cache() {
        let dir = tmpdir("excluded-provider");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("models-state.json"),
            r#"{"active":"m/x","provider":"deepinfra","fetched":true}"#,
        )
        .unwrap();
        let loaded = load_models(&dir);
        assert_eq!(loaded.provider, None);
        assert_eq!(loaded.routed().as_deref(), Some("m/x"));

        let pinned = Models {
            active: Some("m/x".into()),
            provider: Some("deepinfra".into()),
            fetched: true,
        };
        assert_eq!(pinned.routed().as_deref(), Some("m/x"));
        save_models(&dir, &pinned).unwrap();
        assert_eq!(load_models(&dir).provider, None);

        let p: Providers = [
            ("m/x".into(), vec!["alibaba".into(), "deepinfra".into()]),
            ("m/y".into(), vec!["deepinfra".into()]),
        ]
        .into();
        save_providers_cache(&dir, &p).unwrap();
        assert_eq!(
            load_providers_cache(&dir),
            [("m/x".to_string(), vec!["alibaba".to_string()])].into()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn management_keychain_service_is_scoped_to_config_directory() {
        let root = tmpdir("keychain-scope");
        let first = root.join("first");
        let second = root.join("second");
        let alias = root.join("alias");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir(&second).unwrap();
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let first_service = secret::service(&first, MGMT_TOKEN_SLOT).unwrap();
        assert_ne!(
            first_service,
            secret::service(&second, MGMT_TOKEN_SLOT).unwrap()
        );
        assert_eq!(
            first_service,
            secret::service(&alias, MGMT_TOKEN_SLOT).unwrap()
        );
        assert_ne!(first_service, secret::service(&first, "k1").unwrap());
        assert!(validate_id(MGMT_TOKEN_SLOT).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mgmt_cache_match_key_and_state_mgmt_validation() {
        let mut cache = MgmtCache {
            keys_complete: true,
            account_id: "acc_01".into(),
            display_name: "Example Org".into(),
            keys: vec![
                MgmtKeyMeta {
                    key_id: "rk-1".into(),
                    project_id: "pj-1".into(),
                    key_alias: "unique-dev".into(),
                    blocked: false,
                    next_budget_reset_at: Some("2026-12-31T15:00:00.000Z".into()),
                    ..MgmtKeyMeta::default()
                },
                MgmtKeyMeta {
                    key_id: "rk-2".into(),
                    project_id: "pj-1".into(),
                    key_alias: "dup-alias".into(),
                    blocked: true,
                    ..MgmtKeyMeta::default()
                },
                MgmtKeyMeta {
                    key_id: "rk-3".into(),
                    project_id: "pj-2".into(),
                    key_alias: "dup-alias".into(),
                    blocked: false,
                    ..MgmtKeyMeta::default()
                },
            ],
            ..MgmtCache::default()
        };
        // 1. Exact remote_key_id match wins even when alias is duplicated.
        let by_id = SavedKey {
            id: "k1".into(),
            label: "dup-alias".into(),
            remote_key_id: Some("rk-2".into()),
            project_id: Some("pj-1".into()),
        };
        assert_eq!(
            cache.match_key(&by_id).map(|k| k.key_id.as_str()),
            Some("rk-2")
        );
        assert!(cache.match_key(&by_id).unwrap().blocked);

        // 2. Manual key matches when key_alias is unique across projects.
        let by_alias = SavedKey {
            id: "k2".into(),
            label: "unique-dev".into(),
            remote_key_id: None,
            project_id: None,
        };
        assert_eq!(
            cache.match_key(&by_alias).map(|k| k.key_id.as_str()),
            Some("rk-1")
        );

        // 3. Duplicate alias across multiple projects refuses ambiguous match.
        let ambiguous = SavedKey {
            id: "k3".into(),
            label: "dup-alias".into(),
            remote_key_id: None,
            project_id: None,
        };
        assert!(cache.match_key(&ambiguous).is_none());
        cache.keys_complete = false;
        assert!(cache.match_key(&by_alias).is_none());
        assert!(cache.match_key(&by_id).is_some());

        // State::load rejects tampered mgmt.account_id and preserves valid mgmt metadata.
        let dir = tmpdir("mgmt-meta");
        let st = State {
            mgmt: Some(MgmtMeta {
                revision: String::new(),
                account_id: "acc_01JXYZ".into(),
                display_name: "Example Org".into(),
            }),
            ..State::default()
        };
        st.save(&dir).unwrap();
        let loaded = State::load(&dir).unwrap();
        assert_eq!(loaded.mgmt, st.mgmt);

        fs::write(
            dir.join("state.json"),
            r#"{"keys":[],"mgmt":{"account_id":"../evil","display_name":"x"}}"#,
        )
        .unwrap();
        assert!(State::load(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    // Touches the real backend (Keychain on macOS), so it is opt-in.
    #[test]
    #[ignore]
    fn add_and_delete_with_real_backend() {
        const DUMMY: &str = "dummy-\"secret\" value\\x";
        let dir = tmpdir("real");
        let mut s = State::default();
        let id = s.add(&dir, "dummy", DUMMY).unwrap();
        // Duplicate key is rejected (P2-4).
        assert!(s.add(&dir, "dummy2", DUMMY).is_err());
        s.last = Some(id.clone());
        assert_eq!(&*get_secret(&dir, &id).unwrap(), DUMMY);
        s.delete(&dir, &id).unwrap();
        assert!(s.keys.is_empty() && s.last.is_none());
        assert!(get_secret(&dir, &id).is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
