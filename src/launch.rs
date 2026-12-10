//! Starting herdr, right-side panels, status-line, shell wrapper, and CLI shims.

use crate::gateway::{self, BudgetState, ExpiryState, GatewayError};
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

const CLAUDE_DEFAULT: &str = "claude-opus-5-5";
const CLAUDE_HAIKU_DEFAULT: &str = "claude-haiku-5-5";
const CODEX_DEFAULT: &str = "gpt-6.2-sol";

pub const CLIS: [&str; 3] = ["claude", "codex", "pi"];
const PANEL_STATUS_LABEL: &str = "Gateway";
const PANEL_MODELS_LABEL: &str = "Models";

/// Minimum herdr pane-area width (excluding the ~26-col sidebar) to auto-open right panes (~114+ outer cols).
const AUTO_PANEL_MIN_AREA_WIDTH: u64 = 88;
/// Minimum pane-area height (excluding 1-row tab bar) for stacked Plan A (= outer terminal >= 26 rows).
const STACKED_PANEL_MIN_AREA_HEIGHT: u64 = 25;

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

/// Codex's name for a gateway OpenAI model (`openai/gpt-5-6-sol` -> `gpt-5.6-sol`).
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

/// Computes a batch model preset via `choose()` target tables. Unmatched CLIs keep current values.
pub fn compute_preset(preset: ModelPreset, current: &Models, ids: &[String]) -> Models {
    if preset == ModelPreset::Default {
        return pick_models(ids);
    }
    let codex_ids: Vec<String> = ids.iter().filter_map(|i| codex_name(i)).collect();
    let (cl_target, cl_pre, cx_target, cx_pre) = match preset {
        ModelPreset::High => (CLAUDE_DEFAULT, "claude-opus-", CODEX_DEFAULT, "gpt-"),
        ModelPreset::Balanced => ("claude-sonnet-5-5", "claude-sonnet-", "gpt-5.6-sol", "gpt-"),
        ModelPreset::Fast => (CLAUDE_HAIKU_DEFAULT, "claude-haiku-", "gpt-6-mini", "gpt-"),
        ModelPreset::Default => unreachable!(),
    };
    let mut next = current.clone();
    next.fetched = !ids.is_empty();
    let cl = choose(cl_target, cl_pre, ids).or_else(|| {
        (preset == ModelPreset::High).then(|| choose(CLAUDE_DEFAULT, "claude-", ids))?
    });
    if let Some(m) = cl {
        next.claude = Some(m.clone());
        next.pi = Some(m);
    }
    let cx = if preset == ModelPreset::Fast {
        codex_ids
            .iter()
            .find(|m| {
                ["mini", "astra", "oss", "nano"]
                    .iter()
                    .any(|k| m.contains(k))
            })
            .cloned()
    } else {
        choose(cx_target, cx_pre, &codex_ids)
    };
    if let Some(m) = cx {
        next.codex = Some(m);
    }
    next
}

fn sha256_hex(b: &[u8]) -> String {
    crate::hex_encode(&Sha256::digest(b))
}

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

fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn toml_str(s: &str) -> String {
    toml_edit::Value::from(s).to_string()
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

/// Writes shell rc files (once, during `prepare`) and returns the `exec ...` line for `bin/shell`.
fn write_shell_rc_and_exec(dir: &Path, user_shell: &str) -> Result<String> {
    let shims = dir.join("shims");
    let shims_s = shims.to_string_lossy().to_string();
    let us_q = sq(user_shell);
    match Path::new(user_shell).file_name().and_then(|n| n.to_str()) {
        Some("zsh") => {
            let zdir = dir.join("zsh");
            for f in ZSH_FILES {
                store::atomic_write(&zdir.join(f), zsh_file(f, &shims_s).as_bytes(), 0o600)?;
            }
            Ok(format!(
                "LOLIPOPER_USER_ZDOTDIR=\"${{ZDOTDIR:-$HOME}}\"; export LOLIPOPER_USER_ZDOTDIR\n\
                 ZDOTDIR={}; export ZDOTDIR\n\
                 exec {us_q} -l -i\n",
                sq(&zdir.to_string_lossy())
            ))
        }
        Some("bash") => {
            let rc = dir.join("bash-rc");
            store::atomic_write(&rc, bash_rc(&shims_s).as_bytes(), 0o600)?;
            Ok(format!(
                "exec {us_q} --rcfile {} -i\n",
                sq(&rc.to_string_lossy())
            ))
        }
        Some("fish") => {
            let q = shims_s.replace('\\', r"\\").replace('\'', r"\'");
            Ok(format!(
                "exec {us_q} -l -i -C {}\n",
                sq(&format!("set -gx PATH '{q}' $PATH"))
            ))
        }
        _ => Ok(format!(
            "PATH={}:\"$PATH\"; export PATH\nexec {us_q} -l\n",
            sq(&shims_s)
        )),
    }
}

/// Writes stable copy of this binary, shims, shell rc + `bin/shell` (direct `exec`), and herdr config.
fn prepare(dir: &Path, user_shell: &str) -> Result<()> {
    let bin = dir.join("bin");
    let shims = dir.join("shims");
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&shims)?;
    let me_path = bin.join("lolipoper");
    store::atomic_write(&me_path, &fs::read(std::env::current_exe()?)?, 0o755)?;
    let me = sq(&me_path.to_string_lossy());
    let dir_q = sq(&dir.to_string_lossy());
    for cli in CLIS {
        store::atomic_write(
            &shims.join(cli),
            format!("#!/bin/sh\nexec {me} --dir {dir_q} shim {cli} \"$@\"\n").as_bytes(),
            0o755,
        )?;
    }
    let exec_shell = write_shell_rc_and_exec(dir, user_shell)?;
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
         {exec_shell}",
        restore = restore_env(|k| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())),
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
    store::atomic_write(&config, new_cfg.as_bytes(), 0o600)
}

