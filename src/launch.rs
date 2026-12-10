//! Starting herdr, right-side panels, status-line, shell wrapper, and CLI shims.

use crate::gateway::{self, ExpiryState, GatewayError, KeyInfo};
use crate::store::{self, Models, State, StatusCache};
use crate::tui::{truncate_width, yen};
use crate::{Result, is_ja, t};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Pinned herdr release. Updating it is a PR that changes the version and digests.
pub const HERDR_VERSION: &str = "0.9.5";

/// (asset, sha256) from the GitHub release's asset digests.
fn herdr_asset(os: &str, arch: &str) -> Option<(String, &'static str)> {
    let sha = match (os, arch) {
        ("macos", "aarch64") => "fb77c2232a05a8035421382c894392f4174e4e38a18e48af3dd0290157c3a7e2",
        ("macos", "x86_64") => "5fb0a908ec7f6745e3e245738b06bfad56c46391c391ab3c0955fbead01f1369",
        ("linux", "aarch64") => "17d7536f2da50859523680ef279dffcac8e4a235f4e46fe8da6c2ec44141897c",
        ("linux", "x86_64") => "14d9e8bc8b4a9e0118d77c32266f76d461f09b40342eb23752960bd89f59929d",
        _ => return None,
    };
    Some((format!("herdr-{os}-{arch}"), sha))
}

/// Each CLI's own default model (Claude Code: model-config docs; Codex 0.169: first
/// picker model in `codex debug models`). Used as is when the gateway serves it.
const CLAUDE_DEFAULT: &str = "claude-opus-5-5";
const CLAUDE_HAIKU_DEFAULT: &str = "claude-haiku-5-5";
const CODEX_DEFAULT: &str = "gpt-6.2-sol";

pub const CLIS: [&str; 3] = ["claude", "codex", "pi"];
pub const PANEL_STATUS_LABEL: &str = "Gateway";
pub const PANEL_MODELS_LABEL: &str = "Models";

/// Minimum outer terminal width to auto-open right panes on startup.
const AUTO_PANEL_MIN_TERM_COLS: u64 = 120;
/// Minimum height to stack Gateway + Models vertically (Plan A); below this, merge into 1 pane.
const STACKED_PANEL_MIN_HEIGHT: u64 = 26;

#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub herdr: PathBuf,
    pub config: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPreset {
    High,
    Balanced,
    Fast,
    Default,
}

fn shared_len<I: Iterator<Item = (u8, u8)>>(it: I) -> usize {
    it.take_while(|(a, b)| a == b).count()
}

/// `default` if the gateway serves it, else the `prefix` model sharing the
/// longest start with it, then the longest end, then first in list order.
pub fn choose(default: &str, prefix: &str, ids: &[String]) -> Option<String> {
    ids.iter()
        .enumerate()
        .filter(|(_, i)| i.as_str() == default || i.starts_with(prefix))
        .max_by_key(|(n, i)| {
            let exact = i.as_str() == default;
            let fwd = shared_len(i.bytes().zip(default.bytes()));
            let rev = shared_len(i.bytes().rev().zip(default.bytes().rev()));
            (exact, fwd, rev, std::cmp::Reverse(*n))
        })
        .map(|(_, i)| i.clone())
}

/// Codex's name for a gateway OpenAI model, as the gateway's Codex guide asks:
/// `openai/gpt-5-6-sol` -> `gpt-5.6-sol` (drop `openai/`, a `-` between digits becomes `.`).
pub fn codex_name(id: &str) -> Option<String> {
    let b = id.strip_prefix("openai/")?.as_bytes();
    let digit = |i: Option<&u8>| i.is_some_and(u8::is_ascii_digit);
    Some(
        (0..b.len())
            .map(|i| {
                let dot = b[i] == b'-' && i > 0 && digit(b.get(i - 1)) && digit(b.get(i + 1));
                if dot { '.' } else { b[i] as char }
            })
            .collect(),
    )
}

pub fn pick_models(ids: &[String]) -> Models {
    let codex: Vec<_> = ids.iter().filter_map(|i| codex_name(i)).collect();
    let claude = choose(CLAUDE_DEFAULT, "claude-", ids);
    let pi = claude.clone().or_else(|| ids.first().cloned());
    Models {
        claude,
        claude_haiku: choose(CLAUDE_HAIKU_DEFAULT, "claude-", ids),
        codex: choose(CODEX_DEFAULT, "gpt-", &codex),
        pi,
        fetched: !ids.is_empty(),
    }
}

/// Computes a batch model preset for all 3 CLIs using only models served by the gateway.
/// Unmatched CLIs keep their previous model so nothing breaks.
pub fn compute_preset(preset: ModelPreset, current: &Models, ids: &[String]) -> Models {
    if preset == ModelPreset::Default {
        return pick_models(ids);
    }
    let codex_list: Vec<String> = ids.iter().filter_map(|i| codex_name(i)).collect();
    let mut next = current.clone();
    next.fetched = !ids.is_empty();
    match preset {
        ModelPreset::High => {
            if let Some(m) = choose(CLAUDE_DEFAULT, "claude-opus-", ids)
                .or_else(|| choose(CLAUDE_DEFAULT, "claude-", ids))
            {
                next.claude = Some(m.clone());
                next.pi = Some(m);
            } else if let Some(m) = ids.first() {
                next.pi = Some(m.clone());
            }
            if let Some(m) = choose(CODEX_DEFAULT, "gpt-", &codex_list) {
                next.codex = Some(m);
            }
        }
        ModelPreset::Balanced => {
            if let Some(m) = choose("claude-sonnet-5-5", "claude-sonnet-", ids) {
                next.claude = Some(m.clone());
                next.pi = Some(m);
            } else if let Some(m) = ids
                .iter()
                .find(|i| i.contains("sonnet") || i.contains("pro"))
            {
                next.pi = Some(m.clone());
            }
            let high_codex = choose(CODEX_DEFAULT, "gpt-", &codex_list);
            let is_fast = |s: &str| {
                s.contains("mini") || s.contains("astra") || s.contains("nano") || s.contains("oss")
            };
            let non_fast: Vec<String> = codex_list
                .iter()
                .filter(|m| !is_fast(m) && Some((*m).clone()) != high_codex)
                .cloned()
                .collect();
            if let Some(m) = choose("gpt-5.6-sol", "gpt-", &non_fast)
                .or_else(|| choose("gpt-5.6-sol", "gpt-", &codex_list))
            {
                next.codex = Some(m);
            }
        }
        ModelPreset::Fast => {
            if let Some(m) = choose(CLAUDE_HAIKU_DEFAULT, "claude-haiku-", ids) {
                next.claude = Some(m.clone());
                next.pi = Some(m);
            } else if let Some(m) = ids.iter().find(|i| {
                i.contains("haiku")
                    || i.contains("flash")
                    || i.contains("mini")
                    || i.contains("lite")
            }) {
                next.pi = Some(m.clone());
            }
            let fast_codex = ["mini", "astra", "oss", "nano"]
                .iter()
                .find_map(|kw| codex_list.iter().find(|m| m.contains(kw)))
                .cloned();
            if let Some(m) = fast_codex {
                next.codex = Some(m);
            }
        }
        ModelPreset::Default => unreachable!(),
    }
    next
}

