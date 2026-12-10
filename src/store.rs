//! Saved keys, model choices, and local caches.
//! Key metadata lives in `state.json` (read-only inside herdr panes).
//! Model choices live in `models-state.json`, caches in `*-cache.json`.
//! Secrets live in the macOS Keychain or, elsewhere, in a 0600 file.

use crate::Result;
use crate::gateway::KeyInfo;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// `LOLIPOPER_DIR`, or `$XDG_CONFIG_HOME/lolipoper`, or `~/.config/lolipoper`.
pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LOLIPOPER_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(d);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    base.join("lolipoper")
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Atomically writes `data` to `path` via a unique sibling temp file (`create_new`, `mode`).
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let pid = std::process::id();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{pid}.{seq}.tmp"));
    let write_res = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all().ok();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedKey {
    pub id: String,
    pub label: String,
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
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Models {
    pub claude: Option<String>,
    pub claude_haiku: Option<String>,
    pub codex: Option<String>,
    #[serde(default)]
    pub pi: Option<String>,
    /// True once `/v1/models` has succeeded at least once for the current setup.
    #[serde(default)]
    pub fetched: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ModelsCache {
    #[serde(default)]
    pub fetched_at: u64,
    #[serde(default)]
    pub models: Vec<String>,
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
    #[serde(default)]
    pub updated_hm: String,
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Local `HH:MM` timestamp without extra dependencies; falls back to UTC `HH:MM`.
pub fn local_hm() -> String {
    if let Ok(out) = std::process::Command::new("date").arg("+%H:%M").output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.len() == 5 && s.as_bytes()[2] == b':' {
            return s;
        }
    }
    let s = now_unix() % 86_400;
    format!("{:02}:{:02}", s / 3600, (s % 3600) / 60)
}

pub fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

impl State {
    pub fn load(dir: &Path) -> Result<State> {
        match fs::read(dir.join("state.json")) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        atomic_write(
            &dir.join("state.json"),
            &serde_json::to_vec_pretty(self)?,
            0o600,
        )
    }

    /// Stores the secret first, then the label, so a failed secret write leaves no entry.
    pub fn add(&mut self, dir: &Path, label: &str, secret: &str) -> Result<String> {
        let id = new_id();
        secret::set(dir, &id, secret)?;
        let label = if label.trim().is_empty() {
            id.clone()
        } else {
            label.to_string()
        };
        self.keys.push(SavedKey {
            id: id.clone(),
            label,
        });
        self.save(dir)?;
        Ok(id)
    }

    pub fn delete(&mut self, dir: &Path, id: &str) -> Result<()> {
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

pub fn load_models(dir: &Path) -> Models {
    if let Ok(b) = fs::read(dir.join("models-state.json"))
        && let Ok(m) = serde_json::from_slice::<Models>(&b)
    {
        return m;
    }
    State::load(dir).map(|s| s.models).unwrap_or_default()
}

pub fn save_models(dir: &Path, m: &Models) -> Result<()> {
    atomic_write(
        &dir.join("models-state.json"),
        &serde_json::to_vec_pretty(m)?,
        0o600,
    )
}

pub fn load_models_cache(dir: &Path) -> Option<ModelsCache> {
    let b = fs::read(dir.join("models-cache.json")).ok()?;
    serde_json::from_slice(&b).ok()
}

pub fn save_models_cache(dir: &Path, models: &[String]) -> Result<()> {
    let cache = ModelsCache {
        fetched_at: now_unix(),
        models: models.to_vec(),
    };
    atomic_write(
        &dir.join("models-cache.json"),
        &serde_json::to_vec_pretty(&cache)?,
        0o600,
    )
}

pub fn load_status_cache(dir: &Path) -> Option<StatusCache> {
    let b = fs::read(dir.join("status-cache.json")).ok()?;
    serde_json::from_slice(&b).ok()
}

pub fn save_status_cache(dir: &Path, cache: &StatusCache) -> Result<()> {
    atomic_write(
        &dir.join("status-cache.json"),
        &serde_json::to_vec_pretty(cache)?,
        0o600,
    )
}

/// Records this process PID as an attached herdr client (called just before `exec(herdr)`).
pub fn register_client_pid(dir: &Path) {
    let clients = dir.join("state").join("clients");
    if fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&clients)
        .is_ok()
    {
        let _ = atomic_write(&clients.join(std::process::id().to_string()), b"1", 0o600);
    }
}

/// Touches an activity marker when a shim starts so polling resumes even after manual re-attach.
pub fn touch_activity(dir: &Path) {
    let _ = atomic_write(
        &dir.join("state").join("activity"),
        now_unix().to_string().as_bytes(),
        0o600,
    );
}

/// Returns true if any registered herdr client process is still alive (or none were ever registered).
pub fn has_attached_client(dir: &Path) -> bool {
    let clients = dir.join("state").join("clients");
    let Ok(entries) = fs::read_dir(&clients) else {
        return true;
    };
    let mut saw_any = false;
    let mut alive = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        if !pid_str.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        saw_any = true;
        if pid_is_alive(pid_str) {
            alive = true;
        } else {
            let _ = fs::remove_file(entry.path());
        }
    }
    if alive || !saw_any {
        return true;
    }
    // Also treat recent shim activity (within 5 minutes) as active in case of manual `herdr attach`.
    if let Ok(s) = fs::read_to_string(dir.join("state").join("activity"))
        && let Ok(ts) = s.trim().parse::<u64>()
        && now_unix().saturating_sub(ts) < 300
    {
        return true;
    }
    false
}

fn pid_is_alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub use secret::get as get_secret;

/// Returns true when the error looks like a locked macOS Keychain (e.g. over SSH).
pub fn is_keychain_locked_error(msg: &str) -> bool {
    msg.contains("Keychain is locked") || msg.contains("キーチェーンがロック")
}

fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("k{nanos:x}")
}

#[cfg(target_os = "macos")]
mod secret {
    use crate::Result;
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    const SERVICE: &str = "lolipoper";

    pub fn set(dir: &Path, id: &str, value: &str) -> Result<()> {
        // The command goes to `security -i` on stdin, so the secret is never in
        // any argv. `-w` with no value is not used: when a terminal exists,
        // `security` reads that prompt from /dev/tty, not stdin, and hangs.
        // `-X` (hex) avoids quoting issues in the interactive parser.
        let hex = crate::hex_encode(value.as_bytes());
        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("no stdin")?.write_all(
            format!("add-generic-password -U -s {SERVICE} -a {id} -X {hex}\n").as_bytes(),
        )?;
        let _out = child.wait_with_output()?;
        // `security -i` exits 0 even when a command fails, so read it back.
        if get(dir, id).ok().as_deref() != Some(value) {
            return Err(crate::t(
                "キーチェーンに保存できませんでした (ロックされている場合は `security unlock-keychain` を実行してください)",
                "could not save the key to Keychain (if locked, run `security unlock-keychain`)",
            )
            .into());
        }
        Ok(())
    }

    pub fn get(_dir: &Path, id: &str) -> Result<String> {
        let out = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", SERVICE, "-a", id, "-w"])
            .stderr(Stdio::piped())
            .output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("User interaction is not allowed") || err.contains("locked") {
                return Err(crate::t(
                    "キーチェーンがロックされています (`security unlock-keychain`)",
                    "Keychain is locked (`security unlock-keychain`)",
                )
                .into());
            }
            return Err("key not found in Keychain".into());
        }
        let s = String::from_utf8(out.stdout)?;
        Ok(s.strip_suffix('\n').unwrap_or(&s).to_string())
    }

    pub fn delete(_dir: &Path, id: &str) -> Result<()> {
        // A missing item is fine: deleting is idempotent.
        Command::new("/usr/bin/security")
            .args(["delete-generic-password", "-s", SERVICE, "-a", id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
use file_secret as secret;

#[cfg_attr(target_os = "macos", allow(dead_code))]
mod file_secret {
    use crate::Result;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    fn path(dir: &Path, id: &str) -> PathBuf {
        dir.join("keys").join(id)
    }

    pub fn set(dir: &Path, id: &str, value: &str) -> Result<()> {
        let keys = dir.join("keys");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&keys)?;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path(dir, id))?;
        f.write_all(value.as_bytes())?;
        Ok(())
    }

    pub fn get(dir: &Path, id: &str) -> Result<String> {
        Ok(fs::read_to_string(path(dir, id))?.trim_end().to_string())
    }

    pub fn delete(dir: &Path, id: &str) -> Result<()> {
        match fs::remove_file(path(dir, id)) {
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
    fn file_secret_roundtrip_and_mode() {
        let dir = tmpdir("file");
        file_secret::set(&dir, "k1", "dummy-secret").unwrap();
        let p = dir.join("keys/k1");
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dir.join("keys")).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(file_secret::get(&dir, "k1").unwrap(), "dummy-secret");
        file_secret::delete(&dir, "k1").unwrap();
        file_secret::delete(&dir, "k1").unwrap();
        assert!(file_secret::get(&dir, "k1").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn state_and_models_roundtrip() {
        let dir = tmpdir("state");
        assert!(State::load(&dir).unwrap().keys.is_empty());
        let s = State {
            keys: vec![SavedKey {
                id: "k1".into(),
                label: "dev".into(),
            }],
            last: Some("k1".into()),
            ..State::default()
        };
        s.save(&dir).unwrap();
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

        let m = Models {
            claude: Some("claude-opus-5-5".into()),
            claude_haiku: Some("claude-haiku-5-5".into()),
            codex: Some("gpt-6-sol".into()),
            pi: Some("claude-opus-5-5".into()),
            fetched: true,
        };
        save_models(&dir, &m).unwrap();
        assert_eq!(load_models(&dir), m);
        fs::remove_dir_all(dir).unwrap();
    }

    // Touches the real backend (Keychain on macOS), so it is opt-in.
    #[test]
    #[ignore]
    fn add_and_delete_with_real_backend() {
        // Quotes, spaces and backslashes must survive the round trip.
        const DUMMY: &str = "dummy-\"secret\" value\\x";
        let dir = tmpdir("real");
        let mut s = State::default();
        let id = s.add(&dir, "dummy", DUMMY).unwrap();
        s.last = Some(id.clone());
        assert_eq!(get_secret(&dir, &id).unwrap(), DUMMY);
        s.delete(&dir, &id).unwrap();
        assert!(s.keys.is_empty() && s.last.is_none());
        assert!(get_secret(&dir, &id).is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