const HERDR_XDG: [&str; 2] = ["XDG_CONFIG_HOME", "XDG_STATE_HOME"];

fn restore_env(user: impl Fn(&str) -> Option<String>) -> String {
    HERDR_XDG
        .iter()
        .map(|k| match user(k) {
            Some(v) => format!("{k}={}; export {k}\n", sq(&v)),
            None => format!("unset {k}\n"),
        })
        .collect()
}

fn upsert_aot(
    table: &mut toml_edit::Table,
    key: &str,
    remove_if: impl Fn(&toml_edit::Table) -> bool,
    add: Vec<toml_edit::Table>,
) {
    let mut kept = toml_edit::ArrayOfTables::new();
    if let Some(existing) = table.get(key).and_then(|v| v.as_array_of_tables()) {
        for tbl in existing.iter().filter(|t| !remove_if(t)) {
            kept.push(tbl.clone());
        }
    }
    for tbl in add {
        kept.push(tbl);
    }
    table[key] = toml_edit::Item::ArrayOfTables(kept);
}

fn herdr_config(old: &str, shell: &str, me: &str, dir: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = old.parse().unwrap_or_default();
    doc["onboarding"] = toml_edit::value(false);
    doc.entry("terminal").or_insert(toml_edit::table())["default_shell"] = toml_edit::value(shell);
    let update = doc.entry("update").or_insert(toml_edit::table());
    update["version_check"] = toml_edit::value(false);
    update["manifest_check"] = toml_edit::value(false);

    let base_cmd = format!("{} --dir {}", sq(me), sq(dir));

    let mut status_tbl = toml_edit::Table::new();
    status_tbl["type"] = toml_edit::value("command");
    status_tbl["command"] = toml_edit::value(format!("{base_cmd} status-line"));
    status_tbl["interval_seconds"] = toml_edit::value(15);
    let ui = doc
        .entry("ui")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .ok_or("invalid [ui] table in herdr config")?;
    upsert_aot(
        ui,
        "tab_bar_right",
        |t| {
            t.get("command")
                .and_then(|v| v.as_str())
                .is_some_and(|c| c.contains("status-line"))
        },
        vec![status_tbl],
    );

    let mut m_cmd = toml_edit::Table::new();
    m_cmd["key"] = toml_edit::value("prefix+m");
    m_cmd["type"] = toml_edit::value("popup");
    m_cmd["command"] = toml_edit::value(format!("{base_cmd} panel models --popup"));
    m_cmd["width"] = toml_edit::value("90%");
    m_cmd["height"] = toml_edit::value("85%");

    let mut i_cmd = toml_edit::Table::new();
    i_cmd["key"] = toml_edit::value("prefix+i");
    i_cmd["type"] = toml_edit::value("shell");
    i_cmd["command"] = toml_edit::value(format!("{base_cmd} toggle-panel"));

    let keys = doc
        .entry("keys")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .ok_or("invalid [keys] table in herdr config")?;
    upsert_aot(
        keys,
        "command",
        |t| {
            t.get("key")
                .and_then(|v| v.as_str())
                .is_some_and(|k| k == "prefix+m" || k == "prefix+i")
        },
        vec![m_cmd, i_cmd],
    );
    Ok(doc.to_string())
}