fn sha256_hex(b: &[u8]) -> String {
    crate::hex_encode(&Sha256::digest(b))
}

/// Downloads `url` to `dest` only if its SHA-256 is `sha`.
fn fetch_verified(url: &str, sha: &str, dest: &Path) -> Result<()> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into();
    let bytes = agent
        .get(url)
        .call()?
        .body_mut()
        .with_config()
        .limit(200 * 1024 * 1024)
        .read_to_vec()?;
    let got = sha256_hex(&bytes);
    if got != sha {
        return Err(format!("digest mismatch for {url}: expected {sha}, got {got}").into());
    }
    store::atomic_write(dest, &bytes, 0o755)
}

fn herdr_bin_path(dir: &Path) -> PathBuf {
    dir.join("herdr").join(HERDR_VERSION).join("herdr")
}

/// Returns the pinned herdr binary, downloading and verifying it when missing or altered.
fn ensure_herdr(dir: &Path) -> Result<PathBuf> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let (asset, sha) = herdr_asset(os, arch).ok_or(format!("unsupported platform: {os}/{arch}"))?;
    let bin = herdr_bin_path(dir);
    if fs::read(&bin).is_ok_and(|b| sha256_hex(&b) == sha) {
        return Ok(bin);
    }
    let url =
        format!("https://github.com/herdrdev/herdr/releases/download/v{HERDR_VERSION}/{asset}");
    fetch_verified(&url, sha, &bin)?;
    Ok(bin)
}

/// Single-quotes for sh.
fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Single-line TOML basic string literal (JSON string escaping is a strict subset of TOML basic strings).
fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// Refuses nested `lolipoper` invocations from inside a lolipoper herdr pane (P0-6).
pub fn check_not_nested() -> Result<()> {
    if std::env::var_os("LOLIPOPER_ACTIVE").is_some()
        || std::env::var("HERDR_SESSION").is_ok_and(|s| s == "lolipoper")
    {
        return Err(t(
            "既に lolipoper セッションの中にいます。モデル変更は Ctrl+B m、右ペイン切替は Ctrl+B i を使ってください。",
            "Already inside a lolipoper session. Use Ctrl+B m to switch models or Ctrl+B i to toggle the right pane.",
        )
        .into());
    }
    Ok(())
}

/// Writes lolipoper's own files: a stable copy of this binary (npx caches move),
/// the shims, the pane shell wrapper and herdr's config. Returns the config path.
fn prepare(dir: &Path, user_shell: &str) -> Result<PathBuf> {
    let bin = dir.join("bin");
    let shims = dir.join("shims");
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&shims)?;
    let me_path = bin.join("lolipoper");
    let exe_bytes = fs::read(std::env::current_exe()?)?;
    store::atomic_write(&me_path, &exe_bytes, 0o755)?;
    let me = sq(&me_path.to_string_lossy());
    let dir_q = sq(&dir.to_string_lossy());
    for cli in CLIS {
        store::atomic_write(
            &shims.join(cli),
            format!("#!/bin/sh\nexec {me} --dir {dir_q} shim {cli} \"$@\"\n").as_bytes(),
            0o755,
        )?;
    }
    let shell = bin.join("shell");
    let shell_script = format!(
        "#!/bin/sh\n\
         {restore}\
         if [ -n \"$LOLIPOPER_PANE\" ]; then\n\
           _lp_pane=\"$LOLIPOPER_PANE\"\n\
           unset LOLIPOPER_PANE\n\
           exec {me} --dir {dir_q} panel \"$_lp_pane\"\n\
         fi\n\
         LOLIPOPER_ACTIVE=1; export LOLIPOPER_ACTIVE\n\
         exec {me} --dir {dir_q} shell {user_shell}\n",
        restore = restore_env(|k| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())),
        user_shell = sq(user_shell),
    );
    store::atomic_write(&shell, shell_script.as_bytes(), 0o755)?;
    let config = dir.join("herdr").join("config.toml");
    let old = fs::read_to_string(&config).unwrap_or_default();
    let new_cfg = herdr_config(
        &old,
        &shell.to_string_lossy(),
        &me_path.to_string_lossy(),
        &dir.to_string_lossy(),
    )?;
    store::atomic_write(&config, new_cfg.as_bytes(), 0o600)?;
    Ok(config)
}

/// herdr keeps sessions in `$XDG_CONFIG_HOME/herdr` and state in `$XDG_STATE_HOME/herdr`
/// (herdr 0.9.5 `config::config_dir` / `state_dir`). Only herdr gets lolipoper's dirs.
const HERDR_XDG: [&str; 2] = ["XDG_CONFIG_HOME", "XDG_STATE_HOME"];

/// sh lines that put back the user's values (or unset them) inside panes.
fn restore_env(user: impl Fn(&str) -> Option<String>) -> String {
    HERDR_XDG
        .iter()
        .map(|k| match user(k) {
            Some(v) => format!("{k}={}; export {k}\n", sq(&v)),
            None => format!("unset {k}\n"),
        })
        .collect()
}

