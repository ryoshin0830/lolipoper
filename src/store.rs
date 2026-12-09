//! Saved keys. Labels and the last used key live in `state.json`; the secret
//! itself lives in the macOS Keychain or, elsewhere, in a 0600 file.

use crate::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// `$XDG_CONFIG_HOME/lolipoper`, or `~/.config/lolipoper`.
pub fn config_dir() -> PathBuf {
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedKey {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub keys: Vec<SavedKey>,
    /// Id of the key used last; also the key the shims use.
    #[serde(default)]
    pub last: Option<String>,
    /// Models picked from `GET /v1/models` at the last launch.
    #[serde(default)]
    pub models: Models,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Models {
    pub claude: Option<String>,
    pub claude_haiku: Option<String>,
    pub codex: Option<String>,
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
        fs::create_dir_all(dir)?;
        let tmp = dir.join("state.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, dir.join("state.json"))?;
        Ok(())
    }

    /// Stores the secret first, then the label, so a failed secret write leaves no entry.
    pub fn add(&mut self, dir: &Path, label: &str, secret: &str) -> Result<String> {
        let id = new_id();
        secret::set(dir, &id, secret)?;
        self.keys.push(SavedKey {
            id: id.clone(),
            label: label.to_string(),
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
}

pub fn get_secret(dir: &Path, id: &str) -> Result<String> {
    secret::get(dir, id)
}

fn new_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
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
        let hex: String = value.bytes().map(|b| format!("{b:02x}")).collect();
        let mut child = Command::new("security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("no stdin")?.write_all(
            format!("add-generic-password -U -s {SERVICE} -a {id} -X {hex}\n").as_bytes(),
        )?;
        let out = child.wait_with_output()?;
        // `security -i` exits 0 even when a command fails, so read it back.
        if get(dir, id).ok().as_deref() != Some(value) {
            return Err(format!(
                "could not save the key to Keychain: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )
            .into());
        }
        Ok(())
    }

    pub fn get(_dir: &Path, id: &str) -> Result<String> {
        let out = Command::new("security")
            .args(["find-generic-password", "-s", SERVICE, "-a", id, "-w"])
            .stderr(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err("key not found in Keychain".into());
        }
        let s = String::from_utf8(out.stdout)?;
        Ok(s.strip_suffix('\n').unwrap_or(&s).to_string())
    }

    pub fn delete(_dir: &Path, id: &str) -> Result<()> {
        // A missing item is fine: deleting is idempotent.
        Command::new("security")
            .args(["delete-generic-password", "-s", SERVICE, "-a", id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
mod secret {
    pub use super::file_secret::*;
}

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
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmpdir(name: &str) -> PathBuf {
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
    fn state_roundtrip() {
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
        let t = State::load(&dir).unwrap();
        assert_eq!(t.keys, s.keys);
        assert_eq!(t.last.as_deref(), Some("k1"));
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
