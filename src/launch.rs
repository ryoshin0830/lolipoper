//! Starting herdr, right-side panels, status-line, shell wrapper, and CLI shims.

use crate::gateway::{self, BudgetState, ExpiryState};
use crate::store::{self, Models, State, StatusCache};
use crate::tui::{truncate_width, yen};
use crate::{Result, SecretString, is_ja, t};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Pinned herdr release. Updating it is a PR that changes the version and digests.
pub const HERDR_VERSION: &str = "0.9.5";
const MAX_HERDR_BYTES: u64 = 200 * 1024 * 1024;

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
const CLAUDE_MODEL_VARS: [&str; 5] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
];

pub const CLIS: [&str; 4] = ["claude", "codex", "pi", "dsh"];
const PANEL_SIDEBAR_LABEL: &str = "lolipoper";
/// Legacy v1 pane labels kept solely so upgrading from v1 replaces old panes cleanly.
const LEGACY_PANEL_LABELS: [&str; 2] = ["Gateway", "Models"];

/// Minimum herdr pane-area width (excluding the ~26-col sidebar) to auto-open right pane (~114+ outer cols).
const AUTO_PANEL_MIN_AREA_WIDTH: u64 = 88;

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

pub fn pick_models(ids: &[String]) -> Models {
    let active = choose(CLAUDE_DEFAULT, "claude-", ids).or_else(|| ids.first().cloned());
    Models {
        active,
        provider: None,
        fetched: !ids.is_empty(),
    }
}

/// Also true with a provider in front (`vertex/anthropic/claude-opus-5-5`).
pub fn is_claude_model(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.starts_with("claude-") || lower.split('/').any(|s| s == "anthropic")
}

/// Model IDs to list for pi and dsh: the gateway's, plus the routed active ID right after
/// its model (a pinned provider makes an ID the gateway does not list).
fn harness_ids(ids: &[String], m: &Models) -> Vec<String> {
    let mut out: Vec<String> = ids
        .iter()
        .filter(|id| gateway::is_valid_model_id(id))
        .cloned()
        .collect();
    if let Some(r) = m.routed().filter(|r| gateway::is_valid_model_id(r))
        && !out.contains(&r)
        && let Some(at) = m
            .active
            .as_deref()
            .and_then(|a| out.iter().position(|i| i == a))
    {
        out.insert(at + 1, r);
    }
    out
}

/// True for IDs lolipoper routed itself. ponytail: gateway IDs have at most one `/`
/// (`vendor/model`), so a second one is a provider prefix; read the list from
/// `models-cache.json` instead if the gateway ever lists deeper IDs.
fn is_routed(id: &str) -> bool {
    id.matches('/').count() >= 2
}

fn hash_stream(
    mut reader: impl Read,
    mut sink: Option<&mut fs::File>,
    max_bytes: Option<u64>,
) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if let Some(limit) = max_bytes {
            total = total.saturating_add(n as u64);
            if total > limit {
                return Err("downloaded file exceeded 200 MiB size limit".into());
            }
        }
        hasher.update(&buf[..n]);
        if let Some(f) = sink.as_deref_mut() {
            f.write_all(&buf[..n])?;
        }
    }
    Ok(crate::hex_encode(&hasher.finalize()))
}

fn sha256_file(path: &Path) -> Result<String> {
    hash_stream(fs::File::open(path)?, None, None)
}

/// Streams a download directly to a `0700` temp file while computing SHA-256, enforcing
/// HTTPS in non-test builds, OS CA verification, timeouts, and retries (S-11, P0-4, P1-1).
fn fetch_verified(url: &str, sha: &str, dest: &Path) -> Result<()> {
    let manual = || {
        format!(
            "{}: {} (SHA-256: {sha})",
            t("手動配置先", "Manual placement"),
            dest.display()
        )
    };
    let b = ureq::Agent::config_builder()
        .tls_config(gateway::platform_tls())
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_body(Some(Duration::from_secs(60)))
        .timeout_global(Some(Duration::from_secs(120)))
        .http_status_as_error(false);
    #[cfg(not(test))]
    let b = b.https_only(true);
    let agent: ureq::Agent = b.build().into();

    let mut last_err: Option<String> = None;
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1 << (attempt - 1)));
        }
        let resp = match agent
            .get(url)
            .header(
                "User-Agent",
                concat!("lolipoper/", env!("CARGO_PKG_VERSION")),
            )
            .call()
        {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(e.to_string());
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 403 || status == 429 {
            return Err(format!(
                "{} (HTTP {status}).\n{}",
                t(
                    "GitHub からの herdr 取得が制限されました。時間をおくか HTTPS_PROXY を確認してください",
                    "herdr download from GitHub was blocked/rate-limited. Retry later or check HTTPS_PROXY"
                ),
                manual()
            )
            .into());
        }
        if (500..=599).contains(&status) {
            last_err = Some(format!("HTTP {status}"));
            continue;
        }
        if !(200..=299).contains(&status) {
            return Err(format!("failed to download {url} (HTTP {status}); {}", manual()).into());
        }

        let res = store::atomic_write_with(dest, 0o700, |f| {
            let got = hash_stream(
                resp.into_body().into_reader(),
                Some(f),
                Some(MAX_HERDR_BYTES),
            )?;
            if got != sha {
                return Err(format!("digest mismatch for {url}: expected {sha}, got {got}").into());
            }
            Ok(())
        });
        match res {
            Ok(()) => return Ok(()),
            Err(e) if e.to_string().starts_with("digest mismatch") => return Err(e),
            Err(e) => last_err = Some(e.to_string()),
        }
    }
    Err(format!(
        "failed to download {url}: {}. {}",
        last_err.unwrap_or_else(|| "unknown error".into()),
        manual()
    )
    .into())
}

fn herdr_bin_path(dir: &Path) -> PathBuf {
    dir.join("herdr").join(HERDR_VERSION).join("herdr")
}

fn has_verified_herdr(dir: &Path) -> bool {
    let Some((_, sha)) = herdr_asset(std::env::consts::OS, std::env::consts::ARCH) else {
        return false;
    };
    sha256_file(&herdr_bin_path(dir)).is_ok_and(|got| got == sha)
}