/// herdr writes its own settings (theme, ...) back to this file, so keep them
/// and only set lolipoper's keys. `onboarding = false` skips first-run setup,
/// whose integration installer writes to ~/.claude, ~/.codex and others.
fn herdr_config(old: &str, shell: &str, me: &str, dir: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = old.parse().unwrap_or_default();
    doc["onboarding"] = toml_edit::value(false);
    doc.entry("terminal").or_insert(toml_edit::table())["default_shell"] = toml_edit::value(shell);
    let update = doc.entry("update").or_insert(toml_edit::table());
    update["version_check"] = toml_edit::value(false);
    update["manifest_check"] = toml_edit::value(false);

    let base_cmd = format!("{} --dir {}", sq(me), sq(dir));
    let status_cmd = format!("{base_cmd} status-line");
    let popup_cmd = format!("{base_cmd} panel models --popup");
    let toggle_cmd = format!("{base_cmd} toggle-panel");

    // [[ui.tab_bar_right]] — keep any user entries, upsert lolipoper's status-line entry.
    let ui = doc
        .entry("ui")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .ok_or("invalid [ui] table in herdr config")?;
    let mut kept = toml_edit::ArrayOfTables::new();
    if let Some(existing) = ui.get("tab_bar_right").and_then(|v| v.as_array_of_tables()) {
        for tbl in existing.iter() {
            if !tbl
                .get("command")
                .and_then(|v| v.as_str())
                .is_some_and(|c| c.contains("status-line"))
            {
                kept.push(tbl.clone());
            }
        }
    }
    let mut entry = toml_edit::Table::new();
    entry["type"] = toml_edit::value("command");
    entry["command"] = toml_edit::value(status_cmd);
    entry["interval_seconds"] = toml_edit::value(15);
    kept.push(entry);
    ui["tab_bar_right"] = toml_edit::Item::ArrayOfTables(kept);

    // [[keys.command]] — upsert prefix+m (models popup) and prefix+i (right-pane toggle).
    let keys = doc
        .entry("keys")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .ok_or("invalid [keys] table in herdr config")?;
    let existing = keys
        .get("command")
        .and_then(|v| v.as_array_of_tables())
        .cloned()
        .unwrap_or_default();
    let mut cmds = toml_edit::ArrayOfTables::new();
    for tbl in existing.iter() {
        let is_ours = tbl
            .get("key")
            .and_then(|v| v.as_str())
            .is_some_and(|k| k == "prefix+m" || k == "prefix+i");
        if !is_ours {
            cmds.push(tbl.clone());
        }
    }
    let mut m_cmd = toml_edit::Table::new();
    m_cmd["key"] = toml_edit::value("prefix+m");
    m_cmd["type"] = toml_edit::value("popup");
    m_cmd["command"] = toml_edit::value(popup_cmd);
    m_cmd["width"] = toml_edit::value("75%");
    m_cmd["height"] = toml_edit::value("80%");
    cmds.push(m_cmd);

    let mut i_cmd = toml_edit::Table::new();
    i_cmd["key"] = toml_edit::value("prefix+i");
    i_cmd["type"] = toml_edit::value("shell");
    i_cmd["command"] = toml_edit::value(toggle_cmd);
    cmds.push(i_cmd);
    keys["command"] = toml_edit::Item::ArrayOfTables(cmds);

    Ok(doc.to_string())
}

/// pi gets its own agent dir: `models.json` from `/v1/models`, and a default model
/// (`default`, else the first listed) unless pi's saved choice is still served.
pub fn write_pi(dir: &Path, ids: &[String], default: Option<&str>) -> Result<()> {
    let pi = dir.join("pi");
    let me = dir.join("bin").join("lolipoper");
    let models: Vec<_> = ids
        .iter()
        .filter(|id| gateway::is_valid_model_id(id))
        .map(|id| serde_json::json!({ "id": id }))
        .collect();
    let json = serde_json::json!({
        "providers": { "lolipop": {
            "name": "Lolipop! AI Gateway",
            "baseUrl": format!("{}/v1", gateway::base_url()),
            "api": "openai-completions",
            "apiKey": format!("!{} --dir {} token", sq(&me.to_string_lossy()), sq(&dir.to_string_lossy())),
            // pi sends `store: false`, which the gateway rejects with 400 invalid_request.
            "compat": { "supportsStore": false },
            "models": models,
        }}
    });
    store::atomic_write(
        &pi.join("models.json"),
        &serde_json::to_vec_pretty(&json)?,
        0o600,
    )?;
    let path = pi.join("settings.json");
    let mut s = fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    let keep = match (s["defaultProvider"].as_str(), s["defaultModel"].as_str()) {
        (Some("lolipop"), Some(m)) => ids.iter().any(|i| i == m),
        (Some(_), Some(_)) => true,
        _ => false,
    };
    if let (false, Some(m)) = (keep, default.or(ids.first().map(String::as_str))) {
        s["defaultProvider"] = "lolipop".into();
        s["defaultModel"] = m.into();
        store::atomic_write(&path, &serde_json::to_vec_pretty(&s)?, 0o600)?;
    }
    Ok(())
}

/// Applies model choices strictly inside `~/.config/lolipoper/` (`models-state.json` +
/// `pi/settings.json`). Never touches `~/.claude`, `~/.codex`, `~/.pi`, or `state.json`.
pub fn apply_models(dir: &Path, models: &Models) -> Result<()> {
    for opt in [
        models.claude.as_deref(),
        models.claude_haiku.as_deref(),
        models.codex.as_deref(),
        models.pi.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !gateway::is_valid_model_id(opt) {
            return Err(format!("invalid model id: {opt}").into());
        }
    }
    store::save_models(dir, models)?;
    if let Some(pi_model) = models.pi.as_deref() {
        let path = dir.join("pi").join("settings.json");
        let mut s = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .filter(|v| v.is_object())
            .unwrap_or_else(|| serde_json::json!({}));
        s["defaultProvider"] = "lolipop".into();
        s["defaultModel"] = pi_model.into();
        store::atomic_write(&path, &serde_json::to_vec_pretty(&s)?, 0o600)?;
    }
    Ok(())
}

/// Fetches `/v1/models` and updates caches, `models-state.json`, and `pi/models.json`.
/// Existing user model choices still served by the gateway are preserved.
pub fn prepare_models(dir: &Path, key_id: &str) -> std::result::Result<(), GatewayError> {
    let key = store::get_secret(dir, key_id).map_err(|_| GatewayError::AuthInvalid)?;
    let ids = gateway::models(&gateway::base_url(), &key)?;
    let _ = store::save_models_cache(dir, &ids);
    let picked = pick_models(&ids);
    let prev = store::load_models(dir);
    let codex_set: Vec<String> = ids.iter().filter_map(|i| codex_name(i)).collect();
    let keep = |opt: Option<String>, list: &[String]| {
        opt.filter(|m| gateway::is_valid_model_id(m) && list.iter().any(|x| x == m))
    };
    let merged = Models {
        claude: keep(prev.claude, &ids).or(picked.claude),
        claude_haiku: keep(prev.claude_haiku, &ids).or(picked.claude_haiku),
        codex: keep(prev.codex, &codex_set).or(picked.codex),
        pi: keep(prev.pi, &ids).or(picked.pi),
        fetched: !ids.is_empty(),
    };
    let _ = store::save_models(dir, &merged);
    let _ = write_pi(dir, &ids, merged.pi.as_deref().or(merged.claude.as_deref()));
    Ok(())
}