fn write_pi_default(dir: &Path, model: &str, served_ids: Option<&[String]>) -> Result<()> {
    let path = dir.join("pi").join("settings.json");
    let mut s = store::read_json::<serde_json::Value>(&path)
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(ids) = served_ids {
        let keep = match (s["defaultProvider"].as_str(), s["defaultModel"].as_str()) {
            (Some("lolipop"), Some(m)) => ids.iter().any(|i| i == m),
            (Some(_), Some(_)) => true,
            _ => false,
        };
        if keep {
            return Ok(());
        }
    }
    s["defaultProvider"] = "lolipop".into();
    s["defaultModel"] = model.into();
    store::write_json(&path, &s)
}

/// Writes `pi/models.json` and ensures `pi/settings.json` has a valid default model.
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
            "compat": { "supportsStore": false },
            "models": models,
        }}
    });
    store::write_json(&pi.join("models.json"), &json)?;
    if let Some(m) = default.or(ids.first().map(String::as_str)) {
        write_pi_default(dir, m, Some(ids))?;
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
        write_pi_default(dir, pi_model, None)?;
    }
    Ok(())
}

pub fn prepare_models(dir: &Path, key_id: &str) -> std::result::Result<(), GatewayError> {
    let key = store::get_secret_gateway(dir, key_id)?;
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

pub fn prepare_session(dir: &Path) -> Result<()> {
    ensure_herdr(dir)?;
    let user_shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty() && !s.starts_with(&*dir.to_string_lossy()))
        .unwrap_or_else(|| "/bin/sh".into());
    prepare(dir, &user_shell)
}