fn ensure_herdr(dir: &Path) -> Result<PathBuf> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let (asset, sha) = herdr_asset(os, arch).ok_or(format!("unsupported platform: {os}/{arch}"))?;
    let bin = herdr_bin_path(dir);
    if has_verified_herdr(dir) {
        let _ = fs::set_permissions(&bin, fs::Permissions::from_mode(0o700));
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

fn is_executable_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Resolves a valid, executable user shell, falling back if `$SHELL` is missing or broken (P1-8).
fn resolve_user_shell(dir: &Path, env_shell: Option<&str>) -> String {
    if let Some(s) = env_shell.filter(|s| {
        !s.is_empty() && !s.starts_with(&*dir.to_string_lossy()) && is_executable_file(Path::new(s))
    }) {
        return s.to_string();
    }
    for candidate in ["/bin/zsh", "/bin/bash", "/usr/bin/bash", "/bin/sh"] {
        if is_executable_file(Path::new(candidate)) {
            return candidate.to_string();
        }
    }
    "/bin/sh".to_string()
}

/// Returns true when running inside an active lolipoper herdr session.
pub fn is_nested() -> bool {
    std::env::var_os("LOLIPOPER_ACTIVE").is_some()
        || std::env::var("HERDR_SESSION").is_ok_and(|s| s == "lolipoper")
}

/// Refuses nested `lolipoper` invocations from inside a lolipoper herdr pane (P0-6).
pub fn check_not_nested() -> Result<()> {
    if is_nested() {
        return Err(t(
            "既に lolipoper セッションの中にいます。使い方: Ctrl+B ? / 右パネル復元: Ctrl+B i / モデル切替: Ctrl+B m / 完全終了: Ctrl+B q",
            "Already inside a lolipoper session. Guide: Ctrl+B ? / Restore panel: Ctrl+B i / Models: Ctrl+B m / Quit: Ctrl+B q",
        )
        .into());
    }
    Ok(())
}

/// Writes shell rc files (once, during `prepare`) and returns the `exec ...` lines for `bin/shell`.
fn write_shell_rc_and_exec(dir: &Path, user_shell: &str) -> Result<String> {
    let shims = dir.join("shims");
    let shims_s = shims.to_string_lossy().to_string();
    let us_q = sq(user_shell);
    match Path::new(user_shell).file_name().and_then(|n| n.to_str()) {
        Some("zsh") => {
            let zdir = dir.join("zsh");
            store::ensure_private_dir(&zdir)?;
            for f in ZSH_FILES {
                store::atomic_write(&zdir.join(f), zsh_file(f, &shims_s).as_bytes(), 0o600)?;
            }
            // Track whether ZDOTDIR was originally set so `.zlogin` can restore or unset it (S-09).
            Ok(format!(
                "if [ \"${{ZDOTDIR+x}}\" = x ]; then\n\
                   LOLIPOPER_USER_ZDOTDIR=\"$ZDOTDIR\"; LOLIPOPER_HAD_ZDOTDIR=1\n\
                   export LOLIPOPER_USER_ZDOTDIR LOLIPOPER_HAD_ZDOTDIR\n\
                 else\n\
                   LOLIPOPER_USER_ZDOTDIR=\"$HOME\"; unset LOLIPOPER_HAD_ZDOTDIR\n\
                   export LOLIPOPER_USER_ZDOTDIR\n\
                 fi\n\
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
            // Keep shims first across dynamic PATH changes (mise/direnv/fnm) and deduplicate (S-10, P0-1).
            let init = format!(
                "function _lp_keep_shims --on-variable PATH --on-event fish_prompt; \
                   if test (count $PATH) -eq 0 -o \"$PATH[1]\" != '{q}'; \
                     set -l _lp_r; \
                     for _lp_d in $PATH; \
                       if test \"$_lp_d\" != '{q}'; set -a _lp_r \"$_lp_d\"; end; \
                     end; \
                     set -gx PATH '{q}' $_lp_r; \
                   end; \
                 end; \
                 _lp_keep_shims"
            );
            Ok(format!("exec {us_q} -l -i -C {}\n", sq(&init)))
        }
        other => {
            // `elvish` rejects `-l` (P1-8).
            let login = if other == Some("elvish") { "" } else { " -l" };
            Ok(format!(
                "PATH={}:\"$PATH\"; export PATH\nexec {us_q}{login}\n",
                sq(&shims_s)
            ))
        }
    }
}

/// Ensures an existing `pi/models.json` always points at the current `gateway::base_url()`,
/// preventing stale debug URLs from persisting into release launches (S-12).
fn ensure_pi_base_url(dir: &Path) {
    let path = dir.join("pi").join("models.json");
    let Some(mut v) = store::read_json::<serde_json::Value>(&path) else {
        return;
    };
    let want = format!("{}/v1", gateway::base_url());
    let cur = v
        .pointer("/providers/lolipop/baseUrl")
        .and_then(|s| s.as_str());
    if cur != Some(want.as_str())
        && let Some(prov) = v
            .pointer_mut("/providers/lolipop")
            .and_then(|p| p.as_object_mut())
    {
        prov.insert("baseUrl".into(), serde_json::Value::String(want));
        let _ = store::write_json(&path, &v);
    }
}

/// Writes stable copy of this binary, shims, shell rc + `bin/shell` (direct `exec`), and herdr config.
fn prepare(dir: &Path, user_shell: &str) -> Result<()> {
    store::harden_dir_tree(dir)?;
    let bin = dir.join("bin");
    let shims = dir.join("shims");
    let me_bytes = fs::read(std::env::current_exe()?)?;
    let me_rev = crate::hex_encode(&Sha256::digest(&me_bytes))[..12].to_string();
    let me_path = bin.join("lolipoper");
    store::atomic_write(&me_path, &me_bytes, 0o700)?;
    let me = sq(&me_path.to_string_lossy());
    let dir_q = sq(&dir.to_string_lossy());
    for cli in CLIS {
        store::atomic_write(
            &shims.join(cli),
            format!("#!/bin/sh\nexec {me} --dir {dir_q} shim {cli} \"$@\"\n").as_bytes(),
            0o700,
        )?;
    }
    {
        let _lock = ModelsLock::wait(dir)?;
        ensure_pi_base_url(dir);
        let _ = sync_dsh(dir, None);
    }
    let exec_shell = write_shell_rc_and_exec(dir, user_shell)?;
    let shell = bin.join("shell");
    let shims_q = sq(&shims.to_string_lossy());
    let us_q = sq(user_shell);
    let shell_script = format!(
        "#!/bin/sh\n\
         {restore}\
         if [ -n \"$LOLIPOPER_PANE\" ]; then\n\
           _lp_pane=\"$LOLIPOPER_PANE\"\n\
           unset LOLIPOPER_PANE\n\
           exec {me} --dir {dir_q} panel \"$_lp_pane\" --rev={me_rev}\n\
         fi\n\
         SHELL={us_q}; export SHELL\n\
         LOLIPOPER_ACTIVE=1; export LOLIPOPER_ACTIVE\n\
         if [ \"$#\" -gt 0 ]; then\n\
           PATH={shims_q}:\"$PATH\"; export PATH\n\
           exec {us_q} \"$@\"\n\
         fi\n\
         {exec_shell}",
        restore = restore_env(|k| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())),
    );
    store::atomic_write(&shell, shell_script.as_bytes(), 0o700)?;
    let config = dir.join("herdr").join("config.toml");
    let old = fs::read_to_string(&config).unwrap_or_default();
    if !old.is_empty() && old.parse::<toml_edit::DocumentMut>().is_err() {
        let bak = dir
            .join("herdr")
            .join(format!("config.toml.corrupt.{}.bak", store::now_unix()));
        let _ = store::atomic_write(&bak, old.as_bytes(), 0o600);
    }
    let new_cfg = herdr_config(
        &old,
        &shell.to_string_lossy(),
        &me_path.to_string_lossy(),
        &dir.to_string_lossy(),
    )?;
    store::atomic_write(&config, new_cfg.as_bytes(), 0o600)?;
    install_sidebar_plugin(dir, &me_path)?;
    Ok(())
}

/// Writes lolipoper's isolated herdr plugin and links it into lolipoper's own herdr config
/// directory. Its startup and tab/workspace-created hooks call `ensure-panel`, so every tab
/// and workspace keeps the right-side sidebar without polling or modifying herdr.
fn install_sidebar_plugin(dir: &Path, me_path: &Path) -> Result<()> {
    let plugin_dir = dir.join("herdr").join("lolipoper-plugin");
    store::ensure_private_dir(&plugin_dir)?;
    let manifest = sidebar_plugin_manifest(&me_path.to_string_lossy(), &dir.to_string_lossy());
    store::atomic_write(
        &plugin_dir.join("herdr-plugin.toml"),
        manifest.as_bytes(),
        0o600,
    )?;
    if has_verified_herdr(dir) {
        let _ = herdr_ok(dir, &["plugin", "link", &plugin_dir.to_string_lossy()]);
    }
    Ok(())
}

fn sidebar_plugin_manifest(me: &str, dir: &str) -> String {
    let command = format!(
        "[{}, \"--dir\", {}, \"ensure-panel\"]",
        toml_str(me),
        toml_str(dir)
    );
    format!(
        "id = \"lolipoper.sidebar\"\n\
         name = \"lolipoper sidebar\"\n\
         version = \"0.1.0\"\n\
         min_herdr_version = {}\n\
         description = \"Keep the lolipoper sidebar in every tab and workspace\"\n\
         platforms = [\"linux\", \"macos\"]\n\n\
         [[events]]\n\
         on = \"tab.created\"\n\
         command = {}\n\n\
         [[events]]\n\
         on = \"workspace.created\"\n\
         command = {}\n\n\
         [[startup]]\n\
         command = {}\n",
        toml_str(HERDR_VERSION),
        command,
        command,
        command
    )
}

/// Environment variables overridden only for the herdr process and restored inside panes (S-19).
const HERDR_ENV: [&str; 3] = ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "HERDR_CONFIG_PATH"];

fn restore_env(user: impl Fn(&str) -> Option<String>) -> String {
    HERDR_ENV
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
    let terminal = doc
        .entry("terminal")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .ok_or("invalid [terminal] table in herdr config")?;
    terminal["default_shell"] = toml_edit::value(shell);
    // Default new panes/tabs/workspaces to `~`, while preserving explicit user edits (e.g. "follow").
    terminal
        .entry("new_cwd")
        .or_insert(toml_edit::value("home"));
    let update = doc
        .entry("update")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .ok_or("invalid [update] table in herdr config")?;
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

    let popup_cmd = |key: &str, sub: &str, width: &str, height: &str| {
        let mut t = toml_edit::Table::new();
        t["key"] = toml_edit::value(key);
        t["type"] = toml_edit::value("popup");
        t["command"] = toml_edit::value(format!("{base_cmd} {sub}"));
        t["width"] = toml_edit::value(width);
        t["height"] = toml_edit::value(height);
        t
    };

    let m_cmd = popup_cmd("prefix+m", "panel models --popup", "90%", "85%");
    let g_cmd = popup_cmd("prefix+?", "panel guide --popup", "90%", "85%");
    let q_cmd = popup_cmd("prefix+q", "panel quit --popup", "76%", "60%");

    let mut i_cmd = toml_edit::Table::new();
    i_cmd["key"] = toml_edit::value("prefix+i");
    i_cmd["type"] = toml_edit::value("shell");
    i_cmd["command"] = toml_edit::value(format!("{base_cmd} toggle-panel"));

    let keys = doc
        .entry("keys")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .ok_or("invalid [keys] table in herdr config")?;
    // Preserve non-conflicting user overrides; only migrate unset or colliding defaults (Sec Rec #3).
    if keys
        .get("detach")
        .and_then(|v| v.as_str())
        .is_none_or(|v| v == "prefix+q")
    {
        keys["detach"] = toml_edit::value("prefix+d");
    }
    if keys
        .get("help")
        .and_then(|v| v.as_str())
        .is_none_or(|v| v == "prefix+?")
    {
        keys["help"] = toml_edit::value("prefix+shift+h");
    }
    upsert_aot(
        keys,
        "command",
        |t| {
            t.get("key")
                .and_then(|v| v.as_str())
                .is_some_and(|k| matches!(k, "prefix+m" | "prefix+i" | "prefix+?" | "prefix+q"))
        },
        vec![m_cmd, i_cmd, g_cmd, q_cmd],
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

/// Writes `pi/models.json` (with `maxTokens: 8192`, P1-7) and ensures `pi/settings.json`
/// has a valid default model.
fn write_pi(dir: &Path, ids: &[String], m: &Models) -> Result<()> {
    let ids = harness_ids(ids, m);
    write_pi_models(dir, &ids)?;
    if let Some(d) = m
        .routed()
        .filter(|d| gateway::is_valid_model_id(d))
        .or(ids.first().cloned())
    {
        write_pi_default(dir, &d, Some(&ids))?;
    }
    Ok(())
}

/// The gateway model IDs in `pi/models.json` (`None` if there is none yet).
fn pi_model_ids(dir: &Path) -> Option<Vec<String>> {
    let v = store::read_json::<serde_json::Value>(&dir.join("pi").join("models.json"))?;
    let ids = v
        .pointer("/providers/lolipop/models")?
        .as_array()?
        .iter()
        .filter_map(|m| m["id"].as_str())
        .filter(|id| !is_routed(id))
        .map(String::from)
        .collect();
    Some(ids)
}

fn write_pi_models(dir: &Path, ids: &[String]) -> Result<()> {
    let pi = dir.join("pi");
    let me = dir.join("bin").join("lolipoper");
    let models: Vec<_> = ids
        .iter()
        .map(|id| serde_json::json!({ "id": id, "maxTokens": 8192 }))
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
    store::write_json(&pi.join("models.json"), &json)
}

/// lolipoper's dsh patch, passed by the shim as a `--patch` overlay. dsh never writes
/// overlays (its web settings write the profile or `$DSH_HOME/cordis.patch.yml`, as YAML),
/// and overlays outrank both, so this file stays lolipoper's own JSON (valid YAML).
fn dsh_patch_path(dir: &Path) -> PathBuf {
    dir.join("dsh").join("lolipoper.patch.yml")
}

/// Writes the dsh patch: every gateway model and the active one as the default. An active
/// model the gateway stopped listing stays the default: dsh then says it has no such model,
/// where another default would answer with a model nobody picked.
fn write_dsh(dir: &Path, ids: &[String], m: &Models) -> Result<()> {
    let ids = harness_ids(ids, m);
    let default = m.routed();
    let models: Vec<_> = ids
        .iter()
        .map(|id| serde_json::json!({ "id": id, "maxTokens": 8192 }))
        .collect();
    let mut patch = vec![
        serde_json::json!({ "id": "llm-pi-ai", "config": { "providers": { "lolipop": {
            "displayName": "Lolipop! AI Gateway",
            "apiKeyEnv": "LOLIPOP_API_KEY",
            "api": "openai-completions",
            "baseURL": format!("{}/v1", gateway::base_url()),
            "compat": { "maxTokensField": "max_tokens", "supportsStore": false },
            "models": models,
        }}}}),
    ];
    if let Some(m) = default.as_deref().or(ids.first().map(|s| s.as_str())) {
        patch.push(serde_json::json!({ "id": "agent-default-model",
            "config": { "provider": "lolipop", "model": m } }));
    }
    store::write_json(&dsh_patch_path(dir), &patch)
}

/// Held while the model files are written, so a model pick and a list refresh in another
/// process never land out of order. Dropping it releases it, as does the process ending.
pub struct ModelsLock(#[allow(dead_code)] fs::File);

impl ModelsLock {
    pub fn wait(dir: &Path) -> Result<Self> {
        let lock = store::open_lock(dir, "dsh.lock")?;
        lock.lock()?;
        Ok(Self(lock))
    }

    /// For the panels, whose keys and drawing must not stop: `None` while another holds it.
    pub fn try_get(dir: &Path) -> Option<Result<Self>> {
        let lock = match store::open_lock(dir, "dsh.lock") {
            Ok(lock) => lock,
            Err(e) => return Some(Err(e)),
        };
        match lock.try_lock() {
            Ok(()) => Some(Ok(Self(lock))),
            Err(fs::TryLockError::WouldBlock) => None,
            Err(fs::TryLockError::Error(e)) => Some(Err(e.into())),
        }
    }
}

/// One fetch of the lists: with which key, and when it began.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fetch {
    pub key_id: String,
    began_ns: u64,
}

impl Fetch {
    pub fn begin(key_id: &str) -> Self {
        Self {
            key_id: key_id.into(),
            began_ns: now_ns(),
        }
    }

    /// False once another key was picked. The key in use is read under the caller's lock.
    fn has_current_key(&self, dir: &Path) -> Result<bool> {
        Ok(State::load(dir)?.last.as_deref() == Some(self.key_id.as_str()))
    }
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

pub const LIST_FILE: &str = "model-list.json";
/// The same list as 0.6.1 reads it, model IDs and those that take `verbosity`: still written,
/// so that going back to it works offline, but only read here until `LIST_FILE` exists.
const OLD_LIST_FILES: [&str; 2] = ["models-cache.json", "verbosity-models.json"];

/// `model-list.json`: the last saved list with the fetch it came from, in one file so that
/// nobody reads one without the other.
#[derive(Default, Serialize, Deserialize)]
struct SavedList {
    /// `None`: written by 0.6.1 or older, so nobody knows with which key.
    fetch: Option<Fetch>,
    list: gateway::ModelList,
}

impl SavedList {
    fn load(dir: &Path) -> Self {
        let path = dir.join(LIST_FILE);
        if path.exists() {
            return store::read_json(&path).unwrap_or_default();
        }
        let [ids, verbosity] =
            OLD_LIST_FILES.map(|f| store::read_json(&dir.join(f)).unwrap_or_default());
        Self {
            fetch: None,
            list: gateway::ModelList { ids, verbosity },
        }
    }
}

/// The saved model list, empty if it was fetched with a key other than `key_id`. (The
/// provider catalog is the same for every key.)
pub fn saved_list(dir: &Path, key_id: &str) -> Vec<String> {
    let saved = SavedList::load(dir);
    if saved.fetch.is_some_and(|f| f.key_id != key_id) {
        return Vec::new();
    }
    saved.list.ids
}

/// Makes `id` the key in use, never in the middle of a save. A list that does not say which
/// key it is from cannot be taken for the new key's, so it is not used any more.
pub fn switch_key(dir: &Path, state: &mut State, id: &str) -> Result<()> {
    let _lock = ModelsLock::wait(dir)?;
    let mut saved = SavedList::load(dir);
    if state.last.as_deref() != Some(id) && saved.fetch.is_none() {
        saved.list.ids.clear();
        store::write_json(&dir.join(LIST_FILE), &saved)?;
    }
    state.last = Some(id.into());
    state.save(dir)
}

/// What became of a fetched list, catalog or access.
#[derive(Debug, PartialEq)]
pub enum Saved {
    /// Written. For a catalog or access: the pinned provider it rules out, now back to auto.
    Yes(Option<String>),
    /// A newer list is already there; nothing was written.
    Newer,
    /// The key was switched during the fetch; nothing was written.
    OtherKey,
}

/// Writes the dsh patch for the saved active model (`models-state.json`), with `ids` or,
/// when `None`, the model list already in the patch (no patch yet: no-op; unreadable: error).
/// The caller holds the lock.
fn sync_dsh(dir: &Path, ids: Option<&[String]>) -> Result<()> {
    let ids = match ids {
        Some(ids) => ids.to_vec(),
        None => match dsh_patch_ids(dir)? {
            Some(ids) => ids,
            None => return Ok(()),
        },
    };
    write_dsh(dir, &ids, &store::load_models(dir))
}

/// The model list in the dsh patch: `None` if there is no patch yet, an error if unreadable.
fn dsh_patch_ids(dir: &Path) -> Result<Option<Vec<String>>> {
    let path = dsh_patch_path(dir);
    if !path.exists() {
        return Ok(None);
    }
    let ids = store::read_json::<serde_json::Value>(&path)
        .as_ref()
        .and_then(|v| v.pointer("/0/config/providers/lolipop/models"))
        .and_then(|m| m.as_array())
        .ok_or_else(|| format!("unreadable dsh patch: {}", path.display()))?
        .iter()
        .filter_map(|m| m["id"].as_str())
        .filter(|id| !is_routed(id))
        .map(String::from)
        .collect();
    Ok(Some(ids))
}

/// Applies the single active model strictly inside `~/.config/lolipoper/`
/// (`models-state.json`, `pi/settings.json`, `dsh/lolipoper.patch.yml`).
/// Never touches `~/.claude`, `~/.codex`, `~/.pi`, `~/.dsh`, or `state.json`.
pub fn apply_models(_: &ModelsLock, dir: &Path, models: &Models) -> Result<()> {
    if let Some(id) = models.routed()
        && !gateway::is_valid_model_id(&id)
    {
        return Err(format!("invalid model id: {id}").into());
    }
    // Fail before saving anything, so a pick is never applied to only some harnesses.
    dsh_patch_ids(dir)?;
    all_or_nothing(dir, &PICK_FILES, || write_models(dir, models))
}

/// A model picked in a panel, with the key and the choice it was picked over.
#[derive(Default)]
pub struct Pick {
    pub models: Models,
    over: (String, Models),
}

impl Pick {
    /// `key_id` is the key whose list was on screen, which may lag behind the one in use.
    pub fn new(dir: &Path, key_id: &str, models: Models) -> Self {
        let over = (key_id.into(), store::load_models(dir));
        Self { models, over }
    }

    /// False, and nothing is written, if the key or the choice changed since the pick (it may
    /// have waited for the lock), or another panel has learnt that the key may not use it.
    pub fn apply(&self, lock: &ModelsLock, dir: &Path) -> Result<bool> {
        let key_id = State::load(dir)?.last.unwrap_or_default();
        let denied = self.is_denied(&Access::load(dir, &key_id));
        if denied || (key_id, store::load_models(dir)) != self.over {
            return Ok(false);
        }
        apply_models(lock, dir, &self.models).map(|()| true)
    }

    pub fn is_denied(&self, access: &Access) -> bool {
        let m = &self.models;
        matches!((&m.active, &m.provider), (Some(id), Some(p)) if access.denies(id, p))
    }
}

/// Saves a fetched model list for the panels and hands it to pi and dsh, with the active
/// model as saved right now (a pick made during the fetch wins).
pub fn save_model_list(
    _: &ModelsLock,
    dir: &Path,
    fetch: &Fetch,
    list: &gateway::ModelList,
) -> Result<Saved> {
    save_list(dir, fetch, list, |m| m)
}

/// `active` turns the saved choice into the one to save along with the list.
fn save_list(
    dir: &Path,
    fetch: &Fetch,
    list: &gateway::ModelList,
    active: impl FnOnce(Models) -> Models,
) -> Result<Saved> {
    if !fetch.has_current_key(dir)? {
        return Ok(Saved::OtherKey);
    }
    // A record from the future means the clock was set back; it says nothing about order.
    if SavedList::load(dir).fetch.is_some_and(|f| {
        f.key_id == fetch.key_id && f.began_ns > fetch.began_ns && f.began_ns <= now_ns()
    }) {
        return Ok(Saved::Newer);
    }
    let files = [&PICK_FILES[..], &OLD_LIST_FILES, &[LIST_FILE]].concat();
    all_or_nothing(dir, &files, || {
        let saved = store::load_models(dir);
        let models = active(saved.clone());
        if models != saved {
            store::save_models(dir, &models)?;
        }
        write_pi(dir, &list.ids, &models)?;
        sync_dsh(dir, Some(&list.ids))?;
        for (f, ids) in OLD_LIST_FILES.iter().zip([&list.ids, &list.verbosity]) {
            store::write_json(&dir.join(f), ids)?;
        }
        let saved = SavedList {
            fetch: Some(fetch.clone()),
            list: list.clone(),
        };
        store::write_json(&dir.join(LIST_FILE), &saved)
    })?;
    Ok(Saved::Yes(None))
}

/// Saves the provider catalog that came with `fetch`'s model list, and only with that one: if
/// the list was not saved, or a newer one was since, the catalog is dropped too. A pinned
/// provider that no longer serves the model goes back to auto, judged on the pair saved now; if
/// that cannot be saved, the pin stays until the next catalog. `None` (the catalog could not be fetched) writes nothing.
pub fn save_providers(
    lock: &ModelsLock,
    dir: &Path,
    fetch: &Fetch,
    providers: Option<&gateway::Providers>,
) -> Result<Saved> {
    if !fetch.has_current_key(dir)? {
        return Ok(Saved::OtherKey);
    }
    let last = SavedList::load(dir);
    if last.fetch.as_ref() != Some(fetch) {
        return Ok(Saved::Newer);
    }
    let Some(providers) = providers else {
        return Ok(Saved::Yes(None));
    };
    store::save_providers_cache(dir, providers)?;
    unpin_if(lock, dir, &last.list.ids, |id, p| {
        !gateway::providers_for(providers, id).contains(p)
    })
}

/// Back to auto when `gone` says so of the model and provider saved now. A model that is not
/// in `ids` any more keeps its pair: the user is asked to pick again.
fn unpin_if(
    lock: &ModelsLock,
    dir: &Path,
    ids: &[String],
    gone: impl FnOnce(&str, &String) -> bool,
) -> Result<Saved> {
    let saved = store::load_models(dir);
    let (Some(id), Some(p)) = (&saved.active, &saved.provider) else {
        return Ok(Saved::Yes(None));
    };
    if !ids.contains(id) || !gone(id, p) {
        return Ok(Saved::Yes(None));
    }
    let auto = Models {
        provider: None,
        ..saved.clone()
    };
    apply_models(lock, dir, &auto)?;
    Ok(Saved::Yes(saved.provider))
}

pub const ACCESS_FILE: &str = "provider-access.json";
/// Older than this, saved access is still shown but checked again at once.
const ACCESS_FRESH_NS: u64 = 900 * 1_000_000_000;

/// `provider-access.json`: the providers one key may not use, by model. Only what the gateway
/// was asked about and denied is here; anything else is not known to be unavailable.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Access {
    fetch: Option<Fetch>,
    denied: gateway::Providers,
}

impl Access {
    pub fn new(fetch: Fetch, denied: gateway::Providers) -> Self {
        Self {
            fetch: Some(fetch),
            denied,
        }
    }

    /// What was saved for `key_id`; nothing is known from another key's.
    pub fn load(dir: &Path, key_id: &str) -> Self {
        store::read_json::<Self>(&dir.join(ACCESS_FILE))
            .filter(|a| a.fetch.as_ref().is_some_and(|f| f.key_id == key_id))
            .unwrap_or_default()
    }

    pub fn is_fresh(&self) -> bool {
        self.fetch.as_ref().is_some_and(|f| {
            now_ns()
                .checked_sub(f.began_ns)
                .is_some_and(|age| age < ACCESS_FRESH_NS)
        })
    }

    pub fn denies(&self, id: &str, provider: &str) -> bool {
        self.denied
            .get(id)
            .is_some_and(|ps| ps.iter().any(|p| p == provider))
    }
}

/// Saves what `access` denies, unless the key was switched or a fetch that began later was
/// saved. A pinned provider it denies goes back to auto first: if that fails, nothing is saved.
/// A fetch that failed saves an empty one, so that no panel goes on showing old marks.
pub fn save_access(lock: &ModelsLock, dir: &Path, access: &Access) -> Result<Saved> {
    let Some(fetch) = &access.fetch else {
        return Ok(Saved::Newer);
    };
    if !fetch.has_current_key(dir)? {
        return Ok(Saved::OtherKey);
    }
    let last = Access::load(dir, &fetch.key_id).fetch;
    if last.is_some_and(|f| f.began_ns > fetch.began_ns && f.began_ns <= now_ns()) {
        return Ok(Saved::Newer);
    }
    let ids = SavedList::load(dir).list.ids;
    let saved = unpin_if(lock, dir, &ids, |id, p| access.denies(id, p))?;
    store::write_json(&dir.join(ACCESS_FILE), access)?;
    Ok(saved)
}

/// The files a model pick writes.
const PICK_FILES: [&str; 4] = [
    "models-state.json",
    "pi/models.json",
    "pi/settings.json",
    "dsh/lolipoper.patch.yml",
];

/// Runs `write`, which may write only `files`; if it fails halfway they are put back, so no
/// harness moves on alone. A file that is there but cannot be read could not be put back, so
/// nothing is written then. The caller holds the lock.
fn all_or_nothing(dir: &Path, files: &[&str], write: impl FnOnce() -> Result<()>) -> Result<()> {
    let read = |f: &Path| match fs::read(f) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", f.display())),
    };
    let mut before = Vec::new();
    for f in files {
        let f = dir.join(f);
        before.push((read(&f)?, f));
    }
    let Err(err) = write() else {
        return Ok(());
    };
    let mut lost = String::new();
    for (old, f) in before {
        if read(&f).is_ok_and(|now| now == old) {
            continue;
        }
        let back = match old {
            Some(b) => store::atomic_write(&f, &b, 0o600),
            None => fs::remove_file(&f).map_err(Into::into),
        };
        if let Err(e) = back {
            lost += &format!("; could not restore {}: {e}", f.display());
        }
    }
    Err(format!("{err}{lost}").into())
}

fn write_models(dir: &Path, models: &Models) -> Result<()> {
    store::save_models(dir, models)?;
    if let Some(id) = models.routed() {
        if let Some(ids) = pi_model_ids(dir) {
            write_pi_models(dir, &harness_ids(&ids, models))?;
        }
        write_pi_default(dir, &id, None)?;
        sync_dsh(dir, None)?;
    }
    Ok(())
}

/// Fetches the model list for a launch. The model in use is kept while it is still served;
/// otherwise one is picked and saved together with the list, or, on an error, not at all.
pub fn prepare_models(dir: &Path, key_id: &str) -> Result<()> {
    let key = store::get_secret_gateway(dir, key_id)?;
    let fetch = Fetch::begin(key_id);
    let list = gateway::models(&gateway::base_url(), &key)?;
    let _lock = ModelsLock::wait(dir)?;
    save_list(dir, &fetch, &list, |prev| launch_pick(prev, &list.ids)).map(|_| ())
}

fn launch_pick(prev: Models, ids: &[String]) -> Models {
    let kept = prev
        .active
        .filter(|m| gateway::is_valid_model_id(m) && ids.contains(m));
    Models {
        provider: kept.is_some().then_some(prev.provider).flatten(),
        active: kept.or(pick_models(ids).active),
        fetched: !ids.is_empty(),
    }
}

pub fn prepare_session(dir: &Path) -> Result<()> {
    ensure_herdr(dir)?;
    let env_shell = std::env::var("SHELL").ok();
    let user_shell = resolve_user_shell(dir, env_shell.as_deref());
    prepare(dir, &user_shell)?;
    // If a lolipoper herdr server is already running (e.g. upgraded from 0.1.x), reload
    // config.toml so new keybindings, tab-bar status, and default_shell take effect immediately.
    herdr_ok(dir, &["server", "reload-config"]);
    Ok(())
}

fn wrap_exec_error(err: std::io::Error, path: &Path) -> Box<dyn std::error::Error + Send + Sync> {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return if is_ja() {
            format!(
                "{} を実行できませんでした ({err})。ホーム配下が noexec マウントの場合は、実行可能なディレクトリを LOLIPOPER_DIR または XDG_CONFIG_HOME に指定してください。",
                path.display()
            )
        } else {
            format!(
                "could not execute {} ({err}). If your home directory is mounted noexec, set LOLIPOPER_DIR or XDG_CONFIG_HOME to an executable filesystem.",
                path.display()
            )
        }
        .into();
    }
    err.into()
}

fn resolve_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
}

fn intentional_stop_path(dir: &Path) -> PathBuf {
    dir.join("state").join("intentional-stop")
}

fn consume_intentional_stop(dir: &Path) -> bool {
    let p = intentional_stop_path(dir);
    let Ok(s) = fs::read_to_string(&p) else {
        return false;
    };
    let _ = fs::remove_file(&p);
    s.trim()
        .parse::<u64>()
        .is_ok_and(|ts| store::now_unix().saturating_sub(ts) <= 10)
}

fn session_dir(dir: &Path) -> PathBuf {
    dir.join("herdr").join("sessions").join("lolipoper")
}

pub(crate) fn check_socket_path(dir: &Path) -> Result<()> {
    let socket = session_dir(dir).join("herdr-client.sock");
    // The longest session socket name must fit in sun_path, including the terminating NUL.
    let max = if cfg!(target_os = "macos") { 103 } else { 107 };
    let bytes = socket.as_os_str().as_encoded_bytes().len();
    if bytes > max {
        return Err(if is_ja() {
            format!("herdr のソケットパスが長すぎます ({bytes} バイト、上限 {max})。短い設定ディレクトリを --dir で指定してください。")
        } else {
            format!("The herdr socket path is too long ({bytes} bytes, maximum {max}). Use --dir with a shorter configuration path.")
        }.into());
    }
    Ok(())
}