/// Ensures herdr binary + shims + shell wrapper + herdr config are ready.
pub fn prepare_session(dir: &Path) -> Result<LaunchPlan> {
    let herdr = ensure_herdr(dir)?;
    let user_shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty() && !s.starts_with(&*dir.to_string_lossy()))
        .unwrap_or_else(|| "/bin/sh".into());
    let config = prepare(dir, &user_shell)?;
    Ok(LaunchPlan { herdr, config })
}

/// Spawns `ensure-panel` in the background, records this client PID, and `exec`s herdr.
pub fn exec_herdr(dir: &Path, plan: LaunchPlan) -> Result<()> {
    check_not_nested()?;
    store::register_client_pid(dir);
    // One-shot helper that attaches the right-side pane(s) once the herdr server is ready.
    let (cols, rows) = ratatui::crossterm::terminal::size().unwrap_or((80, 24));
    let me = dir.join("bin").join("lolipoper");
    let _ = Command::new(&me)
        .args([
            "--dir",
            &dir.to_string_lossy(),
            "ensure-panel",
            &cols.to_string(),
            &rows.to_string(),
        ])
        .env("HERDR_CONFIG_PATH", &plan.config)
        .env(HERDR_XDG[0], dir)
        .env(HERDR_XDG[1], dir.join("state"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    let mut cmd = Command::new(plan.herdr);
    // Started from inside another herdr pane, these would point at that server.
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("HERDR_") {
            cmd.env_remove(k);
        }
    }
    Err(cmd
        .args(["--session", "lolipoper"])
        .env("HERDR_CONFIG_PATH", plan.config)
        .env(HERDR_XDG[0], dir)
        .env(HERDR_XDG[1], dir.join("state"))
        .exec()
        .into())
}

fn herdr_cli(dir: &Path) -> Command {
    let mut cmd = Command::new(herdr_bin_path(dir));
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("HERDR_") {
            cmd.env_remove(k);
        }
    }
    cmd.args(["--session", "lolipoper"])
        .env("HERDR_CONFIG_PATH", dir.join("herdr").join("config.toml"))
        .env(HERDR_XDG[0], dir)
        .env(HERDR_XDG[1], dir.join("state"));
    cmd
}