pub fn exec_herdr(dir: &Path) -> Result<()> {
    check_not_nested()?;
    store::touch_activity(dir);
    let me = dir.join("bin").join("lolipoper");
    let _ = Command::new(&me)
        .args(["--dir", &dir.to_string_lossy(), "ensure-panel"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    Err(herdr_cli(dir).exec().into())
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

struct SnapInfo {
    area_w: u64,
    area_h: u64,
    anchor_pane: Option<String>,
    tab_panels: Vec<String>,
    all_panels: Vec<String>,
}

fn is_panel_pane(p: &serde_json::Value) -> bool {
    matches!(
        p.get("label").and_then(|l| l.as_str()),
        Some(PANEL_STATUS_LABEL | PANEL_MODELS_LABEL)
    )
}

fn inspect_snapshot(dir: &Path) -> Option<SnapInfo> {
    let out = herdr_cli(dir)
        .args(["api", "snapshot"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let snap = v.pointer("/result/snapshot").or_else(|| v.get("result"))?;
    let panes = snap.get("panes")?.as_array()?;
    if panes.is_empty() {
        return None;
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
    let pane_id =
        |p: &serde_json::Value| p.get("pane_id").and_then(|s| s.as_str()).map(String::from);
    let all_panels = panes
        .iter()
        .filter(|p| is_panel_pane(p))
        .filter_map(pane_id)
        .collect();
    let tab_panels = panes
        .iter()
        .filter(|p| p.get("tab_id").and_then(|s| s.as_str()) == tab_id && is_panel_pane(p))
        .filter_map(pane_id)
        .collect();
    let focused = snap.get("focused_pane_id").and_then(|s| s.as_str());
    let anchor_pane = panes
        .iter()
        .filter(|p| p.get("tab_id").and_then(|s| s.as_str()) == tab_id && !is_panel_pane(p))
        .find(|p| p.get("pane_id").and_then(|s| s.as_str()) == focused)
        .or_else(|| {
            panes
                .iter()
                .find(|p| p.get("tab_id").and_then(|s| s.as_str()) == tab_id && !is_panel_pane(p))
        })
        .and_then(pane_id);
    Some(SnapInfo {
        area_w: layout
            .and_then(|l| l.pointer("/area/width")?.as_u64())
            .unwrap_or(0),
        area_h: layout
            .and_then(|l| l.pointer("/area/height")?.as_u64())
            .unwrap_or(23),
        anchor_pane,
        tab_panels,
        all_panels,
    })
}

fn pane_runs_lolipoper(dir: &Path, pane_id: &str) -> bool {
    herdr_cli(dir)
        .args(["pane", "process-info", "--pane", pane_id])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
        .and_then(|v| {
            v.pointer("/result/process_info/foreground_processes")?
                .as_array()
                .cloned()
        })
        .is_some_and(|ps| {
            ps.iter()
                .any(|p| p.get("name").and_then(|n| n.as_str()) == Some("lolipoper"))
        })
}

fn close_panes(dir: &Path, ids: &[String]) {
    for pid in ids {
        let _ = herdr_cli(dir)
            .args(["pane", "close", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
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

fn open_right_panels(dir: &Path, anchor_pane: &str, area_w: u64, area_h: u64) {
    let ratio = if area_w <= 60 {
        "0.50"
    } else if area_w < 90 {
        "0.58"
    } else {
        "0.68"
    };
    if area_h >= STACKED_PANEL_MIN_AREA_HEIGHT {
        if let Some(top_id) = split_and_label(
            dir,
            anchor_pane,
            "right",
            ratio,
            "status",
            PANEL_STATUS_LABEL,
        ) {
            let _ = split_and_label(dir, &top_id, "down", "0.42", "models", PANEL_MODELS_LABEL);
        }
    } else {
        let _ = split_and_label(
            dir,
            anchor_pane,
            "right",
            ratio,
            "combined",
            PANEL_STATUS_LABEL,
        );
    }
}

/// `lolipoper ensure-panel`: idempotently adds right-side pane(s) to the initial tab.
/// Repairs stale shell panes restored by herdr after a server restart.
pub fn ensure_panel(dir: &Path) -> Result<()> {
    for _ in 0..35 {
        if inspect_snapshot(dir).is_some() {
            // Brief settle so the attaching client reports its real viewport area instead of headless 120x40.
            std::thread::sleep(Duration::from_millis(300));
            let Some(snap) = inspect_snapshot(dir) else {
                return Ok(());
            };
            if !snap.all_panels.is_empty() {
                if snap
                    .all_panels
                    .iter()
                    .all(|id| pane_runs_lolipoper(dir, id))
                {
                    return Ok(());
                }
                close_panes(dir, &snap.all_panels);
            }
            if snap.area_w >= AUTO_PANEL_MIN_AREA_WIDTH
                && let Some(anchor) = snap.anchor_pane.as_deref()
            {
                open_right_panels(dir, anchor, snap.area_w, snap.area_h);
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

/// `lolipoper toggle-panel` (`Ctrl+B i`): toggles right-side pane(s) in the active tab.
pub fn toggle_panel(dir: &Path) -> Result<()> {
    let Some(snap) = inspect_snapshot(dir) else {
        return Ok(());
    };
    if !snap.tab_panels.is_empty() {
        close_panes(dir, &snap.tab_panels);
    } else if let Some(anchor) = snap.anchor_pane.as_deref() {
        open_right_panels(dir, anchor, snap.area_w, snap.area_h);
    }
    Ok(())
}

/// `lolipoper status-line`: single-line summary for herdr's `[[ui.tab_bar_right]]`.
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
    if need_fetch && store::is_session_active(dir) {
        let prev = cache.as_ref().and_then(|c| c.info.clone());
        let res = store::get_secret_gateway(dir, key_id)
            .and_then(|s| gateway::key_info(&gateway::base_url(), &s));
        cache = Some(store::update_status_cache(
            dir,
            key_id,
            &fallback_label,
            prev,
            res.as_ref(),
            is_ja(),
        ));
    }
    println!(
        "{}",
        format_status_line(cache.as_ref(), &fallback_label, is_ja())
    );
    Ok(())
}

pub fn format_status_line(cache: Option<&StatusCache>, fallback_label: &str, ja: bool) -> String {
    let Some(c) = cache else {
        return if ja {
            "LP: 取得中…"
        } else {
            "LP: loading…"
        }
        .into();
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
    let Some(info) = &c.info else {
        return if ja {
            format!("! {name} │ オフライン")
        } else {
            format!("! {name} │ offline")
        };
    };
    if info.expiry_state() == ExpiryState::Expired {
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
    match info.budget_state() {
        BudgetState::Exhausted => {
            if ja {
                format!("✗ {name} │ 上限到達{suffix}")
            } else {
                format!("✗ {name} │ limit reached{suffix}")
            }
        }
        BudgetState::Low | BudgetState::Ok => {
            let pre = if stale || info.budget_state() == BudgetState::Low {
                "! "
            } else {
                ""
            };
            let rem = yen(info.remaining().unwrap_or(0.0));
            if ja {
                format!("{pre}{name} │ 残 {rem}{suffix}")
            } else {
                format!("{pre}{name} │ {rem} left{suffix}")
            }
        }
        BudgetState::NoLimit => {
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

pub fn token(dir: &Path) -> Result<()> {
    let state = State::load(dir)?;
    let id = state.last.ok_or("no key selected; run lolipoper")?;
    println!("{}", store::get_secret(dir, &id)?);
    Ok(())
}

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

fn shim_command(cli: &str, real: &Path, dir: &Path, key: &str, m: &Models) -> Command {
    let mut cmd = Command::new(real);
    match cli {
        "claude" => {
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

/// `lolipoper shell <user_shell>`: kept for `tests/shell.rs`; normal panes exec directly from `bin/shell`.
pub fn shell(dir: &Path, user_shell: &str) -> Result<()> {
    let script = write_shell_rc_and_exec(dir, user_shell)?;
    Err(Command::new("/bin/sh").args(["-c", &script]).exec().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::KeyInfo;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn choose_keeps_default_and_picks_closest() {
        let l = ids(&["auto", "claude-sonnet-5-5", "claude-opus-5-5"]);
        assert_eq!(
            choose("claude-opus-5-5", "claude-", &l).as_deref(),
            Some("claude-opus-5-5")
        );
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
        assert_eq!(choose("gpt-6.2-sol", "gpt-", &l).as_deref(), Some("gpt-6"));
        assert_eq!(choose("gpt-6.2-sol", "gpt-", &ids(&["auto"])), None);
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
        assert!(!dest.exists());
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
    fn claude_and_codex_shims() {
        let m = Models {
            claude: Some("claude-x".into()),
            claude_haiku: Some("claude-h".into()),
            codex: Some("gpt-x".into()),
            pi: None,
            fetched: true,
        };
        let c = shim_command(
            "claude",
            Path::new("/bin/claude"),
            Path::new("/d"),
            "tk",
            &m,
        );
        let envs: Vec<_> = c
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(envs.contains(&("ANTHROPIC_API_KEY".into(), None)));
        assert!(envs.contains(&("ANTHROPIC_AUTH_TOKEN".into(), Some("tk".into()))));
        assert!(envs.contains(&("ANTHROPIC_MODEL".into(), Some("claude-x".into()))));
        assert!(envs.contains(&(
            "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
            Some("claude-h".into())
        )));

        let cx = shim_command("codex", Path::new("/bin/codex"), Path::new("/d"), "", &m);
        assert_eq!(cx.get_envs().count(), 0);
        let args: Vec<_> = cx
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[1], "model_provider=\"lolipop\"");
        assert!(args[3].contains("args=[\"--dir\",\"/d\",\"token\"]"));
        assert_eq!(args[5], "model=\"gpt-x\"");
    }

    #[test]
    fn pi_files_and_apply_models_isolated() {
        let dir = store::tests::tmpdir("pi");
        let read = |f: &str| -> serde_json::Value {
            serde_json::from_slice(&fs::read(dir.join("pi").join(f)).unwrap()).unwrap()
        };
        write_pi(&dir, &ids(&["a", "claude-a", "claude-b"]), Some("claude-a")).unwrap();
        assert_eq!(read("settings.json")["defaultModel"], "claude-a");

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
        assert!(
            apply_models(
                &dir,
                &Models {
                    codex: Some("gpt\ninjected".into()),
                    ..Models::default()
                }
            )
            .is_err()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn herdr_config_keeps_herdr_settings_and_adds_panels() {
        let first = herdr_config("", "/x/shell", "/x/me", "/x/dir").unwrap();
        assert!(first.contains("width = \"90%\""));
        assert!(first.contains("height = \"85%\""));
        assert!(first.contains("manifest_check = false"));
        let herdr = format!("{first}\n[theme]\nname = \"catppuccin\"\n");
        let next = herdr_config(&herdr, "/y/shell", "/y/me", "/y/dir").unwrap();
        assert!(next.contains("name = \"catppuccin\""));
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
        };
        assert_eq!(
            format_status_line(Some(&ok), "dev-key", true),
            "dev-key │ 残 ¥3,750"
        );
        assert_eq!(
            format_status_line(Some(&ok), "dev-key", false),
            "dev-key │ ¥3,750 left"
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
    fn quoting_roundtrips_via_toml_edit() {
        assert_eq!(sq("a'b"), r"'a'\''b'");
        let lit = toml_str("a\"b\\c\nd");
        let doc: toml_edit::DocumentMut = format!("x = {lit}\n").parse().unwrap();
        assert_eq!(doc["x"].as_str(), Some("a\"b\\c\nd"));
    }
}