/// Checks whether the isolated `herdr --session lolipoper` server is currently running.
/// Refuses to execute an unverified `herdr` binary (Sec Rec #1).
pub fn is_session_running(dir: &Path) -> bool {
    if !has_verified_herdr(dir) {
        return false;
    }
    herdr_cli(dir)
        .args(["status", "server", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
        .and_then(|v| v.get("running").and_then(|b| b.as_bool()))
        .unwrap_or(false)
}

fn wait_and_delete_session(dir: &Path) {
    for _ in 0..20 {
        if !is_session_running(dir) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if session_dir(dir).exists() && has_verified_herdr(dir) {
        herdr_ok(dir, &["session", "delete", "lolipoper"]);
    }
}

/// Stops the isolated `herdr --session lolipoper` server and deletes its saved session snapshot
/// so the next launch starts cleanly in `~` or `--cwd` (M2).
/// Returns `Ok(true)` if a running server or saved session was cleaned up, `Ok(false)` otherwise.
pub fn stop_session(dir: &Path) -> Result<bool> {
    if !herdr_bin_path(dir).exists() {
        return Ok(false);
    }
    if !has_verified_herdr(dir) {
        return Err("herdr binary digest mismatch; refusing to execute".into());
    }
    let was_running = is_session_running(dir);
    let had_saved = session_dir(dir).exists();
    if !was_running && !had_saved {
        return Ok(false);
    }
    if was_running {
        let marker = intentional_stop_path(dir);
        let _ = store::atomic_write(&marker, store::now_unix().to_string().as_bytes(), 0o600);
        let out = herdr_cli(dir)
            .args(["server", "stop"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()?;
        if !out.status.success() && is_session_running(dir) {
            let _ = fs::remove_file(&marker);
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if msg.is_empty() {
                "failed to stop herdr server".into()
            } else {
                msg.into()
            });
        }
    }
    wait_and_delete_session(dir);
    Ok(true)
}

/// `lolipoper stop` (alias `quit`) CLI subcommand.
pub fn stop_command(dir: &Path) -> Result<()> {
    if is_nested() && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        return crate::panel::run(dir, "quit", true);
    }
    if stop_session(dir)? {
        println!(
            "{}",
            t(
                "✓ lolipoper セッションを終了しました。",
                "✓ lolipoper session stopped."
            )
        );
    } else {
        println!(
            "{}",
            t(
                "lolipoper セッションは起動していません。",
                "lolipoper session is not running."
            )
        );
    }
    Ok(())
}

pub fn exec_herdr(dir: &Path, cwd_override: Option<&Path>) -> Result<()> {
    check_not_nested()?;
    store::touch_activity(dir);
    let _ = fs::remove_file(intentional_stop_path(dir));
    // If `--cwd` is specified and no server is running, clear any stale stopped session
    // snapshot so herdr opens the requested directory instead of reviving an old workspace (M2).
    if cwd_override.is_some() && !is_session_running(dir) && session_dir(dir).exists() {
        herdr_ok(dir, &["session", "delete", "lolipoper"]);
    }
    let me = dir.join("bin").join("lolipoper");
    let _ = Command::new(&me)
        .args(["--dir", &dir.to_string_lossy(), "ensure-panel"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let herdr = herdr_bin_path(dir);
    let mut cmd = herdr_cli(dir);
    if let Some(cwd) = cwd_override {
        cmd.current_dir(cwd);
    } else if let Some(home) = resolve_home_dir() {
        cmd.current_dir(home);
    }
    let status = cmd.status().map_err(|e| wrap_exec_error(e, &herdr))?;
    if consume_intentional_stop(dir) {
        // When `y` ran inside a herdr pane, server shutdown terminates the pane before it can
        // delete the stopped session snapshot; finish cleanup from the outer parent process (M2).
        wait_and_delete_session(dir);
        println!(
            "{}",
            t("✓ lolipoper を終了しました。", "✓ lolipoper stopped.")
        );
        return Ok(());
    }
    if status.success() {
        if is_session_running(dir) {
            println!(
                "{}",
                t(
                    "lolipoper から一時離脱しました (裏で継続中 · 再接続: lolipoper / 完全終了: lolipoper stop)",
                    "Detached from lolipoper (still running · reattach: lolipoper / stop: lolipoper stop)",
                )
            );
        }
        return Ok(());
    }
    std::process::exit(status.code().unwrap_or(1));
}

fn herdr_cli(dir: &Path) -> Command {
    let mut cmd = Command::new(herdr_bin_path(dir));
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("HERDR_") {
            cmd.env_remove(k);
        }
    }
    cmd.args(["--session", "lolipoper"])
        .env(HERDR_ENV[2], dir.join("herdr").join("config.toml"))
        .env(HERDR_ENV[0], dir)
        .env(HERDR_ENV[1], dir.join("state"));
    cmd
}

#[derive(Debug, Clone)]
struct TabInfo {
    tab_id: String,
    focused: bool,
    area_w: u64,
    anchor_pane: Option<String>,
    panels: Vec<String>,
}

#[derive(Debug, Clone)]
struct SnapInfo {
    tabs: Vec<TabInfo>,
}

impl SnapInfo {
    fn focused_tab(&self) -> Option<&TabInfo> {
        self.tabs
            .iter()
            .find(|t| t.focused)
            .or_else(|| self.tabs.first())
    }
}

fn is_panel_pane(p: &serde_json::Value) -> bool {
    p.get("label")
        .and_then(|l| l.as_str())
        .is_some_and(|l| l == PANEL_SIDEBAR_LABEL || LEGACY_PANEL_LABELS.contains(&l))
}

fn pane_id_of(p: &serde_json::Value) -> Option<String> {
    p.get("pane_id")
        .and_then(|s| s.as_str())
        .filter(|id| is_valid_pane_id(id))
        .map(String::from)
}

fn pane_tab_id(p: &serde_json::Value) -> Option<&str> {
    p.get("tab_id").and_then(|s| s.as_str())
}

fn inspect_snapshot_value(dir: &Path) -> Option<serde_json::Value> {
    let out = herdr_cli(dir)
        .args(["api", "snapshot"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    if let Some(s) = v.pointer_mut("/result/snapshot") {
        return Some(s.take());
    }
    v.get_mut("result").map(serde_json::Value::take)
}

fn parse_snapshot(snap: &serde_json::Value) -> Option<SnapInfo> {
    let panes = snap.get("panes")?.as_array()?;
    if panes.is_empty() {
        return None;
    }
    let layouts = snap.get("layouts").and_then(|l| l.as_array());
    let focused_tab_id = snap.get("focused_tab_id").and_then(|s| s.as_str());
    let make_tab = |tab_id: &str, focused: bool| -> TabInfo {
        let layout = layouts.and_then(|arr| {
            arr.iter()
                .find(|l| l.get("tab_id").and_then(|s| s.as_str()) == Some(tab_id))
        });
        let area_w = layout
            .and_then(|l| l.pointer("/area/width").and_then(|w| w.as_u64()))
            .unwrap_or(0);
        let panels = panes
            .iter()
            .filter(|p| pane_tab_id(p) == Some(tab_id) && is_panel_pane(p))
            .filter_map(pane_id_of)
            .collect();
        let focused_pane = layout
            .and_then(|l| l.get("focused_pane_id").and_then(|s| s.as_str()))
            .or_else(|| {
                panes
                    .iter()
                    .find(|p| {
                        pane_tab_id(p) == Some(tab_id)
                            && p.get("focused").and_then(|b| b.as_bool()) == Some(true)
                    })
                    .and_then(|p| p.get("pane_id").and_then(|s| s.as_str()))
            });
        let anchor_pane = panes
            .iter()
            .filter(|p| pane_tab_id(p) == Some(tab_id) && !is_panel_pane(p))
            .find(|p| {
                focused_pane.is_some_and(|id| p.get("pane_id").and_then(|s| s.as_str()) == Some(id))
            })
            .or_else(|| {
                panes
                    .iter()
                    .find(|p| pane_tab_id(p) == Some(tab_id) && !is_panel_pane(p))
            })
            .and_then(pane_id_of);
        TabInfo {
            tab_id: tab_id.to_string(),
            focused,
            area_w,
            anchor_pane,
            panels,
        }
    };
    let mut tabs = Vec::new();
    if let Some(ts) = snap.get("tabs").and_then(|t| t.as_array()) {
        for t in ts {
            let Some(tab_id) = t
                .get("tab_id")
                .and_then(|s| s.as_str())
                .filter(|id| is_valid_pane_id(id))
            else {
                continue;
            };
            let focused = match focused_tab_id {
                Some(id) => id == tab_id,
                None => t.get("focused").and_then(|b| b.as_bool()) == Some(true),
            };
            tabs.push(make_tab(tab_id, focused));
        }
    }
    if tabs.is_empty() {
        let tab_id = focused_tab_id
            .or_else(|| panes.iter().find_map(pane_tab_id))
            .filter(|id| is_valid_pane_id(id))?;
        tabs.push(make_tab(tab_id, true));
    }
    if !tabs.iter().any(|t| t.focused)
        && let Some(t) = tabs.first_mut()
    {
        t.focused = true;
    }
    Some(SnapInfo { tabs })
}

fn inspect_snapshot(dir: &Path) -> Option<SnapInfo> {
    let snap = inspect_snapshot_value(dir)?;
    parse_snapshot(&snap)
}

/// Validates a herdr pane ID (`^[A-Za-z0-9][A-Za-z0-9:_-]{0,63}$`) to prevent
/// CLI option injection via leading `-` (Sec #5).
pub fn is_valid_pane_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_'))
}

fn fetch_pane_process_info(dir: &Path, pane_id: &str) -> Option<serde_json::Value> {
    if !is_valid_pane_id(pane_id) {
        return None;
    }
    herdr_cli(dir)
        .args(["pane", "process-info", "--pane", pane_id])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice(&o.stdout).ok())
}

fn process_info_matches_rev(v: &serde_json::Value, rev_flag: &str) -> bool {
    v.pointer("/result/process_info/foreground_processes")
        .and_then(|p| p.as_array())
        .is_some_and(|ps| {
            ps.iter().any(|p| {
                p.get("name").and_then(|n| n.as_str()) == Some("lolipoper")
                    && p.get("argv")
                        .and_then(|a| a.as_array())
                        .is_some_and(|argv| {
                            argv.iter().any(|a| a.as_str() == Some("sidebar"))
                                && argv.iter().any(|a| a.as_str() == Some(rev_flag))
                        })
            })
        })
}

fn pane_runs_current_lolipoper(dir: &Path, pane_id: &str, rev_flag: &str) -> bool {
    fetch_pane_process_info(dir, pane_id).is_some_and(|v| process_info_matches_rev(&v, rev_flag))
}

fn herdr_ok(dir: &Path, args: &[&str]) -> bool {
    herdr_cli(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn close_panes(dir: &Path, ids: &[String]) {
    for pid in ids {
        if is_valid_pane_id(pid) {
            herdr_ok(dir, &["pane", "close", pid]);
        }
    }
}

fn split_pane_at_home(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = herdr_cli(dir);
    cmd.args(["pane", "split"]).args(args);
    if let Some(home) = resolve_home_dir() {
        cmd.arg("--cwd").arg(home);
    }
    let out = cmd.stderr(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.pointer("/result/pane/pane_id")
        .or_else(|| v.pointer("/pane/pane_id"))
        .and_then(|s| s.as_str())
        .filter(|id| is_valid_pane_id(id))
        .map(String::from)
}

fn split_sidebar(dir: &Path, anchor_pane: &str, area_w: u64) -> Option<String> {
    if !is_valid_pane_id(anchor_pane) {
        return None;
    }
    let ratio = if area_w <= 60 {
        "0.50"
    } else if area_w < 90 {
        "0.58"
    } else {
        "0.68"
    };
    let new_id = split_pane_at_home(
        dir,
        &[
            anchor_pane,
            "--direction",
            "right",
            "--ratio",
            ratio,
            "--env",
            "LOLIPOPER_PANE=sidebar",
            "--no-focus",
        ],
    )?;
    herdr_ok(dir, &["pane", "rename", &new_id, PANEL_SIDEBAR_LABEL]);
    Some(new_id)
}

fn hidden_panels_path(dir: &Path) -> PathBuf {
    dir.join("state").join("panel-hidden.json")
}

fn load_hidden_panels(dir: &Path) -> HashSet<String> {
    store::read_json::<Vec<String>>(&hidden_panels_path(dir))
        .into_iter()
        .flatten()
        .filter(|id| is_valid_pane_id(id))
        .collect()
}

fn save_hidden_panels(dir: &Path, hidden: &HashSet<String>) -> Result<()> {
    let mut ids: Vec<&String> = hidden.iter().collect();
    ids.sort();
    store::write_json(&hidden_panels_path(dir), &ids)
}

fn set_tab_hidden(dir: &Path, tab_id: &str, hide: bool) -> Result<()> {
    let mut hidden = load_hidden_panels(dir);
    let changed = if hide {
        hidden.insert(tab_id.to_string())
    } else {
        hidden.remove(tab_id)
    };
    if changed {
        save_hidden_panels(dir, &hidden)?;
    }
    Ok(())
}

fn restore_shell_in_tab(dir: &Path, tab: &TabInfo, focus_shell: bool) {
    if tab.anchor_pane.is_none()
        && let Some(sidebar_id) = tab.panels.first()
    {
        let mut args = vec![
            sidebar_id.as_str(),
            "--direction",
            "right",
            "--ratio",
            "0.68",
        ];
        if focus_shell {
            args.push("--focus");
        }
        if let Some(new_id) = split_pane_at_home(dir, &args) {
            herdr_ok(
                dir,
                &[
                    "pane",
                    "swap",
                    "--source-pane",
                    sidebar_id,
                    "--target-pane",
                    &new_id,
                ],
            );
            if focus_shell {
                herdr_ok(
                    dir,
                    &["pane", "focus", "--direction", "left", "--pane", sidebar_id],
                );
            }
        }
    } else if let Some(anchor) = tab.anchor_pane.as_deref() {
        let direction = if tab.area_w >= 80 { "right" } else { "down" };
        let _ = split_pane_at_home(dir, &[anchor, "--direction", direction, "--focus"]);
    }
}

/// Creates and focuses a new interactive shell pane in the active tab.
/// When the active tab only contains the `lolipoper` sidebar (e.g. after closing the left shell),
/// splits right, swaps so the shell sits on the left (68%) and sidebar on the right (32%),
/// and focuses the new shell pane without destroying the workspace.
pub fn restore_shell_pane(dir: &Path) {
    let Some(snap) = inspect_snapshot(dir) else {
        return;
    };
    if let Some(tab) = snap.focused_tab() {
        restore_shell_in_tab(dir, tab, true);
    }
}

fn reconcile_stale_panels(dir: &Path, snap: &SnapInfo) {
    let Some(rev_flag) = sha256_file(&dir.join("bin").join("lolipoper"))
        .ok()
        .and_then(|h| h.get(..12).map(|s| format!("--rev={s}")))
    else {
        return;
    };
    let mut stale_all = Vec::new();
    for tab in &snap.tabs {
        let stale: Vec<String> = tab
            .panels
            .iter()
            .filter(|pid| !pane_runs_current_lolipoper(dir, pid, &rev_flag))
            .cloned()
            .collect();
        if stale.is_empty() {
            continue;
        }
        // Avoid closing the sole pane of any tab; restore a shell pane first if needed.
        if tab.anchor_pane.is_none() && tab.panels.iter().all(|p| stale.contains(p)) {
            restore_shell_in_tab(dir, tab, false);
        }
        stale_all.extend(stale);
    }
    if !stale_all.is_empty() {
        close_panes(dir, &stale_all);
    }
}

fn ensure_missing_panels(dir: &Path, snap: &SnapInfo) -> Result<()> {
    let mut hidden = load_hidden_panels(dir);
    let before = hidden.clone();
    let live_tabs: HashSet<&str> = snap.tabs.iter().map(|t| t.tab_id.as_str()).collect();
    hidden.retain(|id| live_tabs.contains(id.as_str()));
    for tab in &snap.tabs {
        if !tab.panels.is_empty() || hidden.contains(&tab.tab_id) {
            continue;
        }
        if tab.area_w < AUTO_PANEL_MIN_AREA_WIDTH {
            continue;
        }
        if let Some(anchor) = tab.anchor_pane.as_deref() {
            let _ = split_sidebar(dir, anchor, tab.area_w);
        }
    }
    if hidden != before {
        save_hidden_panels(dir, &hidden)?;
    }
    Ok(())
}

/// `lolipoper ensure-panel`: idempotently ensures every tab has a current-revision
/// right-side `lolipoper` sidebar pane, replacing stale panes after upgrades. Called on
/// startup and from the herdr plugin's tab/workspace-created hooks.
pub fn ensure_panel(dir: &Path) -> Result<()> {
    let lock = store::open_lock(dir, "panels.lock")?;
    lock.lock()?;
    for _ in 0..35 {
        if inspect_snapshot(dir).is_some() {
            // Brief settle so the attaching client reports its real viewport area instead of headless 120x40.
            std::thread::sleep(Duration::from_millis(300));
            let Some(snap) = inspect_snapshot(dir) else {
                return Ok(());
            };
            if snap.tabs.iter().all(|t| t.area_w == 0) {
                std::thread::sleep(Duration::from_millis(150));
                continue;
            }
            reconcile_stale_panels(dir, &snap);
            let snap = inspect_snapshot(dir).unwrap_or(snap);
            return ensure_missing_panels(dir, &snap);
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

/// `lolipoper toggle-panel` (`Ctrl+B i`): toggles the right-side sidebar pane in the active tab,
/// or restores a left shell pane if the sidebar is currently the sole pane in the tab.
pub fn toggle_panel(dir: &Path) -> Result<()> {
    let lock = store::open_lock(dir, "panels.lock")?;
    lock.lock()?;
    let Some(snap) = inspect_snapshot(dir) else {
        return Ok(());
    };
    let Some(tab) = snap.focused_tab().cloned() else {
        return Ok(());
    };
    match (tab.panels.is_empty(), tab.anchor_pane.as_deref()) {
        (false, None) => {
            restore_shell_in_tab(dir, &tab, true);
            set_tab_hidden(dir, &tab.tab_id, false)?;
        }
        (false, Some(_)) => {
            // Remember the explicit toggle-off before closing so ensure-panel does not
            // immediately put the panel back.
            set_tab_hidden(dir, &tab.tab_id, true)?;
            close_panes(dir, &tab.panels);
        }
        (true, Some(anchor)) => {
            if split_sidebar(dir, anchor, tab.area_w).is_some() {
                set_tab_hidden(dir, &tab.tab_id, false)?;
            }
        }
        (true, None) => {}
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessKind {
    Claude,
    Codex,
    Pi,
}

impl HarnessKind {
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    pub fn from_agent_name(s: &str) -> Option<Self> {
        let lower = s.to_ascii_lowercase();
        if lower == "claude" || lower.starts_with("claude-") || lower == "claude_code" {
            Some(Self::Claude)
        } else if lower == "codex" || lower.starts_with("codex-") {
            Some(Self::Codex)
        } else if lower == "pi" {
            Some(Self::Pi)
        } else {
            None
        }
    }

    pub fn resume_command(self) -> &'static str {
        match self {
            Self::Claude => "claude --continue",
            Self::Codex => "codex resume --last",
            Self::Pi => "pi --continue",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessStatus {
    Idle,
    Working,
    Blocked,
}

impl HarnessStatus {
    pub fn from_herdr(s: &str) -> Self {
        match s {
            "working" => Self::Working,
            "blocked" => Self::Blocked,
            _ => Self::Idle,
        }
    }

    pub fn is_busy(self) -> bool {
        matches!(self, Self::Working | Self::Blocked)
    }

    pub fn label(self, ja: bool) -> &'static str {
        match (self, ja) {
            (Self::Working, true) => "応答中",
            (Self::Working, false) => "working",
            (Self::Blocked, true) => "承認待ち",
            (Self::Blocked, false) => "blocked",
            (Self::Idle, true) => "待機中",
            (Self::Idle, false) => "idle",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningHarness {
    pub pane_id: String,
    pub harness: HarnessKind,
    pub status: HarnessStatus,
    pub location: String,
    pub resume_cmd: String,
}

const JS_RUNTIMES: [&str; 4] = ["node", "nodejs", "bun", "deno"];

fn basename(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s).trim_start_matches('-')
}

fn is_version_binary(name: &str) -> bool {
    !name.is_empty()
        && name.contains('.')
        && name.bytes().any(|b| b.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

fn is_js_runtime(tok: &str) -> bool {
    JS_RUNTIMES.contains(&basename(tok))
}

fn foreground_procs(v: &serde_json::Value) -> Option<(Option<u64>, &[serde_json::Value])> {
    let pi = v.pointer("/result/process_info")?;
    let shell_pid = pi.get("shell_pid").and_then(|x| x.as_u64());
    let fg = pi.get("foreground_processes")?.as_array()?;
    (!fg.is_empty()).then_some((shell_pid, fg.as_slice()))
}

fn match_harness_binary(tok: &str) -> Option<HarnessKind> {
    let base = basename(tok);
    if base == "claude" || tok.contains("/claude/versions/") || tok.contains("/.local/bin/claude") {
        return Some(HarnessKind::Claude);
    }
    if base == "codex" || base.starts_with("codex-") || tok.contains("/@openai/codex") {
        return Some(HarnessKind::Codex);
    }
    if base == "pi" || tok.ends_with("/pi/dist/cli.js") || tok.contains("/@mariozechner/pi") {
        return Some(HarnessKind::Pi);
    }
    None
}

fn is_noninteractive_argv(kind: HarnessKind, argv: &[&str]) -> bool {
    let rest = argv.get(1..).unwrap_or(&[]);
    match kind {
        HarnessKind::Claude | HarnessKind::Pi => {
            rest.iter().any(|&a| matches!(a, "-p" | "--print"))
        }
        HarnessKind::Codex => rest.iter().any(|&a| matches!(a, "--print" | "exec" | "e")),
    }
}

/// Strictly identifies an interactive running foreground harness from `herdr pane process-info`.
/// - Matches binaries only on `name`, `argv0`, and `argv[0]` (plus `argv[1]` ONLY when running
///   under a JS runtime like `node`/`bun`/`deno`) — never scans arbitrary `cmdline` arguments.
/// - Excludes non-interactive batch runs (`claude -p`, `codex exec`, `pi -p`).
/// - Restricts `agent_hint` fallback strictly to version-numbered binaries or JS runtimes.
/// - Returns `None` if only the shell is in the foreground (exited or `Ctrl+Z` suspended).
pub fn detect_harness_in_process_info(
    v: &serde_json::Value,
    agent_hint: Option<HarnessKind>,
) -> Option<HarnessKind> {
    let (shell_pid, fg) = foreground_procs(v)?;
    let mut hint_candidate = false;
    for proc in fg {
        let pid = proc.get("pid").and_then(|x| x.as_u64());
        let name = proc.get("name").and_then(|x| x.as_str()).unwrap_or("");
        if name == "lolipoper" || (shell_pid.is_some() && pid == shell_pid) {
            continue;
        }
        let argv0 = proc.get("argv0").and_then(|x| x.as_str());
        let argv: Vec<&str> = proc
            .get("argv")
            .and_then(|x| x.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default();

        let matched = match_harness_binary(name)
            .or_else(|| argv0.and_then(match_harness_binary))
            .or_else(|| argv.first().copied().and_then(match_harness_binary))
            .or_else(|| {
                let runtime = is_js_runtime(name)
                    || argv0.is_some_and(is_js_runtime)
                    || argv.first().copied().is_some_and(is_js_runtime);
                runtime
                    .then(|| argv.get(1).copied().and_then(match_harness_binary))
                    .flatten()
            });

        if let Some(h) = matched {
            if is_noninteractive_argv(h, &argv) {
                continue;
            }
            return Some(h);
        }
        if is_version_binary(name) || is_js_runtime(name) {
            hint_candidate = true;
        }
    }
    if hint_candidate { agent_hint } else { None }
}

/// Strictly confirms the pane has returned to its exact interactive shell (`pid == shell_pid`).
/// Fail-closed: returns `false` if `shell_pid` is unknown, `foreground_processes` is empty,
/// or ANY foreground process has `pid != shell_pid` (rejects subshells like `sh -c` / `bash`).
pub fn is_shell_returned(v: &serde_json::Value) -> bool {
    let Some((Some(sp), fg)) = foreground_procs(v) else {
        return false;
    };
    fg.iter()
        .all(|p| p.get("pid").and_then(|x| x.as_u64()) == Some(sp))
}

fn extract_agent_info(v: &serde_json::Value) -> (Option<HarnessKind>, HarnessStatus) {
    let kind = v
        .get("agent")
        .or_else(|| v.get("display_agent"))
        .and_then(|x| x.as_str())
        .and_then(HarnessKind::from_agent_name);
    let status = v
        .get("agent_status")
        .and_then(|x| x.as_str())
        .map(HarnessStatus::from_herdr)
        .unwrap_or(HarnessStatus::Idle);
    (kind, status)
}

fn pane_agent_from_snapshot(
    snap: &serde_json::Value,
    pane_id: &str,
) -> (Option<HarnessKind>, HarnessStatus) {
    if let Some(a) = snap
        .get("agents")
        .and_then(|a| a.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|x| x.get("pane_id").and_then(|p| p.as_str()) == Some(pane_id))
        })
    {
        return extract_agent_info(a);
    }
    if let Some(p) = snap
        .get("panes")
        .and_then(|p| p.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|x| x.get("pane_id").and_then(|p| p.as_str()) == Some(pane_id))
        })
    {
        return extract_agent_info(p);
    }
    (None, HarnessStatus::Idle)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSummary {
    pub workspaces: usize,
    pub work_panes: usize,
    pub harnesses: Vec<RunningHarness>,
}

fn detect_running_harnesses_from_snap(dir: &Path, snap: &serde_json::Value) -> Vec<RunningHarness> {
    let Some(panes) = snap.get("panes").and_then(|p| p.as_array()) else {
        return Vec::new();
    };

    let mut ws_labels: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    if let Some(wss) = snap.get("workspaces").and_then(|w| w.as_array()) {
        for ws in wss {
            if let (Some(id), Some(lbl)) = (
                ws.get("workspace_id").and_then(|x| x.as_str()),
                ws.get("label").and_then(|x| x.as_str()),
            ) {
                ws_labels.insert(id, gateway::sanitize_text(lbl, 64));
            }
        }
    }

    let mut tab_info: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    if let Some(tabs) = snap.get("tabs").and_then(|t| t.as_array()) {
        for tab in tabs {
            if let Some(tid) = tab.get("tab_id").and_then(|x| x.as_str()) {
                let num = tab.get("number").and_then(|x| x.as_u64()).unwrap_or(1);
                let ws_lbl = tab
                    .get("workspace_id")
                    .and_then(|x| x.as_str())
                    .and_then(|id| ws_labels.get(id).cloned())
                    .or_else(|| {
                        tab.get("label")
                            .and_then(|x| x.as_str())
                            .map(|s| gateway::sanitize_text(s, 64))
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "lolipoper".to_string());
                tab_info.insert(tid, format!("Tab {num} · {ws_lbl}"));
            }
        }
    }

    let mut out = Vec::new();
    for p in panes {
        if is_panel_pane(p) {
            continue;
        }
        let Some(pane_id) = p
            .get("pane_id")
            .and_then(|x| x.as_str())
            .filter(|id| is_valid_pane_id(id))
        else {
            continue;
        };
        let (hint, status) = pane_agent_from_snapshot(snap, pane_id);
        let Some(pinfo) = fetch_pane_process_info(dir, pane_id) else {
            continue;
        };
        let Some(harness) = detect_harness_in_process_info(&pinfo, hint) else {
            continue;
        };
        let location = p
            .get("tab_id")
            .and_then(|x| x.as_str())
            .and_then(|tid| tab_info.get(tid).cloned())
            .unwrap_or_else(|| "Tab 1 · lolipoper".to_string());
        out.push(RunningHarness {
            pane_id: pane_id.to_string(),
            harness,
            status,
            location,
            resume_cmd: harness.resume_command().to_string(),
        });
    }
    out
}

/// 2-layer detection of running harnesses across all non-panel panes in the `lolipoper` session:
/// Layer 1: `herdr api snapshot` (`agents` + `panes` + `tabs` + `workspaces`)
/// Layer 2: `herdr pane process-info --pane <pane_id>` to verify foreground execution and catch `pi`.
pub fn detect_running_harnesses(dir: &Path) -> Vec<RunningHarness> {
    inspect_snapshot_value(dir)
        .map(|snap| detect_running_harnesses_from_snap(dir, &snap))
        .unwrap_or_default()
}

/// Returns workspace count, work pane count, and running harnesses for the quit confirmation modal.
pub fn session_summary(dir: &Path) -> SessionSummary {
    let Some(snap) = inspect_snapshot_value(dir) else {
        return SessionSummary::default();
    };
    let work_panes = snap
        .get("panes")
        .and_then(|p| p.as_array())
        .map(|arr| arr.iter().filter(|p| !is_panel_pane(p)).count())
        .unwrap_or(0);
    let workspaces = snap
        .get("workspaces")
        .and_then(|w| w.as_array())
        .map(|arr| arr.len())
        .unwrap_or(usize::from(work_panes > 0));
    let harnesses = detect_running_harnesses_from_snap(dir, &snap);
    SessionSummary {
        workspaces,
        work_panes,
        harnesses,
    }
}

/// Safely restarts a single running harness pane (fail-closed at every step, Sec #2):
/// 1. Re-verifies `pane_id`, snapshot `agent_status != Blocked`, and live foreground process
///    immediately before sending ANY keystrokes (eliminates TOCTOU).
/// 2. Exits via `esc` -> `ctrl+u` -> `ctrl+c`/`ctrl+d` (NEVER sends `Enter`, so it can never
///    accidentally approve a `[1. Yes / 2. No]` prompt or submit partial input).
/// 3. Polls `herdr pane process-info` every 150ms (up to 5s) until `is_shell_returned`
///    confirms `pid == shell_pid` exclusively, then re-confirms once more after settle.
/// 4. **NEVER sends the resume command unless shell return is positively confirmed.**
pub fn restart_harness_pane(
    dir: &Path,
    target: &RunningHarness,
    mut on_wait_secs: impl FnMut(u64),
) -> std::result::Result<(), &'static str> {
    if !is_valid_pane_id(&target.pane_id) {
        return Err("invalid_pane");
    }
    // TOCTOU pre-flight: re-verify live status and foreground harness right before sending keys.
    let Some(snap) = inspect_snapshot_value(dir) else {
        return Err("snapshot_failed");
    };
    let (hint, live_status) = pane_agent_from_snapshot(&snap, &target.pane_id);
    if live_status == HarnessStatus::Blocked {
        return Err("blocked");
    }
    let Some(pinfo) = fetch_pane_process_info(dir, &target.pane_id) else {
        return Err("process_info_failed");
    };
    if detect_harness_in_process_info(&pinfo, hint) != Some(target.harness) {
        return Err("changed");
    }

    // Clear partial input and exit WITHOUT sending Enter (safe against approval prompts).
    if !herdr_ok(dir, &["pane", "send-keys", &target.pane_id, "esc"]) {
        return Err("send_failed");
    }
    std::thread::sleep(Duration::from_millis(80));
    herdr_ok(dir, &["pane", "send-keys", &target.pane_id, "ctrl+u"]);
    std::thread::sleep(Duration::from_millis(80));

    match target.harness {
        HarnessKind::Pi => {
            herdr_ok(dir, &["pane", "send-keys", &target.pane_id, "ctrl+d"]);
        }
        HarnessKind::Claude | HarnessKind::Codex => {
            herdr_ok(dir, &["pane", "send-keys", &target.pane_id, "ctrl+c"]);
            std::thread::sleep(Duration::from_millis(200));
            herdr_ok(dir, &["pane", "send-keys", &target.pane_id, "ctrl+c"]);
        }
    }

    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(5);
    let mut sent_fallback = false;
    let mut last_sec = 0u64;

    loop {
        std::thread::sleep(Duration::from_millis(150));
        if fetch_pane_process_info(dir, &target.pane_id).is_some_and(|v| is_shell_returned(&v)) {
            break;
        }
        let elapsed = start.elapsed();
        let secs = elapsed.as_secs();
        if secs > last_sec {
            last_sec = secs;
            on_wait_secs(secs);
        }
        if !sent_fallback && elapsed >= Duration::from_millis(1800) {
            sent_fallback = true;
            match target.harness {
                HarnessKind::Pi => {
                    herdr_ok(dir, &["pane", "send-keys", &target.pane_id, "ctrl+c"]);
                    std::thread::sleep(Duration::from_millis(150));
                    herdr_ok(dir, &["pane", "send-keys", &target.pane_id, "ctrl+c"]);
                }
                HarnessKind::Claude | HarnessKind::Codex => {
                    herdr_ok(dir, &["pane", "send-keys", &target.pane_id, "ctrl+d"]);
                }
            }
        }
        if elapsed >= timeout {
            return Err("timeout");
        }
    }

    // Brief settle and final shell-return confirmation right before running resume_cmd.
    std::thread::sleep(Duration::from_millis(150));
    if !fetch_pane_process_info(dir, &target.pane_id).is_some_and(|v| is_shell_returned(&v)) {
        return Err("timeout");
    }
    if !herdr_ok(dir, &["pane", "run", &target.pane_id, &target.resume_cmd]) {
        return Err("resume_failed");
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
    let s = |j: &'static str, e: &'static str| if ja { j } else { e };
    let hint = s("^B ? ヘルプ", "^B ? help");
    let Some(c) = cache else {
        return format!("lolipoper · {} · {hint}", s("取得中…", "loading…"));
    };
    let name = truncate_width(
        if c.label.is_empty() {
            fallback_label
        } else {
            &c.label
        },
        8,
    );
    let detail: String = if c.auth_failed {
        s("無効なキー", "invalid key").into()
    } else if let Some(info) = &c.info {
        if info.expiry_state() == ExpiryState::Expired {
            s("期限切れ", "expired").into()
        } else {
            let suffix = if c.error_short.is_some() {
                s(" (オフライン)", " (offline)")
            } else {
                ""
            };
            match info.budget_state() {
                BudgetState::Exhausted => format!("{}{suffix}", s("上限到達", "limit reached")),
                BudgetState::Low | BudgetState::Ok => {
                    let rem = yen(info.remaining().unwrap_or(0.0));
                    if ja {
                        format!("残 {rem}{suffix}")
                    } else {
                        format!("{rem} left{suffix}")
                    }
                }
                BudgetState::NoLimit => {
                    let used = yen(info.usage.unwrap_or(0.0));
                    if ja {
                        format!("利用 {used}{suffix}")
                    } else {
                        format!("{used} used{suffix}")
                    }
                }
            }
        }
    } else {
        s("オフライン", "offline").into()
    };
    format!("{name} · {detail} · {hint}")
}

/// Prints the active API key to a piped stdout for Codex `auth.command` and pi `!command`.
/// Refuses to write raw secrets directly to an interactive terminal (S-03).
pub fn token(dir: &Path) -> Result<()> {
    if std::io::stdout().is_terminal() {
        return Err(t(
            "`lolipoper token` は端末へ直接キーを表示しません (Codex / pi からのパイプ実行専用です)。",
            "`lolipoper token` refuses to print the raw API key to a terminal (intended for piped CLI auth only).",
        )
        .into());
    }
    let state = State::load(dir)?;
    let id = state.last.ok_or("no key selected; run lolipoper")?;
    let secret = store::get_secret(dir, &id)?;
    println!("{}", &*secret);
    Ok(())
}

/// Resolves the real CLI executable on `PATH`, skipping relative/empty entries,
/// lolipoper's shim directory, and symlinks pointing back to shims or lolipoper (S-08).
fn find_real(cli: &str, dir: &Path) -> Option<PathBuf> {
    let shims = dir.join("shims");
    let shims_canon = fs::canonicalize(&shims).ok();
    let blocked: Vec<PathBuf> = [
        Some(shims.join(cli)),
        Some(dir.join("bin").join("lolipoper")),
        std::env::current_exe().ok(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|p| fs::canonicalize(p).ok())
    .collect();
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|d| !d.as_os_str().is_empty() && d.is_absolute())
        .filter(|d| fs::canonicalize(d).ok() != shims_canon)
        .map(|d| d.join(cli))
        .find(|p| {
            is_executable_file(p)
                && fs::canonicalize(p)
                    .ok()
                    .is_some_and(|c| !blocked.contains(&c))
        })
}

fn install_hint(cli: &str) -> String {
    let how = match cli {
        "claude" => "curl -fsSL https://claude.ai/install.sh | bash",
        "codex" => "npm install -g @openai/codex",
        "dsh" => "npm install -g @deepseek-ai/dsh@latest",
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

/// Checks (read-only) whether `~/.claude/settings.json` defines `apiKeyHelper` or
/// `env.ANTHROPIC_API_KEY`, which would send a duplicate auth header to the gateway (P1-7).
fn warn_claude_settings_conflict() {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return;
    };
    let path = PathBuf::from(home).join(".claude").join("settings.json");
    let Some(v) = store::read_json::<serde_json::Value>(&path) else {
        return;
    };
    let has_helper = v
        .get("apiKeyHelper")
        .and_then(|x| x.as_str())
        .is_some_and(|s| !s.is_empty());
    let has_env_key = v
        .pointer("/env/ANTHROPIC_API_KEY")
        .and_then(|x| x.as_str())
        .is_some_and(|s| !s.is_empty());
    if has_helper || has_env_key {
        eprintln!(
            "lolipoper: {}",
            t(
                "警告: ~/.claude/settings.json に apiKeyHelper または env.ANTHROPIC_API_KEY が設定されています。ゲートウェイは認証ヘッダー重複を拒否する場合があります (lolipoper は外部設定を書き換えません)。",
                "warning: ~/.claude/settings.json defines apiKeyHelper or env.ANTHROPIC_API_KEY, which may cause duplicate auth headers on the gateway (lolipoper does not modify external configs)."
            )
        );
    }
}

fn is_info_only_args(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some("--version" | "-V" | "--help" | "-h" | "help")
    )
}

fn claude_max_output_tokens(thinking_env: Option<&str>) -> String {
    if let Some(n) = thinking_env.and_then(|s| s.trim().parse::<u64>().ok())
        && n >= 8192
    {
        return (n.saturating_add(1024)).to_string();
    }
    "8192".to_string()
}

const CODEX_STRIP_ENVS: [&str; 3] = ["OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_API_KEY"];
const CODEX_PROBE_ENV: &str = "LOLIPOPER_CODEX_CATALOG_PROBE";
const MAX_CODEX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;
const CODEX_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_CACHED_CODEX_CATALOGS: usize = 8;

/// Returns the last explicit `--model` (or `-m` when `allow_short_m`) value before `--`.
/// Returns `Some("")` for a bare/empty flag so callers can distinguish "flag present" from "value present".
fn explicit_model(args: &[String], allow_short_m: bool) -> Option<&str> {
    let mut found = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            break;
        }
        if let Some(v) = a
            .strip_prefix("--model=")
            .or_else(|| allow_short_m.then(|| a.strip_prefix("-m=")).flatten())
        {
            found = Some(v);
        } else if a == "--model" || (allow_short_m && a == "-m") {
            found = Some(it.next().map(String::as_str).unwrap_or(""));
        }
    }
    found
}

fn short_sha256(data: &[u8]) -> String {
    crate::hex_encode(&Sha256::digest(data))[..16].to_string()
}

fn read_regular_catalog_file(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    (meta.file_type().is_file() && meta.len() > 0 && meta.len() <= MAX_CODEX_CATALOG_BYTES)
        .then(|| fs::read(path).ok())
        .flatten()
}

fn catalog_matches_model(bytes: &[u8], model_id: &str, verbosity: bool) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| {
            let arr = v.get("models")?.as_array()?;
            (arr.len() == 1).then(|| {
                arr[0].get("slug").and_then(|s| s.as_str()) == Some(model_id)
                    && arr[0].get("display_name").and_then(|s| s.as_str()) == Some(model_id)
                    && (verbosity || arr[0]["support_verbosity"] == false)
            })
        })
        .unwrap_or(false)
}

fn build_codex_catalog(raw: &[u8], model_id: &str) -> Option<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let mut entry = v
        .get("models")?
        .as_array()?
        .iter()
        .filter(|m| {
            m.get("slug").and_then(|s| s.as_str()).is_some()
                && m.get("display_name").and_then(|s| s.as_str()).is_some()
        })
        .min_by_key(|m| {
            m.get("priority")
                .and_then(|p| p.as_i64())
                .unwrap_or(i64::MAX)
        })?
        .clone();
    let obj = entry.as_object_mut()?;
    obj.insert("slug".into(), model_id.into());
    obj.insert("display_name".into(), model_id.into());
    Some(serde_json::json!({ "models": [entry] }))
}

fn run_codex_probe(
    real: &Path,
    dir: &Path,
    probe_home: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<Vec<u8>> {
    let mut cmd = Command::new(real);
    for var in CODEX_STRIP_ENVS {
        cmd.env_remove(var);
    }
    cmd.env(CODEX_PROBE_ENV, "1").env("CODEX_HOME", probe_home);
    if let Some(path) = std::env::var_os("PATH") {
        let shims_canon = fs::canonicalize(dir.join("shims")).ok();
        let kept: Vec<_> = std::env::split_paths(&path)
            .filter(|d| !d.as_os_str().is_empty() && d.is_absolute())
            .filter(|d| {
                shims_canon
                    .as_ref()
                    .is_none_or(|s| fs::canonicalize(d).ok().as_ref() != Some(s))
            })
            .collect();
        if let Ok(joined) = std::env::join_paths(kept) {
            cmd.env("PATH", joined);
        }
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let out = stdout
            .take(MAX_CODEX_CATALOG_BYTES + 1)
            .read_to_end(&mut buf)
            .ok()
            .filter(|_| buf.len() <= MAX_CODEX_CATALOG_BYTES as usize)
            .map(|_| buf);
        let _ = tx.send(out);
    });
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait().ok()? {
            Some(st) => break st,
            None if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    if !status.success() {
        return None;
    }
    rx.recv_timeout(timeout.saturating_sub(start.elapsed()))
        .ok()?
}

fn prune_codex_dir(codex_dir: &Path, base_name: &str, cat_prefix: &str, keep_cat: &str) {
    let Ok(entries) = fs::read_dir(codex_dir) else {
        return;
    };
    let mut current_cats = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if name == base_name || name == keep_cat {
            continue;
        }
        if name.starts_with(cat_prefix) && name.ends_with(".json") {
            let mtime = entry.metadata().ok().and_then(|m| m.modified().ok());
            current_cats.push((mtime, path));
        } else if name.starts_with("base-")
            || name.starts_with("catalog-")
            || matches!(name, "catalog.json" | "catalog.key")
        {
            let _ = fs::remove_file(&path);
        }
    }
    if current_cats.len() >= MAX_CACHED_CODEX_CATALOGS {
        current_cats.sort_by_key(|(m, _)| *m);
        for (_, old) in current_cats
            .iter()
            .take(current_cats.len() + 1 - MAX_CACHED_CODEX_CATALOGS)
        {
            let _ = fs::remove_file(old);
        }
    }
}

/// Generates (or reuses content-addressed cached) Codex `model_catalog_json` for `model_id`
/// under `<dir>/codex/` (`0600`). Returns `None` on any error, timeout, recursion, or
/// non-UTF-8 path so Codex still launches without it.
fn prepare_codex_catalog(
    real: &Path,
    dir: &Path,
    model_id: &str,
    timeout: Duration,
) -> Option<PathBuf> {
    if std::env::var_os(CODEX_PROBE_ENV).is_some()
        || !gateway::is_valid_model_id(model_id)
        || dir.to_str().is_none()
    {
        return None;
    }
    let meta = fs::metadata(real).ok()?;
    let fp = format!(
        "{}:{}:{}:{}.{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    );
    let base_hash = short_sha256(fp.as_bytes());
    let model_hash = short_sha256(model_id.as_bytes());
    let codex_dir = dir.join("codex");
    let base_name = format!("base-{base_hash}.json");
    let cat_prefix = format!("catalog-{base_hash}-");
    let cat_name = format!("{cat_prefix}{model_hash}.json");
    let base_path = codex_dir.join(&base_name);
    let catalog_path = codex_dir.join(&cat_name);

    // The catalog is copied from a GPT model, so Codex would send `verbosity` to every model,
    // and the gateway answers 400 for the ones that don't take it.
    let verbosity = SavedList::load(dir).list.verbosity;
    let verbosity = verbosity.iter().any(|m| m == model_id);
    if read_regular_catalog_file(&catalog_path)
        .is_some_and(|b| catalog_matches_model(&b, model_id, verbosity))
    {
        return Some(catalog_path);
    }

    let mut catalog = read_regular_catalog_file(&base_path)
        .and_then(|b| build_codex_catalog(&b, model_id))
        .or_else(|| {
            let probe_home = codex_dir.join("probe-home");
            store::ensure_private_dir(&probe_home).ok()?;
            let built = [
                ["debug", "models", "--bundled"].as_slice(),
                &["debug", "models"],
            ]
            .into_iter()
            .find_map(|args| {
                let out = run_codex_probe(real, dir, &probe_home, args, timeout)?;
                build_codex_catalog(&out, model_id)
            })?;
            let _ = store::write_json(&base_path, &built);
            Some(built)
        })?;

    if !verbosity {
        catalog["models"][0]["support_verbosity"] = false.into();
    }
    store::write_json(&catalog_path, &catalog).ok()?;
    prune_codex_dir(&codex_dir, &base_name, &cat_prefix, &cat_name);
    Some(catalog_path)
}

fn shim_command(
    cli: &str,
    real: &Path,
    dir: &Path,
    key: &str,
    m: &Models,
    cli_args: &[String],
    env_get: impl Fn(&str) -> Option<String>,
) -> Command {
    let mut cmd = Command::new(real);
    let routed = m.routed().filter(|s| gateway::is_valid_model_id(s));
    let active = routed.as_deref();
    match cli {
        "claude" => {
            // Clear competing provider/auth env vars so Claude Code never bypasses
            // the gateway or bills a personal provider account (S-18, P1-7).
            for var in [
                "ANTHROPIC_API_KEY",
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
                "CLAUDE_CODE_USE_FOUNDRY",
                "ANTHROPIC_CUSTOM_HEADERS",
            ] {
                cmd.env_remove(var);
            }
            cmd.env("ANTHROPIC_BASE_URL", gateway::base_url())
                .env("ANTHROPIC_AUTH_TOKEN", key);
            if let Some(x) = active {
                if !is_info_only_args(cli_args)
                    && explicit_model(cli_args, false).is_none()
                    && env_get("ANTHROPIC_MODEL").is_none()
                {
                    cmd.arg(format!("--model={x}"));
                }
                for var in CLAUDE_MODEL_VARS {
                    if env_get(var).is_none() {
                        cmd.env(var, x);
                    }
                }
            }
            if env_get("CLAUDE_CODE_MAX_OUTPUT_TOKENS").is_none() {
                let thinking = env_get("MAX_THINKING_TOKENS");
                cmd.env(
                    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
                    claude_max_output_tokens(thinking.as_deref()),
                );
            }
        }
        "dsh" => {
            // Keep a personal DeepSeek account out of the gateway session.
            cmd.env_remove("DEEPSEEK_API_KEY")
                .env("DSH_HOME", dir.join("dsh"))
                .env("LOLIPOP_API_KEY", key);
        }
        "codex" => {
            for var in CODEX_STRIP_ENVS {
                cmd.env_remove(var);
            }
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
                "-c",
                "features.apps=false",
            ]);
            if let Some(x) = active {
                if explicit_model(cli_args, true).is_none() {
                    cmd.arg(format!("--model={x}"));
                }
                if is_claude_model(x) {
                    cmd.args(["-c", "web_search=\"disabled\""]);
                }
            }
        }
        _ => {
            for var in [
                "ANTHROPIC_API_KEY",
                "OPENAI_API_KEY",
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
                "OPENROUTER_API_KEY",
                "MISTRAL_API_KEY",
                "GROQ_API_KEY",
                "XAI_API_KEY",
            ] {
                cmd.env_remove(var);
            }
            cmd.env("PI_CODING_AGENT_DIR", dir.join("pi"));
            if let Some(x) = active
                && !is_info_only_args(cli_args)
                && explicit_model(cli_args, false).is_none()
                && !cli_args
                    .iter()
                    .any(|a| a == "--provider" || a.starts_with("--provider="))
                && !matches!(
                    cli_args.first().map(String::as_str),
                    Some(
                        "install"
                            | "remove"
                            | "uninstall"
                            | "update"
                            | "list"
                            | "config"
                            | "auth"
                            | "mcp"
                            | "--list-models"
                    )
                )
            {
                cmd.args(["--provider", "lolipop", "--model", x]);
            }
        }
    }
    cmd
}

/// Inserts `--patch <patch>` right after dsh's profile (so a user's own `--patch` still comes
/// later and wins). dsh reads a first `<name>` as `--profile <name>`, then its options up to
/// the first app argument; only that span is scanned, so flags in a task text are never
/// touched. No profile, or `--dump-default-config` (which dsh refuses with `--patch`): args
/// are left as they are.
fn dsh_args(patch: &Path, args: &[String]) -> Vec<String> {
    let mut at = usize::from(
        args.first()
            .is_some_and(|a| !a.starts_with('-') && a != "plugin"),
    );
    let mut after_profile = (at == 1).then_some(1);
    while let Some(a) = args.get(at).map(String::as_str) {
        let name = a.split_once('=').map_or(a, |(n, _)| n);
        let valued = matches!(name, "--profile" | "--from-default-profile" | "--patch");
        if a == "--dump-default-config" {
            return args.to_vec();
        }
        if !valued && !matches!(a, "--dump-config" | "--dump-config-schema") {
            break;
        }
        at += if valued && name == a { 2 } else { 1 };
        if name == "--profile" {
            after_profile = Some(at);
        }
    }
    let Some(at) = after_profile.filter(|&at| at <= args.len()) else {
        return args.to_vec();
    };
    let mut out = args.to_vec();
    out.splice(
        at..at,
        ["--patch".into(), patch.to_string_lossy().into_owned()],
    );
    out
}

pub fn shim(dir: &Path, cli: &str, args: &[String]) -> Result<()> {
    let Some(real) = find_real(cli, dir) else {
        eprintln!("{}", install_hint(cli));
        std::process::exit(127);
    };
    // Allow `--version` / `--help` directly without blocking on gateway state (P1-7).
    if cli == "codex" && is_info_only_args(args) {
        return Err(wrap_exec_error(
            Command::new(&real).args(args).exec(),
            &real,
        ));
    }
    store::touch_activity(dir);
    let state = State::load(dir)?;
    let models = store::load_models(dir);
    let id = state
        .last
        .as_deref()
        .ok_or("no key selected; run lolipoper")?;
    let key = match cli {
        "claude" => {
            warn_claude_settings_conflict();
            store::get_secret(dir, id)?
        }
        "dsh" => store::get_secret(dir, id)?,
        _ => SecretString::default(),
    };
    let patch = dsh_patch_path(dir);
    let args = &if cli == "dsh" && patch.exists() {
        dsh_args(&patch, args)
    } else {
        args.to_vec()
    };
    let mut cmd = shim_command(cli, &real, dir, &key, &models, args, |k| {
        std::env::var(k).ok()
    });
    if cli == "codex"
        && let Some(cat) = explicit_model(args, true)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or(models.routed())
            .and_then(|m| prepare_codex_catalog(&real, dir, &m, CODEX_PROBE_TIMEOUT))
        && let Some(cat_str) = cat.to_str()
    {
        cmd.args(["-c", &format!("model_catalog_json={}", toml_str(cat_str))]);
    }
    Err(wrap_exec_error(cmd.args(args).exec(), &real))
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
        let q = sq(shims);
        // Keep shims first after dynamic PATH hooks (mise/direnv/nvm/fnm/asdf) and restore ZDOTDIR (S-09, S-10, P0-1).
        s += &format!(
            "_lp_keep_shims() {{\n\
               local _lp_s={q}\n\
               [[ \"${{path[1]}}\" == \"$_lp_s\" ]] || path=(\"$_lp_s\" ${{path:#\"$_lp_s\"}})\n\
             }}\n\
             _lp_keep_shims\n\
             precmd_functions+=(_lp_keep_shims)\n\
             chpwd_functions+=(_lp_keep_shims)\n\
             if [[ -n ${{LOLIPOPER_HAD_ZDOTDIR+x}} ]]; then\n\
               ZDOTDIR=\"$LOLIPOPER_USER_ZDOTDIR\"\n\
             else\n\
               unset ZDOTDIR\n\
             fi\n\
             unset LOLIPOPER_USER_ZDOTDIR LOLIPOPER_HAD_ZDOTDIR\n"
        );
    }
    s
}

fn bash_rc(shims: &str) -> String {
    let q = sq(shims);
    format!(
        "# Written by lolipoper. Runs your login files and keeps shims first in PATH.\n\
         [ -r /etc/profile ] && . /etc/profile\n\
         _lp_found=0\n\
         for _lp in ~/.bash_profile ~/.bash_login ~/.profile; do\n\
           if [ -r \"$_lp\" ]; then . \"$_lp\"; _lp_found=1; break; fi\n\
         done\n\
         if [ \"$_lp_found\" = 0 ] && [ -r ~/.bashrc ]; then . ~/.bashrc; fi\n\
         unset _lp _lp_found\n\
         _lp_keep_shims() {{\n\
           local _lp_s={q}\n\
           case \":$PATH:\" in\n\
             \":$_lp_s:\"*) ;;\n\
             *)\n\
               local _lp_p=\":$PATH:\"\n\
               _lp_p=\"${{_lp_p//:$_lp_s:/:}}\"\n\
               _lp_p=\"${{_lp_p#:}}\"; _lp_p=\"${{_lp_p%:}}\"\n\
               PATH=\"$_lp_s${{_lp_p:+:$_lp_p}}\"; export PATH\n\
               ;;\n\
           esac\n\
         }}\n\
         _lp_keep_shims\n\
         if [ -z \"${{PROMPT_COMMAND:-}}\" ]; then\n\
           PROMPT_COMMAND=\"_lp_keep_shims\"\n\
         elif [ \"$(declare -p PROMPT_COMMAND 2>/dev/null | cut -d' ' -f2)\" = \"-a\" ]; then\n\
           PROMPT_COMMAND+=(\"_lp_keep_shims\")\n\
         else\n\
           PROMPT_COMMAND=\"${{PROMPT_COMMAND%;}}; _lp_keep_shims\"\n\
         fi\n"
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

    #[test]
    fn herdr_socket_path_checks_bytes_at_platform_limit() {
        let max = if cfg!(target_os = "macos") { 103 } else { 107 };
        let suffix = session_dir(Path::new("/")).join("herdr-client.sock");
        let room = max - suffix.as_os_str().as_encoded_bytes().len() - 1;
        let fits = format!("/{}", "a".repeat(room));
        let too_long = format!("/{}日", "a".repeat(room - 1));
        assert!(check_socket_path(Path::new(&fits)).is_ok());
        assert!(
            check_socket_path(Path::new(&too_long))
                .unwrap_err()
                .to_string()
                .contains("--dir")
        );
    }

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn pick(id: &str) -> Models {
        Models {
            active: Some(id.into()),
            provider: None,
            fetched: true,
        }
    }

    fn sha256_hex(b: &[u8]) -> String {
        crate::hex_encode(&Sha256::digest(b))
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
    fn pick_models_uses_single_active_model() {
        let catalog = ids(&[
            "openai/gpt-6-sol",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "google/gemini-2.5-flash",
        ]);
        let def = pick_models(&catalog);
        assert_eq!(def.active.as_deref(), Some("claude-opus-5-5"));
        assert!(def.fetched);

        let non_claude = ids(&["openai/gpt-6-sol", "google/gemini-2.5-flash"]);
        let fallback = pick_models(&non_claude);
        assert_eq!(fallback.active.as_deref(), Some("openai/gpt-6-sol"));
        assert!(fallback.fetched);

        let empty = pick_models(&[]);
        assert_eq!(empty.active, None);
        assert!(!empty.fetched);

        assert!(is_claude_model("claude-sonnet-5-5"));
        assert!(is_claude_model("anthropic/claude-sonnet-4-5"));
        assert!(!is_claude_model("openai/gpt-6-sol"));
    }

    #[test]
    fn fetch_verified_checks_digest_and_retries_5xx() {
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
            0o700
        );

        let dest2 = dir.join("bin2");
        let retry_base = gateway::mock::serve_sequence(vec![(503, "busy"), (200, "hello")]);
        fetch_verified(&retry_base, &good, &dest2).unwrap();
        assert_eq!(fs::read(&dest2).unwrap(), b"hello");

        let dest3 = dir.join("bin3");
        let (rl_base, _) = gateway::mock::serve(1, 429, "limit");
        let err = fetch_verified(&rl_base, &good, &dest3)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&good), "error should show expected sha: {err}");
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
    fn pinned_provider_reaches_every_harness_and_auto_restores_plain_ids() {
        let vertex = Models {
            active: Some("claude-opus-5-5".into()),
            provider: Some("vertex".into()),
            fetched: true,
        };
        let routed = "vertex/anthropic/claude-opus-5-5";
        assert_eq!(vertex.routed().as_deref(), Some(routed));
        assert!(is_claude_model(routed));
        assert!(!is_claude_model("bedrock/openai/gpt-5-4"));
        let args = |cli: &str| -> Vec<String> {
            shim_command(
                cli,
                Path::new("/bin/x"),
                Path::new("/d"),
                "tk",
                &vertex,
                &[],
                |_| None,
            )
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
        };
        assert!(args("claude").contains(&format!("--model={routed}")));
        let codex = args("codex");
        assert!(codex.contains(&format!("--model={routed}")));
        assert!(codex.contains(&"web_search=\"disabled\"".to_string()));
        assert!(args("pi").ends_with(&["--model".into(), routed.into()]));
        let env = shim_command(
            "claude",
            Path::new("/bin/x"),
            Path::new("/d"),
            "tk",
            &vertex,
            &[],
            |_| None,
        )
        .get_envs()
        .any(|(k, v)| k == "ANTHROPIC_MODEL" && v.is_some_and(|v| v == routed));
        assert!(env);

        // pi and dsh list the routed ID right after its model, and a pick back to auto drops it.
        let dir = store::tests::tmpdir("pin");
        let all = ids(&["a", "claude-opus-5-5", "openai/gpt-5-4"]);
        write_pi(&dir, &all, &pick("a")).unwrap();
        sync_dsh(&dir, Some(&all)).unwrap();
        apply_models(&ModelsLock::wait(&dir).unwrap(), &dir, &vertex).unwrap();
        let listed = |path: PathBuf, ptr: &str| -> Vec<String> {
            let v: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            v.pointer(ptr)
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_string())
                .collect()
        };
        let pi_ids = || {
            listed(
                dir.join("pi").join("models.json"),
                "/providers/lolipop/models",
            )
        };
        let dsh_ids = || listed(dsh_patch_path(&dir), "/0/config/providers/lolipop/models");
        let with = ids(&["a", "claude-opus-5-5", routed, "openai/gpt-5-4"]);
        assert_eq!(pi_ids(), with);
        assert_eq!(dsh_ids(), with);
        let pi_default = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(dir.join("pi").join("settings.json")).unwrap())
                .unwrap()
        };
        assert_eq!(pi_default()["defaultModel"], routed);
        let dsh_default = || -> serde_json::Value {
            serde_json::from_slice::<serde_json::Value>(&fs::read(dsh_patch_path(&dir)).unwrap())
                .unwrap()[1]["config"]["model"]
                .clone()
        };
        assert_eq!(dsh_default(), routed);
        // A list refresh keeps the pinned pair.
        write_pi(&dir, &all, &vertex).unwrap();
        sync_dsh(&dir, Some(&all)).unwrap();
        assert_eq!(pi_ids(), with);
        assert_eq!(pi_default()["defaultModel"], routed);

        // pi's settings cannot be replaced: nothing is written, so Claude Code and Codex stay
        // on the pair pi and dsh use.
        let settings = dir.join("pi").join("settings.json");
        let aside = dir.join("pi").join("settings.aside");
        fs::rename(&settings, &aside).unwrap();
        fs::create_dir(&settings).unwrap();
        let other = Models {
            active: Some("openai/gpt-5-4".into()),
            provider: Some("bedrock".into()),
            fetched: true,
        };
        let failed = apply_models(&ModelsLock::wait(&dir).unwrap(), &dir, &other);
        fs::remove_dir(&settings).unwrap();
        fs::rename(&aside, &settings).unwrap();
        assert!(failed.is_err());
        assert_eq!(store::load_models(&dir), vertex);
        assert_eq!(pi_ids(), with);
        assert_eq!(dsh_default(), routed);

        apply_models(
            &ModelsLock::wait(&dir).unwrap(),
            &dir,
            &pick("claude-opus-5-5"),
        )
        .unwrap();
        assert_eq!(pi_ids(), all);
        assert_eq!(dsh_ids(), all);
        assert_eq!(pi_default()["defaultModel"], "claude-opus-5-5");
        assert_eq!(dsh_default(), "claude-opus-5-5");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shims_apply_unified_model_and_strip_competing_envs() {
        let m = Models {
            active: Some("claude-sonnet-5-5".into()),
            provider: None,
            fetched: true,
        };
        let c = shim_command(
            "claude",
            Path::new("/bin/claude"),
            Path::new("/d"),
            "tk",
            &m,
            &[],
            |_| None,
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
        for removed in [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
            "ANTHROPIC_CUSTOM_HEADERS",
        ] {
            assert!(
                envs.contains(&(removed.into(), None)),
                "claude should remove {removed}"
            );
        }
        assert!(envs.contains(&("ANTHROPIC_AUTH_TOKEN".into(), Some("tk".into()))));
        for var in CLAUDE_MODEL_VARS {
            assert!(
                envs.contains(&(var.into(), Some("claude-sonnet-5-5".into()))),
                "claude should set {var}"
            );
        }
        let c_args: Vec<_> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(c_args, vec!["--model=claude-sonnet-5-5"]);
        assert_eq!(claude_max_output_tokens(None), "8192");
        assert_eq!(claude_max_output_tokens(Some("10000")), "11024");

        // User-specified ANTHROPIC_MODEL is preserved and not overridden.
        let c_override = shim_command(
            "claude",
            Path::new("/bin/claude"),
            Path::new("/d"),
            "tk",
            &m,
            &[],
            |k| (k == "ANTHROPIC_MODEL").then(|| "user-model".into()),
        );
        let o_envs: Vec<_> = c_override
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(!o_envs.contains(&"ANTHROPIC_MODEL".to_string()));
        assert!(o_envs.contains(&"ANTHROPIC_DEFAULT_HAIKU_MODEL".to_string()));
        assert_eq!(c_override.get_args().count(), 0);

        // Codex with Claude model passes raw ID via `-m` and disables web_search.
        let cx_cl = shim_command(
            "codex",
            Path::new("/bin/codex"),
            Path::new("/d"),
            "",
            &m,
            &[],
            |_| None,
        );
        let cx_envs: Vec<_> = cx_cl
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.is_some()))
            .collect();
        for removed in ["OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_API_KEY"] {
            assert!(
                cx_envs.contains(&(removed.into(), false)),
                "codex should remove {removed}"
            );
        }
        let args: Vec<_> = cx_cl
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[1], "model_provider=\"lolipop\"");
        assert!(args[3].contains("args=[\"--dir\",\"/d\",\"token\"]"));
        assert_eq!(args[4], "-c");
        assert_eq!(args[5], "features.apps=false");
        assert_eq!(args[6], "--model=claude-sonnet-5-5");
        assert_eq!(args[7], "-c");
        assert_eq!(args[8], "web_search=\"disabled\"");

        // Codex with non-Claude model passes raw `/v1/models` ID without disabling web_search.
        let m_oa = Models {
            active: Some("openai/gpt-6-sol".into()),
            provider: None,
            fetched: true,
        };
        let cx_oa = shim_command(
            "codex",
            Path::new("/bin/codex"),
            Path::new("/d"),
            "",
            &m_oa,
            &[],
            |_| None,
        );
        let oa_args: Vec<_> = cx_oa
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(oa_args[4], "-c");
        assert_eq!(oa_args[5], "features.apps=false");
        assert_eq!(oa_args[6], "--model=openai/gpt-6-sol");
        assert!(!oa_args.iter().any(|a| a.contains("web_search")));

        let pi = shim_command(
            "pi",
            Path::new("/bin/pi"),
            Path::new("/d"),
            "",
            &m,
            &[],
            |_| None,
        );
        let pi_envs: Vec<_> = pi
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.is_some()))
            .collect();
        for removed in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "OPENROUTER_API_KEY",
        ] {
            assert!(
                pi_envs.contains(&(removed.into(), false)),
                "pi should remove {removed}"
            );
        }
        assert!(pi_envs.contains(&("PI_CODING_AGENT_DIR".into(), true)));
        let pi_args: Vec<_> = pi
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            pi_args,
            vec!["--provider", "lolipop", "--model", "claude-sonnet-5-5"]
        );
        let pi_sub = shim_command(
            "pi",
            Path::new("/bin/pi"),
            Path::new("/d"),
            "",
            &m,
            &["update".into()],
            |_| None,
        );
        assert_eq!(pi_sub.get_args().count(), 0);

        let dsh = shim_command(
            "dsh",
            Path::new("/bin/dsh"),
            Path::new("/d"),
            "k",
            &m,
            &["web".into()],
            |_| None,
        );
        let dsh_envs: Vec<_> = dsh
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(dsh_envs.contains(&("DEEPSEEK_API_KEY".into(), None)));
        assert!(dsh_envs.contains(&("DSH_HOME".into(), Some("/d/dsh".into()))));
        assert!(dsh_envs.contains(&("LOLIPOP_API_KEY".into(), Some("k".into()))));
        assert_eq!(dsh.get_args().count(), 0);

        let p = Path::new("/d/dsh/lolipoper.patch.yml");
        let a = |v: &[&str]| dsh_args(p, &ids(v));
        let pp = "/d/dsh/lolipoper.patch.yml";
        assert_eq!(
            a(&["web", "--no-open"]),
            ids(&["web", "--patch", pp, "--no-open"])
        );
        assert_eq!(
            a(&["--profile", "headless", "hi"]),
            ids(&["--profile", "headless", "--patch", pp, "hi"])
        );
        assert_eq!(
            a(&["--profile=web"]),
            ids(&["--profile=web", "--patch", pp])
        );
        assert_eq!(
            a(&["--dump-config", "--profile", "web"]),
            ids(&["--dump-config", "--profile", "web", "--patch", pp])
        );
        assert_eq!(
            a(&[
                "headless",
                "--patch",
                "mine.yml",
                "fix --dump-default-config"
            ]),
            ids(&[
                "headless",
                "--patch",
                pp,
                "--patch",
                "mine.yml",
                "fix --dump-default-config"
            ])
        );
        assert_eq!(
            a(&["headless", "run", "--dump-default-config"]),
            ids(&["headless", "--patch", pp, "run", "--dump-default-config"])
        );
        for keep in [
            &[][..],
            &["--version"],
            &["--profile"],
            &["plugin", "--profile", "web", "add", "x"],
            &["web", "--dump-default-config"],
            &["--dump-default-config", "--profile", "web"],
        ] {
            assert_eq!(a(keep), ids(keep));
        }
    }

    #[test]
    fn codex_catalog_offers_verbosity_only_where_the_gateway_takes_it() {
        let dir = store::tests::tmpdir("codex-verbosity");
        let fake = dir.join("fake-codex");
        store::atomic_write(
            &fake,
            br#"#!/bin/sh
echo '{"models":[{"slug":"a","display_name":"A","support_verbosity":true}]}'
"#,
            0o700,
        )
        .unwrap();
        let supports = |model: &str| {
            let path = prepare_codex_catalog(&fake, &dir, model, CODEX_PROBE_TIMEOUT).unwrap();
            let catalog: serde_json::Value =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            catalog["models"][0]["support_verbosity"].clone()
        };

        // A catalog written before the model list is known, or by an older lolipoper.
        assert_eq!(supports("sarashina/sarashina3-mini"), false);

        save_as(
            &dir,
            gateway::ModelList {
                ids: ids(&["openai/gpt-6-sol", "sarashina/sarashina3-mini"]),
                verbosity: ids(&["openai/gpt-6-sol"]),
            },
        );
        assert_eq!(supports("openai/gpt-6-sol"), true);
        assert_eq!(supports("sarashina/sarashina3-mini"), false);

        // The gateway stops taking it: the cached catalog is rewritten.
        save_as(
            &dir,
            gateway::ModelList {
                ids: ids(&["openai/gpt-6-sol"]),
                verbosity: vec![],
            },
        );
        assert_eq!(supports("openai/gpt-6-sol"), false);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codex_catalog_builds_caches_and_falls_back_on_error() {
        let sample = br#"{"models":[
            {"slug":"second","display_name":"Second","priority":2,"context_window":100},
            {"slug":"first","display_name":"First","priority":1,"context_window":272000,"extra":"keep"}
        ]}"#;
        let built = build_codex_catalog(sample, "openai/gpt-6-sol").unwrap();
        let arr = built["models"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["slug"], "openai/gpt-6-sol");
        assert_eq!(arr[0]["display_name"], "openai/gpt-6-sol");
        assert_eq!(arr[0]["context_window"], 272000);
        assert_eq!(arr[0]["extra"], "keep");

        // Missing priority falls back to the first valid object.
        let no_prio =
            br#"{"models":[{"slug":"a","display_name":"A"},{"slug":"b","display_name":"B"}]}"#;
        let built2 = build_codex_catalog(no_prio, "claude-opus-5-5").unwrap();
        assert_eq!(built2["models"][0]["slug"], "claude-opus-5-5");

        // Unexpected shapes return None.
        for bad in [
            b"not json".as_slice(),
            b"{}",
            b"{\"models\":[]}",
            b"{\"models\":[{\"slug\":\"only-slug\"}]}",
        ] {
            assert!(build_codex_catalog(bad, "claude-opus-5-5").is_none());
        }

        // Explicit CLI model flag parsing: respects `--` and uses last value (Sec #4).
        assert_eq!(
            explicit_model(&["-m".into(), "a".into(), "-m".into(), "b".into()], true),
            Some("b")
        );
        assert_eq!(
            explicit_model(
                &["--model=a".into(), "--".into(), "--model=b".into()],
                false
            ),
            Some("a")
        );
        assert_eq!(
            explicit_model(&["exec".into(), "--".into(), "-m".into(), "x".into()], true),
            None
        );
        assert_eq!(explicit_model(&["-m".into()], true), Some(""));
        assert_eq!(explicit_model(&["-m".into(), "a".into()], false), None);

        // Non-UTF-8 config dir safely falls back to None (Sec #3).
        use std::os::unix::ffi::OsStrExt;
        let bad_dir = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/lolipoper-\xff"));
        assert!(
            prepare_codex_catalog(
                Path::new("/bin/sh"),
                bad_dir,
                "openai/gpt-6-sol",
                CODEX_PROBE_TIMEOUT
            )
            .is_none()
        );

        // End-to-end cache hit, multi-model isolation, corruption recovery, probe env, timeout, cap,
        // binary replacement + pruning, and failure fallback with fake codex.
        let dir = store::tests::tmpdir("codex-catalog");
        store::ensure_private_dir(&dir.join("shims")).unwrap();
        let fake = dir.join("fake-codex");
        let count_file = dir.join("calls");
        let env_log = dir.join("probe-env");
        let write_fake = |script: &str| {
            store::atomic_write(&fake, script.as_bytes(), 0o700).unwrap();
        };

        write_fake(&format!(
            "#!/bin/sh\nprintf x >> {}\nprintf 'PROBE=%s\\nCODEX_HOME=%s\\nPATH=%s\\n' \"$LOLIPOPER_CODEX_CATALOG_PROBE\" \"$CODEX_HOME\" \"$PATH\" > {}\ncat <<'EOF'\n{}\nEOF\n",
            sq(&count_file.to_string_lossy()),
            sq(&env_log.to_string_lossy()),
            std::str::from_utf8(sample).unwrap()
        ));

        // Seed legacy files to verify pruning.
        store::atomic_write(&dir.join("codex/catalog.json"), b"{}", 0o600).unwrap();
        store::atomic_write(&dir.join("codex/catalog.key"), b"old", 0o600).unwrap();

        // 1. Cold miss: runs fake codex once, writes 0600 catalog, sets probe guard & isolated CODEX_HOME.
        let p1 =
            prepare_codex_catalog(&fake, &dir, "openai/gpt-6-sol", CODEX_PROBE_TIMEOUT).unwrap();
        assert_eq!(
            fs::metadata(&p1).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 1);
        let probe_env = fs::read_to_string(&env_log).unwrap();
        assert!(probe_env.contains("PROBE=1\n"));
        assert!(probe_env.contains(&format!(
            "CODEX_HOME={}\n",
            dir.join("codex/probe-home").display()
        )));
        assert!(!dir.join("codex/catalog.json").exists());
        assert!(!dir.join("codex/catalog.key").exists());
        let j1: serde_json::Value = serde_json::from_slice(&fs::read(&p1).unwrap()).unwrap();
        assert_eq!(j1["models"][0]["slug"], "openai/gpt-6-sol");
        assert_eq!(j1["models"][0]["extra"], "keep");

        // 2. Hot cache hit (same binary + same model): does not invoke codex.
        let p2 =
            prepare_codex_catalog(&fake, &dir, "openai/gpt-6-sol", CODEX_PROBE_TIMEOUT).unwrap();
        assert_eq!(p1, p2);
        assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 1);

        // 3. Model switch (same binary + different model): distinct file, zero subprocesses, p1 intact (Sec #2).
        let p3 =
            prepare_codex_catalog(&fake, &dir, "claude-opus-5-5", CODEX_PROBE_TIMEOUT).unwrap();
        assert_ne!(p1, p3);
        assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 1);
        let j3: serde_json::Value = serde_json::from_slice(&fs::read(&p3).unwrap()).unwrap();
        assert_eq!(j3["models"][0]["slug"], "claude-opus-5-5");
        assert_eq!(j3["models"][0]["display_name"], "claude-opus-5-5");
        assert_eq!(j3["models"][0]["extra"], "keep");
        assert!(p1.is_file());

        // 4. Corrupt hot cache or symlink at catalog path: detected and rebuilt from base without calling codex.
        fs::write(&p1, b"corrupt{").unwrap();
        let p1_rebuilt =
            prepare_codex_catalog(&fake, &dir, "openai/gpt-6-sol", CODEX_PROBE_TIMEOUT).unwrap();
        assert_eq!(p1_rebuilt, p1);
        assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 1);
        assert!(catalog_matches_model(
            &fs::read(&p1).unwrap(),
            "openai/gpt-6-sol",
            false
        ));

        fs::remove_file(&p1).unwrap();
        std::os::unix::fs::symlink(&p3, &p1).unwrap();
        let p1_unlinked =
            prepare_codex_catalog(&fake, &dir, "openai/gpt-6-sol", CODEX_PROBE_TIMEOUT).unwrap();
        assert!(
            fs::symlink_metadata(&p1_unlinked)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert!(catalog_matches_model(
            &fs::read(&p1_unlinked).unwrap(),
            "openai/gpt-6-sol",
            false
        ));

        // 5. Binary upgraded (new inode/content) + rejects `--bundled` -> falls back to `debug models` and prunes old files.
        write_fake(&format!(
            "#!/bin/sh\nprintf x >> {}\nif [ \"$3\" = \"--bundled\" ]; then exit 2; fi\nprintf '%s' '{{\"models\":[{{\"slug\":\"v2\",\"display_name\":\"V2\",\"v\":2}}]}}'\n",
            sq(&count_file.to_string_lossy()),
        ));
        let p4 =
            prepare_codex_catalog(&fake, &dir, "claude-opus-5-5", CODEX_PROBE_TIMEOUT).unwrap();
        assert_ne!(p4, p3);
        assert!(!p1.exists());
        assert!(!p3.exists());
        assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 3);
        let j4: serde_json::Value = serde_json::from_slice(&fs::read(&p4).unwrap()).unwrap();
        assert_eq!(j4["models"][0]["v"], 2);

        // 6. Timeout enforcement: hanging binary is killed and returns None (Sec #1).
        write_fake("#!/bin/sh\nsleep 5\n");
        let t0 = std::time::Instant::now();
        assert!(
            prepare_codex_catalog(&fake, &dir, "claude-opus-5-5", Duration::from_millis(120))
                .is_none()
        );
        assert!(t0.elapsed() < Duration::from_secs(2));

        // 7. Oversized stdout (> 4 MiB) is rejected and returns None (Sec #1).
        write_fake("#!/bin/sh\ndd if=/dev/zero bs=1048576 count=5 2>/dev/null | tr '\\0' 'a'\n");
        assert!(
            prepare_codex_catalog(&fake, &dir, "claude-opus-5-5", CODEX_PROBE_TIMEOUT).is_none()
        );

        // 8. Binary fails or emits unexpected JSON -> returns None (does not reuse stale catalog).
        write_fake("#!/bin/sh\nexit 1\n");
        assert!(
            prepare_codex_catalog(&fake, &dir, "claude-opus-5-5", CODEX_PROBE_TIMEOUT).is_none()
        );
        write_fake("#!/bin/sh\necho '{\"unexpected\":true}'\n");
        assert!(
            prepare_codex_catalog(&fake, &dir, "claude-opus-5-5", CODEX_PROBE_TIMEOUT).is_none()
        );

        fs::remove_dir_all(dir).unwrap();
    }

    fn save_as(dir: &Path, list: gateway::ModelList) {
        store::write_json(&dir.join(LIST_FILE), &SavedList { fetch: None, list }).unwrap();
    }

    fn use_key(dir: &Path, id: &str) {
        let key = |id: &str| store::SavedKey {
            id: id.into(),
            label: id.into(),
            remote_key_id: None,
            project_id: None,
        };
        State {
            keys: vec![key("k1"), key("k2")],
            last: Some(id.into()),
            ..State::default()
        }
        .save(dir)
        .unwrap();
    }

    fn served(v: &[&str]) -> gateway::ModelList {
        gateway::ModelList {
            ids: ids(v),
            verbosity: Vec::new(),
        }
    }

    fn catalog(model: &str, providers: &[&str]) -> gateway::Providers {
        [(model.to_string(), ids(providers))].into()
    }

    /// Every file a refresh or a pick may write, to compare before and after.
    fn snapshot(dir: &Path) -> Vec<Option<Vec<u8>>> {
        PICK_FILES
            .iter()
            .chain(&OLD_LIST_FILES)
            .chain(&[LIST_FILE, "providers-cache.json"])
            .map(|f| fs::read(dir.join(f)).ok())
            .collect()
    }

    /// Writes under `dsh/` fail from here on, after pi's files were written.
    fn break_dsh(dir: &Path) {
        let _ = fs::remove_dir_all(dir.join("dsh"));
        std::os::unix::fs::symlink(dir.join("nowhere"), dir.join("dsh")).unwrap();
    }

    #[test]
    fn a_slower_older_fetch_never_replaces_a_newer_one() {
        let dir = store::tests::tmpdir("fetch-order");
        use_key(&dir, "k1");
        store::save_models(&dir, &pick("a")).unwrap();
        let lock = ModelsLock::wait(&dir).unwrap();
        let older = Fetch::begin("k1");
        std::thread::sleep(Duration::from_millis(2));
        let newer = Fetch::begin("k1");
        let (old, new) = (served(&["a", "old"]), served(&["a", "new"]));
        let (old_cat, new_cat) = (catalog("a", &["p1"]), catalog("a", &["p2"]));

        assert_eq!(
            save_model_list(&lock, &dir, &newer, &new).unwrap(),
            Saved::Yes(None)
        );
        assert_eq!(
            save_model_list(&lock, &dir, &older, &old).unwrap(),
            Saved::Newer
        );
        assert_eq!(
            save_providers(&lock, &dir, &newer, Some(&new_cat)).unwrap(),
            Saved::Yes(None)
        );
        assert_eq!(
            save_providers(&lock, &dir, &older, Some(&old_cat)).unwrap(),
            Saved::Newer
        );
        assert_eq!(SavedList::load(&dir).list.ids, new.ids);
        assert_eq!(pi_model_ids(&dir).unwrap(), new.ids);
        assert_eq!(dsh_patch_ids(&dir).unwrap().unwrap(), new.ids);
        assert_eq!(store::load_providers_cache(&dir), new_cat);

        // The clock was set back: a record from the future does not block refreshing.
        let future = Fetch {
            key_id: "k1".into(),
            began_ns: now_ns() + 3_600_000_000_000,
        };
        let mut last = SavedList::load(&dir);
        last.fetch = Some(future);
        store::write_json(&dir.join(LIST_FILE), &last).unwrap();
        assert_eq!(
            save_model_list(&lock, &dir, &Fetch::begin("k1"), &old).unwrap(),
            Saved::Yes(None)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_list_of_the_key_before_a_switch_is_neither_saved_nor_shown() {
        let dir = store::tests::tmpdir("fetch-key");
        use_key(&dir, "k1");
        store::save_models(&dir, &pick("a")).unwrap();
        let lock = ModelsLock::wait(&dir).unwrap();
        // Written by a version without the record: taken as it is.
        store::write_json(&dir.join("models-cache.json"), &["a"]).unwrap();
        assert_eq!(saved_list(&dir, "k1"), ids(&["a"]));

        let first = Fetch::begin("k1");
        save_model_list(&lock, &dir, &first, &served(&["a", "b"])).unwrap();
        let late = Fetch::begin("k1");
        use_key(&dir, "k2");
        let before = snapshot(&dir);
        assert_eq!(
            save_model_list(&lock, &dir, &late, &served(&["a", "k1-only"])).unwrap(),
            Saved::OtherKey
        );
        assert_eq!(
            save_providers(&lock, &dir, &first, Some(&catalog("a", &["p1"]))).unwrap(),
            Saved::OtherKey
        );
        assert!(snapshot(&dir) == before);
        assert!(saved_list(&dir, "k2").is_empty());

        // k2's own fetch is saved even if it began before k1's last one.
        let k2 = Fetch {
            key_id: "k2".into(),
            began_ns: first.began_ns - 1,
        };
        save_model_list(&lock, &dir, &k2, &served(&["c"])).unwrap();
        assert_eq!(saved_list(&dir, "k2"), ids(&["c"]));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_list_and_its_key_are_never_read_apart_and_a_switch_waits_for_a_save() {
        let dir = store::tests::tmpdir("one-file");
        use_key(&dir, "k1");
        let mut state = State::load(&dir).unwrap();

        // 0.6.1 wrote a plain array: shown until the user switches keys, and only until then.
        store::write_json(&dir.join("models-cache.json"), &["old/a"]).unwrap();
        store::write_json(&dir.join("verbosity-models.json"), &["old/a"]).unwrap();
        assert_eq!(SavedList::load(&dir).list.verbosity, ids(&["old/a"]));
        switch_key(&dir, &mut state, "k1").unwrap();
        assert_eq!(saved_list(&dir, "k1"), ids(&["old/a"]));
        switch_key(&dir, &mut state, "k2").unwrap();
        assert!(saved_list(&dir, "k2").is_empty());

        // While lists of two keys are saved in turn, a reader never sees the other key's.
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let seen = saved_list(&dir, "k2");
                    assert!(seen.is_empty() || seen == ["k2/m"], "{seen:?}");
                }
            });
            for key in ["k1", "k2"].repeat(8) {
                switch_key(&dir, &mut state, key).unwrap();
                let list = served(&[&format!("{key}/m")]);
                let lock = ModelsLock::wait(&dir).unwrap();
                save_model_list(&lock, &dir, &Fetch::begin(key), &list).unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        // The key does not change between a save's check and its writes.
        let saving = ModelsLock::wait(&dir).unwrap();
        std::thread::scope(|s| {
            let switch = s.spawn(|| switch_key(&dir, &mut state, "k1").unwrap());
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(State::load(&dir).unwrap().last.as_deref(), Some("k2"));
            drop(saving);
            switch.join().unwrap();
        });
        assert_eq!(State::load(&dir).unwrap().last.as_deref(), Some("k1"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn going_back_to_0_6_1_finds_the_list_of_this_version() {
        let dir = store::tests::tmpdir("back-to-061");
        use_key(&dir, "k1");
        let list = gateway::ModelList {
            ids: ids(&["a", "b"]),
            verbosity: ids(&["b"]),
        };
        let lock = ModelsLock::wait(&dir).unwrap();
        save_model_list(&lock, &dir, &Fetch::begin("k1"), &list).unwrap();
        // As `load_models_cache` and `load_verbosity_models` of 0.6.1 do.
        let read_061 = |f: &str| -> Vec<String> {
            serde_json::from_slice(&fs::read(dir.join(f)).unwrap_or_default()).unwrap_or_default()
        };
        assert_eq!(read_061("models-cache.json"), list.ids);
        assert_eq!(read_061("verbosity-models.json"), list.verbosity);

        // What 0.6.1 leaves there does not count once this version has its own file.
        store::write_json(&dir.join("models-cache.json"), &["c"]).unwrap();
        assert_eq!(saved_list(&dir, "k1"), list.ids);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pick_that_waited_gives_way_to_a_later_pick_or_key() {
        let dir = store::tests::tmpdir("late-pick");
        use_key(&dir, "k1");
        store::save_models(&dir, &pick("a")).unwrap();
        // The panel picks x and has to wait; the popup's y is saved first.
        let x = Pick::new(&dir, "k1", pick("x"));
        let lock = ModelsLock::wait(&dir).unwrap();
        assert!(Pick::new(&dir, "k1", pick("y")).apply(&lock, &dir).unwrap());
        assert!(!x.apply(&lock, &dir).unwrap());
        assert_eq!(store::load_models(&dir), pick("y"));

        let x = Pick::new(&dir, "k1", pick("x"));
        use_key(&dir, "k2");
        assert!(!x.apply(&lock, &dir).unwrap());
        assert_eq!(store::load_models(&dir), pick("y"));

        // The panel has not noticed the switch yet: x comes from the list of k1.
        assert!(!Pick::new(&dir, "k1", pick("x")).apply(&lock, &dir).unwrap());

        // Nothing changed while it waited.
        assert!(Pick::new(&dir, "k2", pick("x")).apply(&lock, &dir).unwrap());
        assert_eq!(store::load_models(&dir), pick("x"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_gone_provider_is_unpinned_only_from_the_pair_saved_now() {
        let dir = store::tests::tmpdir("unpin");
        use_key(&dir, "k1");
        let pinned = |m: &str, p: &str| Models {
            provider: Some(p.into()),
            ..pick(m)
        };
        let lock = ModelsLock::wait(&dir).unwrap();
        store::save_models(&dir, &pinned("m/x", "p1")).unwrap();
        let fetch = Fetch::begin("k1");
        save_model_list(&lock, &dir, &fetch, &served(&["m/x", "m/y"])).unwrap();
        // x lost p1, but the popup picked y on p2 before the catalog arrived.
        apply_models(&lock, &dir, &pinned("m/y", "p2")).unwrap();
        let mut now = catalog("m/x", &["p3"]);
        now.insert("m/y".into(), ids(&["p2", "p3"]));
        let saved = save_providers(&lock, &dir, &fetch, Some(&now)).unwrap();
        assert_eq!(saved, Saved::Yes(None));
        assert_eq!(store::load_models(&dir), pinned("m/y", "p2"));

        // Nobody picked anything else: back to auto, in every file.
        now.insert("m/y".into(), ids(&["p3"]));
        let saved = save_providers(&lock, &dir, &fetch, Some(&now)).unwrap();
        assert_eq!(saved, Saved::Yes(Some("p2".into())));
        assert_eq!(store::load_models(&dir), pick("m/y"));
        assert_eq!(pi_model_ids(&dir).unwrap(), ids(&["m/x", "m/y"]));
        assert!(
            !fs::read_to_string(dsh_patch_path(&dir))
                .unwrap()
                .contains("p2/")
        );

        // A model that is gone altogether keeps its pair: the user picks.
        store::save_models(&dir, &pinned("m/z", "p1")).unwrap();
        let saved = save_providers(&lock, &dir, &fetch, Some(&now)).unwrap();
        assert_eq!(saved, Saved::Yes(None));
        assert_eq!(store::load_models(&dir), pinned("m/z", "p1"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_denied_provider_is_unpinned_for_its_own_key_only() {
        let dir = store::tests::tmpdir("access");
        use_key(&dir, "k1");
        let pinned = |m: &str, p: &str| Models {
            provider: Some(p.into()),
            ..pick(m)
        };
        let lock = ModelsLock::wait(&dir).unwrap();
        store::save_models(&dir, &pinned("m/x", "deepinfra")).unwrap();
        let fetch = Fetch::begin("k1");
        save_model_list(&lock, &dir, &fetch, &served(&["m/x", "m/y"])).unwrap();
        let cat = catalog("m/x", &["alibaba", "deepinfra"]);
        assert_eq!(
            save_providers(&lock, &dir, &fetch, Some(&cat)).unwrap(),
            Saved::Yes(None)
        );
        let pi_default = || {
            store::read_json::<serde_json::Value>(&dir.join("pi/settings.json")).unwrap()
                ["defaultModel"]
                .clone()
        };
        let access = |f: &Fetch, m: &str, ps: &[&str]| Access::new(f.clone(), catalog(m, ps));

        // Allowed, or not known for this model: the pin stays.
        for a in [
            access(&fetch, "m/x", &["alibaba"]),
            access(&fetch, "m/y", &["deepinfra"]),
            Access::new(fetch.clone(), Default::default()),
        ] {
            assert_eq!(save_access(&lock, &dir, &a).unwrap(), Saved::Yes(None));
            assert_eq!(store::load_models(&dir), pinned("m/x", "deepinfra"));
            assert!(!a.denies("m/x", "deepinfra"));
            assert!(Access::load(&dir, "k1") == a && a.is_fresh());
        }

        // Denied: back to auto, in the harness files too.
        apply_models(&lock, &dir, &pinned("m/x", "deepinfra")).unwrap();
        assert_eq!(pi_default(), "deepinfra/m/x");
        let denied = access(&fetch, "m/x", &["deepinfra"]);

        // The pin cannot be taken out of every file: nothing is saved, the access neither.
        let patch = fs::read(dsh_patch_path(&dir)).unwrap();
        fs::write(dsh_patch_path(&dir), "broken").unwrap();
        let before = fs::read(dir.join(ACCESS_FILE)).unwrap();
        assert!(save_access(&lock, &dir, &denied).is_err());
        assert_eq!(fs::read(dir.join(ACCESS_FILE)).unwrap(), before);
        assert_eq!(store::load_models(&dir), pinned("m/x", "deepinfra"));
        fs::write(dsh_patch_path(&dir), patch).unwrap();

        assert_eq!(
            save_access(&lock, &dir, &denied).unwrap(),
            Saved::Yes(Some("deepinfra".into()))
        );
        assert_eq!(store::load_models(&dir), pick("m/x"));
        assert_eq!(pi_default(), "m/x");
        // Only what was asked about: a provider the catalog gains later is not known.
        assert!(denied.denies("m/x", "deepinfra") && !denied.denies("m/x", "new"));

        // Another panel, which has not seen this yet, cannot pin it any more.
        let pick_it = |p: &str| Pick::new(&dir, "k1", pinned("m/x", p));
        assert!(!pick_it("deepinfra").apply(&lock, &dir).unwrap());
        assert_eq!(store::load_models(&dir), pick("m/x"));
        assert_eq!(pi_default(), "m/x");
        assert!(pick_it("alibaba").apply(&lock, &dir).unwrap());

        // A later fetch that failed, even before its list was saved: old marks go, a pin stays.
        std::thread::sleep(Duration::from_millis(2));
        let failed = Access::new(Fetch::begin("k1"), Default::default());
        assert_eq!(save_access(&lock, &dir, &failed).unwrap(), Saved::Yes(None));
        assert!(!Access::load(&dir, "k1").denies("m/x", "deepinfra"));
        assert_eq!(store::load_models(&dir), pinned("m/x", "alibaba"));
        // The answer of the fetch before it comes too late.
        assert_eq!(save_access(&lock, &dir, &denied).unwrap(), Saved::Newer);

        // Another key: k1's answer is not used, and one that arrives late is not saved.
        use_key(&dir, "k2");
        assert_eq!(Access::load(&dir, "k2"), Access::default());
        assert!(!Access::load(&dir, "k2").is_fresh());
        let before = fs::read(dir.join(ACCESS_FILE)).unwrap();
        let late = Access::new(Fetch::begin("k1"), catalog("m/x", &["alibaba"]));
        assert_eq!(save_access(&lock, &dir, &late).unwrap(), Saved::OtherKey);
        assert_eq!(fs::read(dir.join(ACCESS_FILE)).unwrap(), before);

        // Kept too long to be trusted without asking again.
        let old = Access::new(
            Fetch {
                key_id: "k1".into(),
                began_ns: now_ns() - ACCESS_FRESH_NS - 1,
            },
            Default::default(),
        );
        assert!(!old.is_fresh());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_save_changes_nothing_and_drops_the_catalog_too() {
        let dir = store::tests::tmpdir("save-fails");
        use_key(&dir, "k1");
        let x = Models {
            provider: Some("p1".into()),
            ..pick("x")
        };
        store::save_models(&dir, &x).unwrap();
        let lock = ModelsLock::wait(&dir).unwrap();
        let first = Fetch::begin("k1");
        save_model_list(&lock, &dir, &first, &served(&["x"])).unwrap();
        save_providers(&lock, &dir, &first, Some(&catalog("x", &["p1"]))).unwrap();
        break_dsh(&dir);
        let before = snapshot(&dir);

        let next = Fetch::begin("k1");
        assert!(save_model_list(&lock, &dir, &next, &served(&["x", "y"])).is_err());
        assert!(snapshot(&dir) == before);
        let dropped = save_providers(&lock, &dir, &next, Some(&catalog("x", &["p9"])));
        assert_eq!(dropped.unwrap(), Saved::Newer);
        assert!(snapshot(&dir) == before);

        // At launch the model in use is gone, so y would be picked: not when saving fails.
        let failed = save_list(&dir, &Fetch::begin("k1"), &served(&["y"]), |prev| {
            launch_pick(prev, &ids(&["y"]))
        });
        assert!(failed.is_err());
        assert!(snapshot(&dir) == before);
        assert_eq!(store::load_models(&dir), x);

        // The catalog itself cannot be saved: an error, and the pin stays.
        fs::remove_file(dir.join("providers-cache.json")).unwrap();
        fs::create_dir(dir.join("providers-cache.json")).unwrap();
        assert!(save_providers(&lock, &dir, &first, Some(&catalog("x", &["p9"]))).is_err());
        assert_eq!(store::load_models(&dir), x);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_cannot_be_read_is_never_deleted_by_a_failed_save() {
        let dir = store::tests::tmpdir("unreadable");
        use_key(&dir, "k1");
        store::save_models(&dir, &pick("a")).unwrap();
        let settings = dir.join("pi").join("settings.json");
        store::atomic_write(&settings, b"{\"theme\":\"mine\"}", 0o600).unwrap();
        fs::set_permissions(&settings, fs::Permissions::from_mode(0o000)).unwrap();
        break_dsh(&dir);
        let failed = save_model_list(
            &ModelsLock::wait(&dir).unwrap(),
            &dir,
            &Fetch::begin("k1"),
            &served(&["a", "b"]),
        );
        assert!(failed.is_err());
        fs::set_permissions(&settings, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read(&settings).unwrap(), b"{\"theme\":\"mine\"}");
        assert!(!dir.join("pi").join("models.json").exists());

        // Halfway through: what was written goes back, and what cannot go back is named.
        fs::write(dir.join("a"), "old a").unwrap();
        fs::write(dir.join("b"), "old b").unwrap();
        let err = all_or_nothing(&dir, &["a", "b", "c"], || {
            fs::write(dir.join("a"), "new a")?;
            fs::write(dir.join("c"), "new c")?;
            fs::remove_file(dir.join("b"))?;
            fs::create_dir_all(dir.join("b").join("in the way"))?;
            Err("disk full".into())
        })
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("disk full; could not restore "), "{err}");
        assert!(err.contains("/b: "), "{err}");
        assert_eq!(fs::read(dir.join("a")).unwrap(), b"old a");
        assert!(!dir.join("c").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_panel_never_waits_for_the_lock() {
        let dir = store::tests::tmpdir("try-lock");
        let held = ModelsLock::wait(&dir).unwrap();
        assert!(ModelsLock::try_get(&dir).is_none());
        drop(held);
        // Another test's child process may hold a copy of the handle until it has started.
        let got = (0..200).find_map(|_| {
            std::thread::sleep(Duration::from_millis(10));
            ModelsLock::try_get(&dir)
        });
        assert!(got.unwrap().is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_fetched_list_reaches_pi_and_dsh_without_switching_the_model() {
        let dir = store::tests::tmpdir("save-list");
        let list = |v: &[&str]| gateway::ModelList {
            ids: ids(v),
            verbosity: ids(&["b"]),
        };
        let dsh_default = || {
            store::read_json::<serde_json::Value>(&dsh_patch_path(&dir)).unwrap()[1]["config"]
                ["model"]
                .clone()
        };
        let save = |dir: &Path, v: &[&str]| {
            save_model_list(
                &ModelsLock::wait(dir).unwrap(),
                dir,
                &Fetch::begin("k1"),
                &list(v),
            )
        };
        use_key(&dir, "k1");
        store::save_models(&dir, &pick("a")).unwrap();
        save(&dir, &["a", "b"]).unwrap();

        // Grew by one, lost the model in use: both lists follow, the choice stays.
        save(&dir, &["b", "c"]).unwrap();
        assert_eq!(SavedList::load(&dir).list.ids, ids(&["b", "c"]));
        assert_eq!(SavedList::load(&dir).list.verbosity, ids(&["b"]));
        assert_eq!(pi_model_ids(&dir).unwrap(), ids(&["b", "c"]));
        assert_eq!(dsh_patch_ids(&dir).unwrap().unwrap(), ids(&["b", "c"]));
        assert_eq!(store::load_models(&dir).active.as_deref(), Some("a"));
        assert_eq!(dsh_default(), "a");

        // Panels refreshing at once, with a pick in between, leave every file whole and equal.
        std::thread::scope(|s| {
            for i in 0..8 {
                let dir = &dir;
                let save = &save;
                s.spawn(move || {
                    if i == 4 {
                        apply_models(&ModelsLock::wait(dir).unwrap(), dir, &pick("c")).unwrap();
                    } else {
                        save(dir, &["b", "c", "d"]).unwrap();
                    }
                });
            }
        });
        assert_eq!(pi_model_ids(&dir).unwrap(), ids(&["b", "c", "d"]));
        assert_eq!(dsh_patch_ids(&dir).unwrap().unwrap(), ids(&["b", "c", "d"]));
        assert_eq!(dsh_default(), "c");

        // A dsh patch that cannot be read (a directory here) could not be put back either, so
        // nothing is written.
        fs::remove_file(dsh_patch_path(&dir)).unwrap();
        fs::create_dir(dsh_patch_path(&dir)).unwrap();
        assert!(save(&dir, &["z"]).is_err());
        assert_eq!(pi_model_ids(&dir).unwrap(), ids(&["b", "c", "d"]));
        assert_eq!(SavedList::load(&dir).list.ids, ids(&["b", "c", "d"]));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dsh_patch_lists_models_and_follows_active_model() {
        let dir = store::tests::tmpdir("dsh");
        let read = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(dsh_patch_path(&dir)).unwrap()).unwrap()
        };
        let all = ids(&["a", "b", "bad id"]);
        write_dsh(&dir, &all, &pick("b")).unwrap();
        let p = read();
        let prov = &p[0]["config"]["providers"]["lolipop"];
        assert_eq!(p[0]["id"], "llm-pi-ai");
        assert_eq!(prov["apiKeyEnv"], "LOLIPOP_API_KEY");
        assert_eq!(prov["api"], "openai-completions");
        assert_eq!(prov["baseURL"], format!("{}/v1", gateway::base_url()));
        assert_eq!(prov["compat"]["maxTokensField"], "max_tokens");
        assert_eq!(prov["compat"]["supportsStore"], false);
        assert_eq!(
            prov["models"],
            serde_json::json!([{"id":"a","maxTokens":8192},{"id":"b","maxTokens":8192}])
        );
        assert_eq!(
            p[1],
            serde_json::json!({"id":"agent-default-model","config":{"provider":"lolipop","model":"b"}})
        );
        // A model the gateway dropped stays the default: dsh reports it instead of quietly
        // running another one.
        write_dsh(&dir, &all, &pick("gone")).unwrap();
        assert_eq!(read()[1]["config"]["model"], "gone");

        // A pick keeps the patch's own model list (no models cache needed).
        let m = Models {
            active: Some("b".into()),
            provider: None,
            fetched: true,
        };
        apply_models(&ModelsLock::wait(&dir).unwrap(), &dir, &m).unwrap();
        assert_eq!(read()[1]["config"]["model"], "b");
        assert_eq!(
            read()[0]["config"]["providers"]["lolipop"]["models"][1]["id"],
            "b"
        );

        // A list refresh right after a pick (panel memory still on "a") keeps the pick.
        sync_dsh(&dir, Some(&ids(&["a", "b", "c"]))).unwrap();
        assert_eq!(read()[1]["config"]["model"], "b");
        assert_eq!(
            read()[0]["config"]["providers"]["lolipop"]["models"][2]["id"],
            "c"
        );

        // `dsh web` saved settings: it rewrites its home patch as block YAML. A later pick
        // still updates lolipoper's overlay, and the home patch is left as dsh wrote it.
        let home = dir.join("dsh").join("cordis.patch.yml");
        let web = "- id: agent-default-model\n  config:\n    provider: lolipop\n    model: a\n";
        fs::write(&home, web).unwrap();
        let m = Models {
            active: Some("c".into()),
            provider: None,
            fetched: true,
        };
        apply_models(&ModelsLock::wait(&dir).unwrap(), &dir, &m).unwrap();
        assert_eq!(read()[1]["config"]["model"], "c");
        assert_eq!(fs::read_to_string(&home).unwrap(), web);

        // An unreadable overlay is an error, not a silent no-op, and is left alone.
        // Picking another model then saves nothing, so no harness moves on alone.
        fs::write(dsh_patch_path(&dir), "garbage").unwrap();
        assert!(sync_dsh(&dir, None).is_err());
        let other = Models {
            active: Some("a".into()),
            provider: None,
            fetched: true,
        };
        assert!(apply_models(&ModelsLock::wait(&dir).unwrap(), &dir, &other).is_err());
        assert_eq!(store::load_models(&dir), m);
        let pi: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("pi").join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(pi["defaultModel"], "c");
        assert_eq!(fs::read_to_string(dsh_patch_path(&dir)).unwrap(), "garbage");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pi_files_include_max_tokens_and_repair_stale_base_url() {
        let dir = store::tests::tmpdir("pi");
        let read = |f: &str| -> serde_json::Value {
            serde_json::from_slice(&fs::read(dir.join("pi").join(f)).unwrap()).unwrap()
        };
        write_pi(
            &dir,
            &ids(&["a", "claude-a", "claude-b"]),
            &pick("claude-a"),
        )
        .unwrap();
        assert_eq!(read("settings.json")["defaultModel"], "claude-a");
        assert_eq!(
            read("models.json")["providers"]["lolipop"]["models"][0]["maxTokens"],
            8192
        );

        // Simulate a stale debug baseUrl in pi/models.json and verify ensure_pi_base_url repairs it (S-12).
        let mut stale = read("models.json");
        stale["providers"]["lolipop"]["baseUrl"] = "http://127.0.0.1:9999/v1".into();
        store::write_json(&dir.join("pi").join("models.json"), &stale).unwrap();
        ensure_pi_base_url(&dir);
        assert_eq!(
            read("models.json")["providers"]["lolipop"]["baseUrl"],
            format!("{}/v1", gateway::base_url())
        );

        let m = Models {
            active: Some("claude-b".into()),
            provider: None,
            fetched: true,
        };
        apply_models(&ModelsLock::wait(&dir).unwrap(), &dir, &m).unwrap();
        assert_eq!(store::load_models(&dir), m);
        assert_eq!(read("settings.json")["defaultModel"], "claude-b");
        assert!(!dir.join("state.json").exists());
        assert!(
            apply_models(
                &ModelsLock::wait(&dir).unwrap(),
                &dir,
                &Models {
                    active: Some("gpt\ninjected".into()),
                    provider: None,
                    fetched: true,
                }
            )
            .is_err()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn herdr_config_keeps_herdr_settings_and_adds_panels() {
        let first = herdr_config("", "/x/shell", "/x/me", "/x/dir").unwrap();
        assert_eq!(first.matches("width = \"90%\"").count(), 2);
        assert_eq!(first.matches("height = \"85%\"").count(), 2);
        assert!(first.contains("manifest_check = false"));
        assert!(first.contains("new_cwd = \"home\""));
        assert!(first.contains("detach = \"prefix+d\""));
        assert!(first.contains("help = \"prefix+shift+h\""));
        assert_eq!(first.matches("prefix+m").count(), 1);
        assert_eq!(first.matches("prefix+i").count(), 1);
        assert_eq!(first.matches("prefix+?").count(), 1);
        assert_eq!(first.matches("prefix+q").count(), 1);

        // User-edited `new_cwd`, non-conflicting `detach`/`help`, and custom `[theme]` must be preserved.
        let customized = first
            .replace("new_cwd = \"home\"", "new_cwd = \"follow\"")
            .replace("detach = \"prefix+d\"", "detach = \"ctrl+alt+d\"")
            .replace("help = \"prefix+shift+h\"", "help = \"prefix+f1\"");
        let herdr = format!("{customized}\n[theme]\nname = \"catppuccin\"\n");
        let next = herdr_config(&herdr, "/y/shell", "/y/me", "/y/dir").unwrap();
        assert!(next.contains("name = \"catppuccin\""));
        assert!(next.contains("new_cwd = \"follow\""));
        assert!(!next.contains("new_cwd = \"home\""));
        assert!(next.contains("detach = \"ctrl+alt+d\""));
        assert!(next.contains("help = \"prefix+f1\""));
        assert_eq!(next.matches("prefix+m").count(), 1);
        assert_eq!(next.matches("prefix+i").count(), 1);
        assert_eq!(next.matches("prefix+?").count(), 1);
        assert_eq!(next.matches("prefix+q").count(), 1);
        assert_eq!(next.matches("status-line").count(), 1);

        // Colliding defaults (`detach = "prefix+q"`, `help = "prefix+?"`) are migrated cleanly.
        let colliding = "[keys]\ndetach = \"prefix+q\"\nhelp = \"prefix+?\"\n";
        let migrated = herdr_config(colliding, "/y/shell", "/y/me", "/y/dir").unwrap();
        assert!(migrated.contains("detach = \"prefix+d\""));
        assert!(migrated.contains("help = \"prefix+shift+h\""));
    }

    #[test]
    fn unverified_herdr_binary_is_refused() {
        let dir = store::tests::tmpdir("unverified-herdr");
        let bin = herdr_bin_path(&dir);
        store::atomic_write(&bin, b"#!/bin/sh\necho tampered\n", 0o700).unwrap();
        assert!(!has_verified_herdr(&dir));
        assert!(!is_session_running(&dir));
        assert!(stop_session(&dir).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn intentional_stop_marker_roundtrip() {
        let dir = store::tests::tmpdir("stop-marker");
        let marker = intentional_stop_path(&dir);
        assert!(!consume_intentional_stop(&dir));

        store::atomic_write(&marker, store::now_unix().to_string().as_bytes(), 0o600).unwrap();
        assert!(consume_intentional_stop(&dir));
        assert!(!marker.exists());
        assert!(!consume_intentional_stop(&dir));

        let stale = store::now_unix().saturating_sub(60).to_string();
        store::atomic_write(&marker, stale.as_bytes(), 0o600).unwrap();
        assert!(!consume_intentional_stop(&dir));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn status_line_formats_all_states() {
        use unicode_width::UnicodeWidthStr;
        let ok = StatusCache {
            key_id: "k1".into(),
            label: "dev-project-key".into(),
            info: Some(KeyInfo {
                label: "dev-project-key".into(),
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
        let ja = format_status_line(Some(&ok), "dev-project-key", true);
        let en = format_status_line(Some(&ok), "dev-project-key", false);
        assert_eq!(ja, "dev-pro⋯ · 残 ¥3,750 · ^B ? ヘルプ");
        assert_eq!(en, "dev-pro⋯ · ¥3,750 left · ^B ? help");
        assert!(
            ja.width() <= 35,
            "must fit 80x24 tab bar: {ja} ({})",
            ja.width()
        );
        assert!(
            en.width() <= 35,
            "must fit 80x24 tab bar: {en} ({})",
            en.width()
        );
        assert_eq!(
            format_status_line(None, "dev-key", true),
            "lolipoper · 取得中… · ^B ? ヘルプ"
        );
        assert_eq!(
            format_status_line(None, "dev-key", false),
            "lolipoper · loading… · ^B ? help"
        );
    }

    #[test]
    fn panes_get_the_users_xdg_and_herdr_config_back() {
        let lines = restore_env(|k| (k == "XDG_CONFIG_HOME").then(|| "/u/c'x".into()));
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!("{lines}env"))
            .env("XDG_CONFIG_HOME", "/lolipoper")
            .env("XDG_STATE_HOME", "/lolipoper/state")
            .env("HERDR_CONFIG_PATH", "/lolipoper/herdr/config.toml")
            .output()
            .unwrap();
        let env = String::from_utf8(out.stdout).unwrap();
        assert!(env.lines().any(|l| l == "XDG_CONFIG_HOME=/u/c'x"));
        assert!(!env.lines().any(|l| l.starts_with("XDG_STATE_HOME=")));
        assert!(!env.lines().any(|l| l.starts_with("HERDR_CONFIG_PATH=")));
    }

    #[test]
    fn shell_resolution_and_elvish_no_login_flag() {
        let dir = store::tests::tmpdir("shell-resolve");
        let sh = resolve_user_shell(&dir, Some("/nonexistent/broken/shell"));
        assert!(is_executable_file(Path::new(&sh)));
        let elvish = write_shell_rc_and_exec(&dir, "/usr/bin/elvish").unwrap();
        assert!(!elvish.contains(" -l"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn quoting_roundtrips_via_toml_edit() {
        assert_eq!(sq("a'b"), r"'a'\''b'");
        let lit = toml_str("a\"b\\c\nd");
        let doc: toml_edit::DocumentMut = format!("x = {lit}\n").parse().unwrap();
        assert_eq!(doc["x"].as_str(), Some("a\"b\\c\nd"));
    }

    #[test]
    fn sidebar_plugin_manifest_parses_and_covers_startup_and_new_tabs() {
        let manifest = sidebar_plugin_manifest("/x/bin/lolipoper", "/x/lolipoper");
        let doc: toml_edit::DocumentMut = manifest.parse().unwrap();
        assert_eq!(doc["id"].as_str(), Some("lolipoper.sidebar"));
        assert_eq!(doc["min_herdr_version"].as_str(), Some(HERDR_VERSION));
        let events = doc["events"].as_array_of_tables().unwrap();
        assert_eq!(events.len(), 2);
        let names: Vec<&str> = events
            .iter()
            .filter_map(|e| e.get("on").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(names, ["tab.created", "workspace.created"]);
        for event in events.iter() {
            let cmd: Vec<&str> = event["command"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            assert_eq!(
                cmd,
                ["/x/bin/lolipoper", "--dir", "/x/lolipoper", "ensure-panel"]
            );
        }
        let startup = doc["startup"].as_array_of_tables().unwrap();
        assert_eq!(startup.len(), 1);
        assert_eq!(
            startup.get(0).unwrap()["command"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>(),
            ["/x/bin/lolipoper", "--dir", "/x/lolipoper", "ensure-panel"]
        );
    }

    #[test]
    fn snapshot_finds_every_tab_across_workspaces() {
        let snap = serde_json::json!({
            "focused_workspace_id": "w2",
            "focused_tab_id": "w2:t1",
            "focused_pane_id": "w2:p2",
            "tabs": [
                { "tab_id": "w1:t1", "workspace_id": "w1", "focused": false },
                { "tab_id": "w2:t1", "workspace_id": "w2", "focused": true }
            ],
            "layouts": [
                {
                    "tab_id": "w1:t1",
                    "focused_pane_id": "w1:p1",
                    "area": { "width": 120, "height": 40 }
                },
                {
                    "tab_id": "w2:t1",
                    "focused_pane_id": "w2:p2",
                    "area": { "width": 189, "height": 56 }
                }
            ],
            "panes": [
                { "pane_id": "w1:p1", "tab_id": "w1:t1" },
                { "pane_id": "w1:p2", "tab_id": "w1:t1", "label": "lolipoper" },
                { "pane_id": "w2:p1", "tab_id": "w2:t1" },
                { "pane_id": "w2:p2", "tab_id": "w2:t1" }
            ]
        });
        let parsed = parse_snapshot(&snap).unwrap();
        assert_eq!(parsed.tabs.len(), 2);
        let focused = parsed.focused_tab().unwrap();
        assert_eq!(focused.tab_id, "w2:t1");
        assert_eq!(focused.area_w, 189);
        assert_eq!(focused.anchor_pane.as_deref(), Some("w2:p2"));
        assert!(focused.panels.is_empty());
        let other = parsed.tabs.iter().find(|t| t.tab_id == "w1:t1").unwrap();
        assert_eq!(other.area_w, 120);
        assert_eq!(other.anchor_pane.as_deref(), Some("w1:p1"));
        assert_eq!(other.panels, ["w1:p2"]);
    }

    #[test]
    fn hidden_panel_state_roundtrips() {
        let dir = store::tests::tmpdir("hidden-panels");
        assert!(load_hidden_panels(&dir).is_empty());
        set_tab_hidden(&dir, "w1:t1", true).unwrap();
        assert!(load_hidden_panels(&dir).contains("w1:t1"));
        set_tab_hidden(&dir, "w1:t1", false).unwrap();
        assert!(load_hidden_panels(&dir).is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_panel_ensure_adds_to_all_visible_tabs_but_respects_toggle_off() {
        let dir = store::tests::tmpdir("ensure-tabs");
        let herdr = herdr_bin_path(&dir);
        fs::create_dir_all(herdr.parent().unwrap()).unwrap();
        let log = dir.join("calls.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n  *' pane split '*) printf '%s\\n' '{{\"result\":{{\"pane\":{{\"pane_id\":\"w1:p9\"}}}}}}' ;;\nesac\n",
            log.display()
        );
        store::atomic_write(&herdr, script.as_bytes(), 0o700).unwrap();
        let snap = parse_snapshot(&serde_json::json!({
            "focused_tab_id": "w1:t1",
            "tabs": [
                { "tab_id": "w1:t1", "focused": true },
                { "tab_id": "w2:t1", "focused": false }
            ],
            "layouts": [
                { "tab_id": "w1:t1", "focused_pane_id": "w1:p1", "area": { "width": 189 } },
                { "tab_id": "w2:t1", "focused_pane_id": "w2:p1", "area": { "width": 189 } }
            ],
            "panes": [
                { "pane_id": "w1:p1", "tab_id": "w1:t1" },
                { "pane_id": "w2:p1", "tab_id": "w2:t1" }
            ]
        }))
        .unwrap();
        set_tab_hidden(&dir, "w2:t1", true).unwrap();
        ensure_missing_panels(&dir, &snap).unwrap();
        let calls = fs::read_to_string(&log).unwrap();
        assert!(
            calls.contains("pane split w1:p1 --direction right"),
            "{calls}"
        );
        assert!(calls.contains("pane rename w1:p9 lolipoper"), "{calls}");
        assert!(!calls.contains("pane split w2:p1"), "{calls}");

        // A hidden tab can be opened again, and closed tabs are pruned from state.
        set_tab_hidden(&dir, "w2:t1", false).unwrap();
        set_tab_hidden(&dir, "w3:t1", true).unwrap();
        ensure_missing_panels(&dir, &snap).unwrap();
        let hidden = load_hidden_panels(&dir);
        assert!(!hidden.contains("w2:t1"));
        assert!(!hidden.contains("w3:t1"));
        let calls = fs::read_to_string(&log).unwrap();
        assert!(
            calls.contains("pane split w2:p1 --direction right"),
            "{calls}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn process_info_rev_and_harness_detection() {
        let mk = |shell_pid: u64, procs: serde_json::Value| {
            serde_json::json!({
                "result": { "process_info": { "shell_pid": shell_pid, "foreground_processes": procs } }
            })
        };
        assert!(process_info_matches_rev(
            &mk(
                100,
                serde_json::json!([{ "pid": 200, "name": "lolipoper", "argv": ["lolipoper", "panel", "sidebar", "--rev=abcdef012345"] }])
            ),
            "--rev=abcdef012345"
        ));
        assert!(!process_info_matches_rev(
            &mk(
                100,
                serde_json::json!([{ "pid": 200, "name": "lolipoper", "argv": ["lolipoper", "panel", "status", "--rev=abcdef012345"] }])
            ),
            "--rev=abcdef012345"
        ));
        assert!(!process_info_matches_rev(
            &mk(
                100,
                serde_json::json!([{ "pid": 200, "name": "lolipoper", "argv": ["lolipoper", "panel", "sidebar"] }])
            ),
            "--rev=abcdef012345"
        ));

        // Shell only in foreground -> no harness detected, shell return confirmed.
        let shell_only = mk(
            100,
            serde_json::json!([{ "pid": 100, "name": "zsh", "argv": ["-zsh"] }]),
        );
        assert_eq!(
            detect_harness_in_process_info(&shell_only, Some(HarnessKind::Claude)),
            None
        );
        assert!(is_shell_returned(&shell_only));

        // Missing, empty, or subshell (pid != shell_pid) -> NEVER treated as shell returned (Sec #2).
        assert!(!is_shell_returned(&serde_json::json!({})));
        assert!(!is_shell_returned(&mk(100, serde_json::json!([]))));
        let subshell = mk(
            100,
            serde_json::json!([{ "pid": 999, "name": "sh", "argv": ["sh", "-c", "sleep 10"] }]),
        );
        assert!(!is_shell_returned(&subshell));
        let no_shell_pid = serde_json::json!({
            "result": { "process_info": { "foreground_processes": [{ "pid": 100, "name": "zsh" }] } }
        });
        assert!(!is_shell_returned(&no_shell_pid));

        // Unrelated processes mentioning claude/codex/pi in args -> NEVER misdetected (Sec #1).
        for (name, argv) in [
            ("vim", vec!["vim", "claude"]),
            ("ssh", vec!["ssh", "pi"]),
            ("git", vec!["git", "checkout", "codex-fix"]),
            ("python3", vec!["python3", "scripts/pi"]),
        ] {
            let p = mk(
                100,
                serde_json::json!([{ "pid": 250, "name": name, "argv": argv }]),
            );
            assert_eq!(
                detect_harness_in_process_info(&p, Some(HarnessKind::Claude)),
                None,
                "must not misdetect {name} {argv:?}"
            );
        }

        // Non-interactive batch runs -> excluded (Sec #1).
        for (name, argv) in [
            ("claude", vec!["claude", "-p", "hi"]),
            ("codex", vec!["codex", "exec", "hi"]),
            ("node", vec!["node", "/usr/local/bin/pi", "-p", "hi"]),
        ] {
            let p = mk(
                100,
                serde_json::json!([{ "pid": 251, "name": name, "argv": argv }]),
            );
            assert_eq!(detect_harness_in_process_info(&p, None), None);
        }

        // Pane ID validation (Sec #5).
        assert!(is_valid_pane_id("w1:p1"));
        assert!(!is_valid_pane_id("--pane"));
        assert!(!is_valid_pane_id("w1 p1"));

        // Claude version binary with /claude/versions/ in argv0 -> detected, shell NOT returned.
        let claude_proc = mk(
            100,
            serde_json::json!([{
                "pid": 201,
                "name": "2.1.341",
                "argv": ["/Users/u/.local/share/claude/versions/2.1.341", "--model", "claude-opus-5-5"]
            }]),
        );
        assert_eq!(
            detect_harness_in_process_info(&claude_proc, None),
            Some(HarnessKind::Claude)
        );
        assert!(!is_shell_returned(&claude_proc));

        // pi running under node -> detected via argv[1], shell NOT returned.
        let pi_proc = mk(
            100,
            serde_json::json!([{
                "pid": 202,
                "name": "node",
                "argv": ["node", "/usr/local/bin/pi"]
            }]),
        );
        assert_eq!(
            detect_harness_in_process_info(&pi_proc, None),
            Some(HarnessKind::Pi)
        );
        assert!(!is_shell_returned(&pi_proc));

        // Codex native binary -> detected, shell NOT returned.
        let codex_proc = mk(
            100,
            serde_json::json!([{
                "pid": 203,
                "name": "codex-aarch64-apple-darwin",
                "argv": ["codex", "-m", "claude-sonnet-5-5"]
            }]),
        );
        assert_eq!(
            detect_harness_in_process_info(&codex_proc, None),
            Some(HarnessKind::Codex)
        );
        assert!(!is_shell_returned(&codex_proc));
    }
}