fn herdr_snapshot(dir: &Path) -> Option<serde_json::Value> {
    let out = herdr_cli(dir)
        .args(["api", "snapshot"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.pointer("/result/snapshot")
        .or_else(|| v.get("result"))
        .cloned()
}

fn split_and_label(
    dir: &Path,
    target_pane: &str,
    direction: &str,
    ratio: &str,
    pane_mode: &str,
    label: &str,
) -> Option<String> {
    let out = herdr_cli(dir)
        .args([
            "pane",
            "split",
            target_pane,
            "--direction",
            direction,
            "--ratio",
            ratio,
            "--env",
            &format!("LOLIPOPER_PANE={pane_mode}"),
            "--no-focus",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let new_id = v
        .pointer("/result/pane/pane_id")
        .or_else(|| v.pointer("/pane/pane_id"))
        .and_then(|s| s.as_str())?
        .to_string();
    let _ = herdr_cli(dir)
        .args(["pane", "rename", &new_id, label])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Some(new_id)
}

fn open_right_panels(dir: &Path, anchor_pane: &str, area_height: u64) {
    if area_height >= STACKED_PANEL_MIN_HEIGHT {
        // Plan A: Gateway (top) + Models (bottom) stacked on the right.
        if let Some(top_id) = split_and_label(
            dir,
            anchor_pane,
            "right",
            "0.68",
            "status",
            PANEL_STATUS_LABEL,
        ) {
            let _ = split_and_label(dir, &top_id, "down", "0.42", "models", PANEL_MODELS_LABEL);
        }
    } else {
        // Fallback for height < 26: single merged pane.
        let _ = split_and_label(
            dir,
            anchor_pane,
            "right",
            "0.68",
            "combined",
            PANEL_STATUS_LABEL,
        );
    }
}

fn is_panel_pane(p: &serde_json::Value) -> bool {
    matches!(
        p.get("label").and_then(|l| l.as_str()),
        Some(PANEL_STATUS_LABEL | PANEL_MODELS_LABEL)
    )
}

fn pane_runs_lolipoper(dir: &Path, pane_id: &str) -> bool {
    let Ok(out) = herdr_cli(dir)
        .args(["pane", "process-info", "--pane", pane_id])
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return false;
    };
    v.pointer("/result/process_info/foreground_processes")
        .and_then(|a| a.as_array())
        .is_some_and(|procs| {
            procs.iter().any(|p| {
                p.get("name")
                    .and_then(|n| n.as_str())
                    .is_some_and(|n| n == "lolipoper")
            })
        })
}

fn close_panes(dir: &Path, ids: &[&str]) {
    for pid in ids {
        let _ = herdr_cli(dir)
            .args(["pane", "close", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// `lolipoper ensure-panel [cols rows]`: idempotently adds right-side pane(s) to the initial tab.
/// Also repairs stale panel panes restored as plain shells after a herdr server restart.
pub fn ensure_panel(dir: &Path, term_size: Option<(u64, u64)>) -> Result<()> {
    for _ in 0..35 {
        if let Some(snap) = herdr_snapshot(dir)
            && let Some(panes) = snap.get("panes").and_then(|p| p.as_array())
            && !panes.is_empty()
        {
            let panel_ids: Vec<&str> = panes
                .iter()
                .filter(|p| is_panel_pane(p))
                .filter_map(|p| p.get("pane_id").and_then(|s| s.as_str()))
                .collect();
            if !panel_ids.is_empty() {
                if panel_ids.iter().all(|id| pane_runs_lolipoper(dir, id)) {
                    return Ok(());
                }
                // Stale panes restored by herdr as plain shells after a server restart.
                close_panes(dir, &panel_ids);
            }
            if let Some((cols, _)) = term_size
                && cols < AUTO_PANEL_MIN_TERM_COLS
            {
                return Ok(());
            }
            let tab_id = snap
                .get("focused_tab_id")
                .and_then(|s| s.as_str())
                .or_else(|| panes[0].get("tab_id").and_then(|s| s.as_str()));
            let layout = snap
                .get("layouts")
                .and_then(|l| l.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|l| l.get("tab_id").and_then(|s| s.as_str()) == tab_id)
                        .or_else(|| arr.first())
                });
            let area_h = term_size.map(|(_, r)| r).unwrap_or_else(|| {
                layout
                    .and_then(|l| l.pointer("/area/height"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(24)
            });
            let anchor = panes
                .iter()
                .filter(|p| p.get("tab_id").and_then(|s| s.as_str()) == tab_id)
                .find(|p| !is_panel_pane(p))
                .and_then(|p| p.get("pane_id").and_then(|s| s.as_str()));
            if let Some(pane_id) = anchor {
                open_right_panels(dir, pane_id, area_h);
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

/// `lolipoper toggle-panel` (`Ctrl+B i`): toggles right-side pane(s) in the active tab.
pub fn toggle_panel(dir: &Path) -> Result<()> {
    let Some(snap) = herdr_snapshot(dir) else {
        return Ok(());
    };
    let Some(panes) = snap.get("panes").and_then(|p| p.as_array()) else {
        return Ok(());
    };
    let tab_id = snap.get("focused_tab_id").and_then(|s| s.as_str());
    let tab_panels: Vec<&str> = panes
        .iter()
        .filter(|p| p.get("tab_id").and_then(|s| s.as_str()) == tab_id)
        .filter(|p| is_panel_pane(p))
        .filter_map(|p| p.get("pane_id").and_then(|s| s.as_str()))
        .collect();
    if !tab_panels.is_empty() {
        close_panes(dir, &tab_panels);
        return Ok(());
    }
    let area_h = snap
        .get("layouts")
        .and_then(|l| l.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|l| l.get("tab_id").and_then(|s| s.as_str()) == tab_id)
        })
        .and_then(|l| l.pointer("/area/height"))
        .and_then(|v| v.as_u64())
        .unwrap_or(24);
    let anchor = snap
        .get("focused_pane_id")
        .and_then(|s| s.as_str())
        .or_else(|| {
            panes
                .iter()
                .find(|p| p.get("tab_id").and_then(|s| s.as_str()) == tab_id)
                .and_then(|p| p.get("pane_id").and_then(|s| s.as_str()))
        });
    if let Some(pane_id) = anchor {
        open_right_panels(dir, pane_id, area_h);
    }
    Ok(())
}

/// `lolipoper status-line`: single-line summary for herdr's `[[ui.tab_bar_right]]`.
/// Reads `status-cache.json` with zero HTTP calls when fresh; only refreshes when stale
/// (>120s) and an attached client exists without an auth failure.
pub fn status_line(dir: &Path) -> Result<()> {
    let state = State::load(dir)?;
    let Some(key_id) = state.last.as_deref() else {
        return Ok(());
    };
    let fallback_label = state.key_label(key_id).unwrap_or(key_id).to_string();
    let now = store::now_unix();
    let mut cache = store::load_status_cache(dir).filter(|c| c.key_id == key_id);

    let need_fetch = match &cache {
        None => true,
        Some(c) if c.auth_failed => false,
        Some(c) => now.saturating_sub(c.updated_at) >= 120,
    };
    if need_fetch
        && store::has_attached_client(dir)
        && let Ok(secret) = store::get_secret(dir, key_id)
    {
        match gateway::key_info_fast(&gateway::base_url(), &secret) {
            Ok(info) => {
                let label = if info.label.is_empty() {
                    fallback_label.clone()
                } else {
                    info.label.clone()
                };
                let updated = StatusCache {
                    key_id: key_id.to_string(),
                    label,
                    info: Some(info),
                    error_short: None,
                    auth_failed: false,
                    updated_at: now,
                    updated_hm: store::local_hm(),
                };
                let _ = store::save_status_cache(dir, &updated);
                cache = Some(updated);
            }
            Err(e) => {
                let mut updated = cache.unwrap_or(StatusCache {
                    key_id: key_id.to_string(),
                    label: fallback_label.clone(),
                    info: None,
                    error_short: None,
                    auth_failed: false,
                    updated_at: now,
                    updated_hm: store::local_hm(),
                });
                updated.error_short = Some(e.short_label(is_ja()));
                updated.auth_failed = e.is_auth();
                updated.updated_at = now;
                let _ = store::save_status_cache(dir, &updated);
                cache = Some(updated);
            }
        }
    }

    let line = format_status_line(cache.as_ref(), &fallback_label, is_ja());
    println!("{line}");
    Ok(())
}

pub fn format_status_line(cache: Option<&StatusCache>, fallback_label: &str, ja: bool) -> String {
    let Some(c) = cache else {
        return if ja {
            "LP: 取得中…".into()
        } else {
            "LP: loading…".into()
        };
    };
    let name = truncate_width(
        if c.label.is_empty() {
            fallback_label
        } else {
            &c.label
        },
        16,
    );
    if c.auth_failed {
        return if ja {
            format!("✗ {name} │ 無効")
        } else {
            format!("✗ {name} │ invalid")
        };
    }
    let stale = c.error_short.is_some();
    match &c.info {
        Some(info) => {
            let exp_expired =
                gateway::expiry_status(info.expires_at.as_deref()) == ExpiryState::Expired;
            if exp_expired {
                return if ja {
                    format!("✗ {name} │ 期限切れ")
                } else {
                    format!("✗ {name} │ expired")
                };
            }
            let suffix = if stale {
                if ja { " (旧)" } else { " (old)" }
            } else {
                ""
            };
            format_status_budget(&name, info, stale, suffix, ja)
        }
        None => {
            if ja {
                format!("! {name} │ オフライン")
            } else {
                format!("! {name} │ offline")
            }
        }
    }
}

fn format_status_budget(name: &str, info: &KeyInfo, stale: bool, suffix: &str, ja: bool) -> String {
    match (info.limit, info.remaining()) {
        (Some(lim), Some(rem)) => {
            if rem <= 0.0 {
                return if ja {
                    format!("✗ {name} │ 上限到達{suffix}")
                } else {
                    format!("✗ {name} │ limit reached{suffix}")
                };
            }
            let warn = stale || (lim > 0.0 && rem / lim <= 0.15) || rem <= 500.0;
            let pre = if warn { "! " } else { "" };
            if ja {
                format!("{pre}{name} │ 残 {}{suffix}", yen(rem))
            } else {
                format!("{pre}{name} │ {} left{suffix}", yen(rem))
            }
        }
        _ => {
            let pre = if stale { "! " } else { "" };
            let used = yen(info.usage.unwrap_or(0.0));
            if ja {
                format!("{pre}{name} │ 利用 {used}{suffix}")
            } else {
                format!("{pre}{name} │ {used} used{suffix}")
            }
        }
    }
}

/// `lolipoper token`: prints the current key (Codex `auth.command`, pi `apiKey`).
pub fn token(dir: &Path) -> Result<()> {
    let state = State::load(dir)?;
    let id = state.last.ok_or("no key selected; run lolipoper")?;
    println!("{}", store::get_secret(dir, &id)?);
    Ok(())
}

/// First `cli` on PATH that is not one of our shims.
fn find_real(cli: &str, shims: &Path) -> Option<PathBuf> {
    let shims = fs::canonicalize(shims).ok();
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|d| !d.as_os_str().is_empty() && d.is_absolute())
        .filter(|d| fs::canonicalize(d).ok() != shims)
        .map(|d| d.join(cli))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

fn install_hint(cli: &str) -> String {
    let how = match cli {
        "claude" => "curl -fsSL https://claude.ai/install.sh | bash",
        "codex" => "npm install -g @openai/codex",
        _ => "curl -fsSL https://pi.dev/install.sh | sh",
    };
    if is_ja() {
        format!(
            "lolipoper: {cli} が見つかりません。lolipoper は自動では入れません。入れるには:\n  {how}"
        )
    } else {
        format!(
            "lolipoper: {cli} is not installed. lolipoper does not install it. To install:\n  {how}"
        )
    }
}

fn no_codex_model(fetched: bool) -> &'static str {
    if !fetched {
        t(
            "lolipoper: モデル一覧がまだ取得できていないため Codex を起動できません。\n  Ctrl+B m を開いて r でモデル一覧を再取得するか、lolipoper を再起動してください。",
            "lolipoper: model list has not been fetched yet, so Codex cannot start.\n  Press Ctrl+B m then r to fetch models, or restart lolipoper.",
        )
    } else {
        t(
            "lolipoper: ゲートウェイのモデル一覧に OpenAI のモデルが無いため、Codex を起動できません。\n  コンソールでこのキーが使えるモデルを確認してください。",
            "lolipoper: the gateway lists no OpenAI model for this key, so Codex cannot start.\n  Check which models this key may use in the console.",
        )
    }
}

/// The real CLI's command line with gateway settings. The key goes only to this process.
fn shim_command(cli: &str, real: &Path, dir: &Path, key: &str, m: &Models) -> Command {
    let mut cmd = Command::new(real);
    match cli {
        "claude" => {
            // The gateway rejects requests with more than one auth header.
            cmd.env_remove("ANTHROPIC_API_KEY")
                .env_remove("ANTHROPIC_DEFAULT_SONNET_MODEL")
                .env_remove("ANTHROPIC_DEFAULT_OPUS_MODEL")
                .env_remove("ANTHROPIC_SMALL_FAST_MODEL")
                .env("ANTHROPIC_BASE_URL", gateway::base_url())
                .env("ANTHROPIC_AUTH_TOKEN", key);
            if let Some(x) = m
                .claude
                .as_deref()
                .filter(|s| gateway::is_valid_model_id(s))
            {
                cmd.env("ANTHROPIC_MODEL", x);
            }
            if let Some(x) = m
                .claude_haiku
                .as_deref()
                .filter(|s| gateway::is_valid_model_id(s))
            {
                cmd.env("ANTHROPIC_DEFAULT_HAIKU_MODEL", x);
            }
            // The gateway reserves balance from max_tokens before each request, and
            // Claude Code's large default fails with 402 on small balances.
            if std::env::var_os("CLAUDE_CODE_MAX_OUTPUT_TOKENS").is_none() {
                cmd.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "8192");
            }
        }
        "codex" => {
            let me = dir.join("bin").join("lolipoper");
            cmd.args([
                "-c",
                "model_provider=\"lolipop\"",
                "-c",
                &format!(
                    "model_providers.lolipop={{name=\"Lolipop! AI Gateway\",base_url={},wire_api=\"responses\",auth={{command={},args=[\"--dir\",{},\"token\"]}}}}",
                    toml_str(&format!("{}/v1", gateway::base_url())),
                    toml_str(&me.to_string_lossy()),
                    toml_str(&dir.to_string_lossy()),
                ),
            ]);
            if let Some(x) = m.codex.as_deref().filter(|s| gateway::is_valid_model_id(s)) {
                cmd.args(["-c", &format!("model={}", toml_str(x))]);
            }
        }
        _ => {
            cmd.env("PI_CODING_AGENT_DIR", dir.join("pi"));
        }
    }
    cmd
}

/// `lolipoper shim <cli> [args]`: runs inside herdr panes in place of the real CLI.
pub fn shim(dir: &Path, cli: &str, args: &[String]) -> Result<()> {
    let Some(real) = find_real(cli, &dir.join("shims")) else {
        eprintln!("{}", install_hint(cli));
        std::process::exit(127);
    };
    store::touch_activity(dir);
    let state = State::load(dir)?;
    let models = store::load_models(dir);
    if cli == "codex" && models.codex.is_none() {
        eprintln!("{}", no_codex_model(models.fetched));
        std::process::exit(1);
    }
    let id = state
        .last
        .as_deref()
        .ok_or("no key selected; run lolipoper")?;
    // codex and pi fetch the key themselves through `lolipoper token`.
    let key = match cli {
        "claude" => store::get_secret(dir, id)?,
        _ => String::new(),
    };
    Err(shim_command(cli, &real, dir, &key, &models)
        .args(args)
        .exec()
        .into())
}

const ZSH_FILES: [&str; 4] = [".zshenv", ".zprofile", ".zshrc", ".zlogin"];

/// zsh startup files that source the user's own files from their ZDOTDIR,
/// then put the shims first in PATH again (rc files often prepend to PATH).
fn zsh_file(name: &str, shims: &str) -> String {
    let mut s = format!(
        "# Written by lolipoper. Sources your own {name}.\n\
         _lp_dir=\"$ZDOTDIR\"\n\
         ZDOTDIR=\"${{LOLIPOPER_USER_ZDOTDIR:-$HOME}}\"\n\
         [[ -r \"$ZDOTDIR/{name}\" ]] && source \"$ZDOTDIR/{name}\"\n\
         LOLIPOPER_USER_ZDOTDIR=\"$ZDOTDIR\"\n\
         ZDOTDIR=\"$_lp_dir\"\n\
         unset _lp_dir\n"
    );
    // .zlogin runs last in a login shell.
    if name == ".zlogin" {
        s += &format!(
            "_lp_shims={}\npath=(\"$_lp_shims\" ${{path:#\"$_lp_shims\"}})\nunset _lp_shims\n\
             ZDOTDIR=\"$LOLIPOPER_USER_ZDOTDIR\"\nunset LOLIPOPER_USER_ZDOTDIR\n",
            sq(shims)
        );
    }
    s
}

fn bash_rc(shims: &str) -> String {
    format!(
        "# Written by lolipoper. Runs your login files like `bash -l` would.\n\
         [ -r /etc/profile ] && . /etc/profile\n\
         for _lp in ~/.bash_profile ~/.bash_login ~/.profile; do [ -r \"$_lp\" ] && {{ . \"$_lp\"; break; }}; done\n\
         unset _lp\n\
         PATH={}:\"$PATH\"; export PATH\n",
        sq(shims)
    )
}

/// `lolipoper shell <user shell>`: herdr's `default_shell`. Starts the user's shell
/// as an interactive login shell with the shims first in PATH.
pub fn shell(dir: &Path, user_shell: &str) -> Result<()> {
    let shims = dir.join("shims");
    let shims_s = shims.to_string_lossy().to_string();
    let mut cmd = Command::new(user_shell);
    match Path::new(user_shell).file_name().and_then(|n| n.to_str()) {
        Some("zsh") => {
            let zdir = dir.join("zsh");
            fs::create_dir_all(&zdir)?;
            for f in ZSH_FILES {
                store::atomic_write(&zdir.join(f), zsh_file(f, &shims_s).as_bytes(), 0o600)?;
            }
            let user = std::env::var_os("ZDOTDIR").unwrap_or_else(|| store::home().into());
            cmd.env("LOLIPOPER_USER_ZDOTDIR", user)
                .env("ZDOTDIR", zdir)
                .args(["-l", "-i"]);
        }
        Some("bash") => {
            let rc = dir.join("bash-rc");
            store::atomic_write(&rc, bash_rc(&shims_s).as_bytes(), 0o600)?;
            cmd.arg("--rcfile").arg(rc).arg("-i");
        }
        Some("fish") => {
            let q = shims_s.replace('\\', r"\\").replace('\'', r"\'");
            cmd.args(["-l", "-i", "-C", &format!("set -gx PATH '{q}' $PATH")]);
        }
        _ => {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let paths = std::iter::once(shims).chain(std::env::split_paths(&path));
            cmd.arg("-l").env("PATH", std::env::join_paths(paths)?);
        }
    }
    Err(cmd.exec().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn choose_keeps_default_when_served() {
        let l = ids(&["auto", "claude-sonnet-5-5", "claude-opus-5-5"]);
        assert_eq!(
            choose("claude-opus-5-5", "claude-", &l).as_deref(),
            Some("claude-opus-5-5")
        );
    }

    #[test]
    fn choose_picks_closest_with_prefix() {
        let l = ids(&[
            "auto",
            "claude-sonnet-5",
            "claude-opus-5",
            "claude-opus-5-1",
            "gpt-6",
        ]);
        assert_eq!(
            choose("claude-opus-5-5", "claude-", &l).as_deref(),
            Some("claude-opus-5-1")
        );
        assert_eq!(
            choose("claude-haiku-5-5", "claude-", &l).as_deref(),
            Some("claude-sonnet-5")
        );
        assert_eq!(choose("gpt-6.2-sol", "gpt-", &l).as_deref(), Some("gpt-6"));
        assert_eq!(choose("gpt-6.2-sol", "gpt-", &ids(&["auto"])), None);
        // Same start, so the matching end (`-sol`) wins over list order.
        let l = ids(&["gpt-6-astra", "gpt-6-luna", "gpt-6-sol"]);
        assert_eq!(
            choose("gpt-6.2-sol", "gpt-", &l).as_deref(),
            Some("gpt-6-sol")
        );
    }

    #[test]
    fn codex_names_pick_and_presets() {
        assert_eq!(
            codex_name("openai/gpt-5-6-sol").as_deref(),
            Some("gpt-5.6-sol")
        );
        assert_eq!(codex_name("openai/gpt-6-sol").as_deref(), Some("gpt-6-sol"));
        assert_eq!(
            codex_name("openai/gpt-oss-120b").as_deref(),
            Some("gpt-oss-120b")
        );
        assert_eq!(codex_name("claude-opus-5-5"), None);

        let catalog = ids(&[
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "openai/gpt-5-6-sol",
            "openai/gpt-6-astra",
            "openai/gpt-6-sol",
            "openai/gpt-oss-120b",
            "google/gemini-2.5-flash",
        ]);
        let def = pick_models(&catalog);
        assert_eq!(def.claude.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(def.codex.as_deref(), Some("gpt-6-sol"));
        assert_eq!(def.pi.as_deref(), Some("claude-opus-5-5"));

        let bal = compute_preset(ModelPreset::Balanced, &def, &catalog);
        assert_eq!(bal.claude.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(bal.codex.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(bal.pi.as_deref(), Some("claude-sonnet-5-5"));

        let fast = compute_preset(ModelPreset::Fast, &def, &catalog);
        assert_eq!(fast.claude.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(fast.codex.as_deref(), Some("gpt-6-astra"));
        assert_eq!(fast.pi.as_deref(), Some("claude-haiku-5-5"));

        assert_eq!(compute_preset(ModelPreset::Default, &fast, &catalog), def);
    }

    #[test]
    fn fetch_verified_checks_digest() {
        let dir = store::tests::tmpdir("fetch");
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("bin");
        let (base, _) = gateway::mock::serve(2, 200, "hello");
        let good = sha256_hex(b"hello");
        let bad = sha256_hex(b"other");
        assert!(fetch_verified(&base, &bad, &dest).is_err());
        assert!(!dest.exists(), "nothing is written on a digest mismatch");
        fetch_verified(&base, &good, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"hello");
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o755
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_supported_platform_has_a_digest() {
        for (os, arch) in [
            ("macos", "aarch64"),
            ("macos", "x86_64"),
            ("linux", "aarch64"),
            ("linux", "x86_64"),
        ] {
            let (asset, sha) = herdr_asset(os, arch).unwrap();
            assert_eq!(asset, format!("herdr-{os}-{arch}"));
            assert_eq!(sha.len(), 64);
        }
    }

    #[test]
    fn claude_gets_one_auth_and_models() {
        let m = Models {
            claude: Some("claude-x".into()),
            claude_haiku: Some("claude-h".into()),
            codex: None,
            pi: None,
            fetched: true,
        };
        let c = shim_command(
            "claude",
            Path::new("/bin/claude"),
            Path::new("/d"),
            "test-key",
            &m,
        );
        let envs: Vec<_> = c
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect();
        assert!(envs.contains(&("ANTHROPIC_API_KEY".into(), None)));
        assert!(envs.contains(&("ANTHROPIC_DEFAULT_SONNET_MODEL".into(), None)));
        assert!(envs.contains(&("ANTHROPIC_AUTH_TOKEN".into(), Some("test-key".into()))));
        assert!(envs.contains(&("ANTHROPIC_BASE_URL".into(), Some(gateway::BASE_URL.into()))));
        assert!(envs.contains(&("ANTHROPIC_MODEL".into(), Some("claude-x".into()))));
        assert!(envs.contains(&(
            "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
            Some("claude-h".into())
        )));
        let cap = ("CLAUDE_CODE_MAX_OUTPUT_TOKENS".into(), Some("8192".into()));
        let user_set = std::env::var_os("CLAUDE_CODE_MAX_OUTPUT_TOKENS").is_some();
        assert_eq!(envs.contains(&cap), !user_set);
        assert_eq!(c.get_args().count(), 0);
    }

    #[test]
    fn codex_uses_config_overrides_and_no_key_in_env_or_args() {
        let m = Models {
            codex: Some("gpt-x".into()),
            ..Models::default()
        };
        let c = shim_command("codex", Path::new("/bin/codex"), Path::new("/d"), "", &m);
        assert_eq!(c.get_envs().count(), 0);
        let args: Vec<_> = c
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(args[1], "model_provider=\"lolipop\"");
        assert_eq!(
            args[3],
            "model_providers.lolipop={name=\"Lolipop! AI Gateway\",base_url=\"https://ai-gateway.lolipop.jp/v1\",wire_api=\"responses\",auth={command=\"/d/bin/lolipoper\",args=[\"--dir\",\"/d\",\"token\"]}}"
        );
        assert_eq!(args[5], "model=\"gpt-x\"");
    }

    #[test]
    fn pi_gets_its_own_agent_dir_and_apply_models_isolated() {
        let dir = store::tests::tmpdir("pi");
        let read = |f: &str| -> serde_json::Value {
            serde_json::from_slice(&fs::read(dir.join("pi").join(f)).unwrap()).unwrap()
        };
        let l = ids(&["a", "claude-a", "claude-b"]);
        write_pi(&dir, &l, Some("claude-a")).unwrap();
        let p = &read("models.json")["providers"]["lolipop"];
        assert_eq!(p["baseUrl"], "https://ai-gateway.lolipop.jp/v1");
        assert_eq!(p["models"][1]["id"], "claude-a");
        assert_eq!(p["compat"]["supportsStore"], false);
        assert!(p["apiKey"].as_str().unwrap().starts_with("!'"));
        assert_eq!(read("settings.json")["defaultModel"], "claude-a");

        // apply_models updates models-state.json + pi/settings.json without touching state.json.
        let m = Models {
            claude: Some("claude-b".into()),
            claude_haiku: Some("claude-a".into()),
            codex: Some("gpt-6-sol".into()),
            pi: Some("claude-b".into()),
            fetched: true,
        };
        apply_models(&dir, &m).unwrap();
        assert_eq!(store::load_models(&dir), m);
        assert_eq!(read("settings.json")["defaultModel"], "claude-b");
        assert!(!dir.join("state.json").exists());

        // Reject invalid model IDs.
        let bad = Models {
            codex: Some("gpt\ninjected".into()),
            ..Models::default()
        };
        assert!(apply_models(&dir, &bad).is_err());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn herdr_config_keeps_herdr_settings_and_adds_panels() {
        let first = herdr_config("", "/x/shell", "/x/me", "/x/dir").unwrap();
        assert!(first.contains("onboarding = false"));
        assert!(first.contains("default_shell = \"/x/shell\""));
        assert!(first.contains("version_check = false"));
        assert!(first.contains("manifest_check = false"));
        assert!(first.contains("tab_bar_right"));
        assert!(first.contains("prefix+m"));
        assert!(first.contains("prefix+i"));

        let herdr = format!("{first}\n[theme]\nname = \"catppuccin\"\n");
        let next = herdr_config(&herdr, "/y/shell", "/y/me", "/y/dir").unwrap();
        assert!(next.contains("name = \"catppuccin\""));
        assert!(next.contains("default_shell = \"/y/shell\""));
        assert!(!next.contains("/x/shell"));
        assert_eq!(next.matches("prefix+m").count(), 1);
        assert_eq!(next.matches("prefix+i").count(), 1);
        assert_eq!(next.matches("status-line").count(), 1);
    }

    #[test]
    fn status_line_formats_all_states() {
        let ok = StatusCache {
            key_id: "k1".into(),
            label: "dev-key".into(),
            info: Some(KeyInfo {
                label: "dev-key".into(),
                limit: Some(5000.0),
                limit_remaining: Some(3750.0),
                limit_reset: None,
                usage: Some(1250.0),
                expires_at: Some("2027-03-31T00:00:00Z".into()),
            }),
            error_short: None,
            auth_failed: false,
            updated_at: 1,
            updated_hm: "12:00".into(),
        };
        assert_eq!(
            format_status_line(Some(&ok), "dev-key", true),
            "dev-key │ 残 ¥3,750"
        );
        assert_eq!(
            format_status_line(Some(&ok), "dev-key", false),
            "dev-key │ ¥3,750 left"
        );
        let mut stale = ok.clone();
        stale.error_short = Some("offline".into());
        assert_eq!(
            format_status_line(Some(&stale), "dev-key", true),
            "! dev-key │ 残 ¥3,750 (旧)"
        );
    }

    #[test]
    fn panes_get_the_users_xdg_back() {
        let lines = restore_env(|k| (k == "XDG_CONFIG_HOME").then(|| "/u/c'x".into()));
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!("{lines}env"))
            .env("XDG_CONFIG_HOME", "/lolipoper")
            .env("XDG_STATE_HOME", "/lolipoper/state")
            .output()
            .unwrap();
        let env = String::from_utf8(out.stdout).unwrap();
        assert!(env.lines().any(|l| l == "XDG_CONFIG_HOME=/u/c'x"));
        assert!(!env.lines().any(|l| l.starts_with("XDG_STATE_HOME=")));
    }

    #[test]
    fn quoting_escapes_control_chars() {
        assert_eq!(sq("a'b"), r"'a'\''b'");
        assert_eq!(toml_str("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
    }
}
