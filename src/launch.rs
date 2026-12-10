//! Starting herdr, right-side panels, status-line, shell wrapper, and CLI shims.

use crate::gateway::{self, BudgetState, ExpiryState, GatewayError};
use crate::store::{self, Models, State, StatusCache};
use crate::tui::{truncate_width, yen};
use crate::{Result, SecretString, is_ja, t};
use sha2::{Digest, Sha256};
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

pub const CLIS: [&str; 3] = ["claude", "codex", "pi"];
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
        fetched: !ids.is_empty(),
    }
}

pub fn is_claude_model(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.starts_with("claude-") || lower.starts_with("anthropic/")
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

fn ensure_herdr(dir: &Path) -> Result<PathBuf> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let (asset, sha) = herdr_asset(os, arch).ok_or(format!("unsupported platform: {os}/{arch}"))?;
    let bin = herdr_bin_path(dir);
    if sha256_file(&bin).is_ok_and(|got| got == sha) {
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
    ensure_pi_base_url(dir);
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
    store::atomic_write(&config, new_cfg.as_bytes(), 0o600)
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

/// Writes `pi/models.json` (with `maxTokens: 8192`, P1-7) and ensures `pi/settings.json`
/// has a valid default model.
pub fn write_pi(dir: &Path, ids: &[String], default: Option<&str>) -> Result<()> {
    let pi = dir.join("pi");
    let me = dir.join("bin").join("lolipoper");
    let models: Vec<_> = ids
        .iter()
        .filter(|id| gateway::is_valid_model_id(id))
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
    store::write_json(&pi.join("models.json"), &json)?;
    if let Some(m) = default
        .filter(|m| gateway::is_valid_model_id(m))
        .or(ids.first().map(String::as_str))
    {
        write_pi_default(dir, m, Some(ids))?;
    }
    Ok(())
}

/// Applies the single active model strictly inside `~/.config/lolipoper/`
/// (`models-state.json` + `pi/settings.json`). Never touches `~/.claude`, `~/.codex`, `~/.pi`, or `state.json`.
pub fn apply_models(dir: &Path, models: &Models) -> Result<()> {
    if let Some(id) = models.active.as_deref()
        && !gateway::is_valid_model_id(id)
    {
        return Err(format!("invalid model id: {id}").into());
    }
    store::save_models(dir, models)?;
    if let Some(id) = models.active.as_deref() {
        write_pi_default(dir, id, None)?;
    }
    Ok(())
}

pub fn prepare_models(dir: &Path, key_id: &str) -> std::result::Result<(), GatewayError> {
    let key = store::get_secret_gateway(dir, key_id)?;
    let ids = gateway::models(&gateway::base_url(), &key)?;
    let _ = store::save_models_cache(dir, &ids);
    let picked = pick_models(&ids);
    let prev = store::load_models(dir);
    let kept = prev
        .active
        .filter(|m| gateway::is_valid_model_id(m) && ids.iter().any(|x| x == m));
    let merged = Models {
        active: kept.or(picked.active),
        fetched: !ids.is_empty(),
    };
    let _ = store::save_models(dir, &merged);
    let _ = write_pi(dir, &ids, merged.active.as_deref());
    Ok(())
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
    let herdr = herdr_bin_path(dir);
    Err(wrap_exec_error(herdr_cli(dir).exec(), &herdr))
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

struct SnapInfo {
    area_w: u64,
    anchor_pane: Option<String>,
    tab_panels: Vec<String>,
    all_panels: Vec<String>,
}

fn is_panel_pane(p: &serde_json::Value) -> bool {
    p.get("label")
        .and_then(|l| l.as_str())
        .is_some_and(|l| l == PANEL_SIDEBAR_LABEL || LEGACY_PANEL_LABELS.contains(&l))
}

fn inspect_snapshot_json(dir: &Path) -> Option<serde_json::Value> {
    let out = herdr_cli(dir)
        .args(["api", "snapshot"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn inspect_snapshot(dir: &Path) -> Option<SnapInfo> {
    let v = inspect_snapshot_json(dir)?;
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
        anchor_pane,
        tab_panels,
        all_panels,
    })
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

fn split_sidebar(dir: &Path, anchor_pane: &str, area_w: u64) -> Option<String> {
    let ratio = if area_w <= 60 {
        "0.50"
    } else if area_w < 90 {
        "0.58"
    } else {
        "0.68"
    };
    let out = herdr_cli(dir)
        .args([
            "pane",
            "split",
            anchor_pane,
            "--direction",
            "right",
            "--ratio",
            ratio,
            "--env",
            "LOLIPOPER_PANE=sidebar",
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
    herdr_ok(dir, &["pane", "rename", &new_id, PANEL_SIDEBAR_LABEL]);
    Some(new_id)
}

/// `lolipoper ensure-panel`: idempotently adds the unified right-side `lolipoper` sidebar pane
/// to the initial tab, replacing stale or older-version panes after upgrades/restarts.
pub fn ensure_panel(dir: &Path) -> Result<()> {
    for _ in 0..35 {
        if inspect_snapshot(dir).is_some() {
            // Brief settle so the attaching client reports its real viewport area instead of headless 120x40.
            std::thread::sleep(Duration::from_millis(300));
            let Some(snap) = inspect_snapshot(dir) else {
                return Ok(());
            };
            if snap.area_w == 0 {
                continue;
            }
            let had_panels = !snap.all_panels.is_empty();
            if had_panels {
                let rev_flag = sha256_file(&dir.join("bin").join("lolipoper"))
                    .ok()
                    .and_then(|h| h.get(..12).map(|s| format!("--rev={s}")));
                if let Some(flag) = rev_flag.as_deref()
                    && snap.all_panels.len() == 1
                    && pane_runs_current_lolipoper(dir, &snap.all_panels[0], flag)
                {
                    return Ok(());
                }
                close_panes(dir, &snap.all_panels);
            }
            if snap.area_w >= AUTO_PANEL_MIN_AREA_WIDTH
                && let Some(anchor) = snap.anchor_pane.as_deref()
            {
                let _ = split_sidebar(dir, anchor, snap.area_w);
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

/// `lolipoper toggle-panel` (`Ctrl+B i`): toggles the right-side sidebar pane in the active tab.
pub fn toggle_panel(dir: &Path) -> Result<()> {
    let Some(snap) = inspect_snapshot(dir) else {
        return Ok(());
    };
    if !snap.tab_panels.is_empty() {
        close_panes(dir, &snap.tab_panels);
    } else if let Some(anchor) = snap.anchor_pane.as_deref() {
        let _ = split_sidebar(dir, anchor, snap.area_w);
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

/// 2-layer detection of running harnesses across all non-panel panes in the `lolipoper` session:
/// Layer 1: `herdr api snapshot` (`agents` + `panes` + `tabs` + `workspaces`)
/// Layer 2: `herdr pane process-info --pane <pane_id>` to verify foreground execution and catch `pi`.
pub fn detect_running_harnesses(dir: &Path) -> Vec<RunningHarness> {
    let Some(snap_v) = inspect_snapshot_json(dir) else {
        return Vec::new();
    };
    let Some(snap) = snap_v
        .pointer("/result/snapshot")
        .or_else(|| snap_v.get("result"))
    else {
        return Vec::new();
    };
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
    let Some(snap_v) = inspect_snapshot_json(dir) else {
        return Err("snapshot_failed");
    };
    let Some(snap) = snap_v
        .pointer("/result/snapshot")
        .or_else(|| snap_v.get("result"))
    else {
        return Err("snapshot_failed");
    };
    let (hint, live_status) = pane_agent_from_snapshot(snap, &target.pane_id);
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
    let Some(c) = cache else {
        return format!("lolipoper · {}", s("取得中…", "loading…"));
    };
    let name = truncate_width(
        if c.label.is_empty() {
            fallback_label
        } else {
            &c.label
        },
        16,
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
    format!("{name} · {detail}")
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

fn args_specify_model(args: &[String], allow_short_m: bool) -> bool {
    args.iter().any(|a| {
        a == "--model"
            || a.starts_with("--model=")
            || (allow_short_m && (a == "-m" || a.starts_with("-m=")))
    })
}

const CODEX_STRIP_ENVS: [&str; 3] = ["OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_API_KEY"];

fn explicit_codex_model(args: &[String]) -> Option<&str> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let val = a
            .strip_prefix("--model=")
            .or_else(|| a.strip_prefix("-m="))
            .or_else(|| {
                matches!(a.as_str(), "--model" | "-m")
                    .then(|| it.next().map(String::as_str))
                    .flatten()
            });
        if let Some(v) = val.filter(|s| !s.is_empty()) {
            return Some(v);
        }
    }
    None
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

/// Generates (or reuses cached) Codex `model_catalog_json` for `model_id` under
/// `<dir>/codex/catalog.json` (0600). Returns `None` on any failure so Codex still launches.
fn prepare_codex_catalog(real: &Path, dir: &Path, model_id: &str) -> Option<PathBuf> {
    if !gateway::is_valid_model_id(model_id) {
        return None;
    }
    let codex_dir = dir.join("codex");
    let catalog_path = codex_dir.join("catalog.json");
    let key_path = codex_dir.join("catalog.key");
    let canon = fs::canonicalize(real).ok()?;
    let meta = fs::metadata(&canon).ok()?;
    let fp = format!(
        "{}:{}:{}:{}.{}",
        canon.to_string_lossy(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    );
    let cached = fs::read_to_string(&key_path).ok();
    let same_bin = cached
        .as_deref()
        .and_then(|s| s.rsplit_once('\n'))
        .filter(|(k, _)| *k == fp);
    if let Some((_, cached_model)) = same_bin
        && cached_model == model_id
        && catalog_path.is_file()
    {
        return Some(catalog_path);
    }

    let catalog = same_bin
        .and_then(|_| fs::read(&catalog_path).ok())
        .and_then(|b| build_codex_catalog(&b, model_id))
        .or_else(|| {
            [
                ["debug", "models", "--bundled"].as_slice(),
                &["debug", "models"],
            ]
            .into_iter()
            .find_map(|args| {
                let mut cmd = Command::new(real);
                for var in CODEX_STRIP_ENVS {
                    cmd.env_remove(var);
                }
                let out = cmd
                    .args(args)
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .ok()?;
                out.status
                    .success()
                    .then(|| build_codex_catalog(&out.stdout, model_id))
                    .flatten()
            })
        })?;
    store::write_json(&catalog_path, &catalog).ok()?;
    let _ = store::atomic_write(&key_path, format!("{fp}\n{model_id}").as_bytes(), 0o600);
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
    let active = m
        .active
        .as_deref()
        .filter(|s| gateway::is_valid_model_id(s));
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
                    && !args_specify_model(cli_args, false)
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
                if !args_specify_model(cli_args, true) {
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
                && !args_specify_model(cli_args, false)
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
        _ => SecretString::default(),
    };
    let mut cmd = shim_command(cli, &real, dir, &key, &models, args, |k| {
        std::env::var(k).ok()
    });
    if cli == "codex"
        && let Some(cat) = explicit_codex_model(args)
            .or(models.active.as_deref())
            .and_then(|m| prepare_codex_catalog(&real, dir, m))
    {
        cmd.args([
            "-c",
            &format!("model_catalog_json={}", toml_str(&cat.to_string_lossy())),
        ]);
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

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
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
    fn shims_apply_unified_model_and_strip_competing_envs() {
        let m = Models {
            active: Some("claude-sonnet-5-5".into()),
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

        // Explicit CLI model flag parsing.
        assert_eq!(
            explicit_codex_model(&["-m".into(), "openai/gpt-6-sol".into()]),
            Some("openai/gpt-6-sol")
        );
        assert_eq!(
            explicit_codex_model(&["--model=claude-opus-5-5".into()]),
            Some("claude-opus-5-5")
        );
        assert_eq!(explicit_codex_model(&["exec".into(), "hi".into()]), None);

        // End-to-end cache hit, model switch, binary replacement, and failure fallback with fake codex.
        let dir = store::tests::tmpdir("codex-catalog");
        let fake = dir.join("fake-codex");
        let count_file = dir.join("calls");
        let write_fake = |script: &str| {
            store::atomic_write(&fake, script.as_bytes(), 0o700).unwrap();
        };

        write_fake(&format!(
            "#!/bin/sh\nprintf x >> {}\ncat <<'EOF'\n{}\nEOF\n",
            sq(&count_file.to_string_lossy()),
            std::str::from_utf8(sample).unwrap()
        ));

        // 1. Cold miss: runs fake codex once, writes 0600 catalog.
        let p1 = prepare_codex_catalog(&fake, &dir, "openai/gpt-6-sol").unwrap();
        assert_eq!(
            fs::metadata(&p1).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 1);
        let j1: serde_json::Value = serde_json::from_slice(&fs::read(&p1).unwrap()).unwrap();
        assert_eq!(j1["models"][0]["slug"], "openai/gpt-6-sol");
        assert_eq!(j1["models"][0]["extra"], "keep");

        // 2. Hot cache hit (same binary + same model): does not invoke codex.
        let p2 = prepare_codex_catalog(&fake, &dir, "openai/gpt-6-sol").unwrap();
        assert_eq!(p1, p2);
        assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 1);

        // 3. Model switch (same binary + new model): updates catalog without invoking codex.
        let p3 = prepare_codex_catalog(&fake, &dir, "claude-opus-5-5").unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 1);
        let j3: serde_json::Value = serde_json::from_slice(&fs::read(&p3).unwrap()).unwrap();
        assert_eq!(j3["models"][0]["slug"], "claude-opus-5-5");
        assert_eq!(j3["models"][0]["display_name"], "claude-opus-5-5");
        assert_eq!(j3["models"][0]["extra"], "keep");

        // 4. Binary upgraded (new inode/content) + rejects `--bundled` -> falls back to `debug models`.
        write_fake(&format!(
            "#!/bin/sh\nprintf x >> {}\nif [ \"$3\" = \"--bundled\" ]; then exit 2; fi\nprintf '%s' '{{\"models\":[{{\"slug\":\"v2\",\"display_name\":\"V2\",\"v\":2}}]}}'\n",
            sq(&count_file.to_string_lossy()),
        ));
        let p4 = prepare_codex_catalog(&fake, &dir, "claude-opus-5-5").unwrap();
        assert_eq!(fs::read_to_string(&count_file).unwrap().len(), 3); // +1 failed --bundled, +1 succeeded fallback
        let j4: serde_json::Value = serde_json::from_slice(&fs::read(&p4).unwrap()).unwrap();
        assert_eq!(j4["models"][0]["v"], 2);

        // 5. Binary fails -> returns None (does not reuse stale catalog from previous binary).
        write_fake("#!/bin/sh\nexit 1\n");
        assert!(prepare_codex_catalog(&fake, &dir, "claude-opus-5-5").is_none());

        // 6. Binary emits unexpected JSON -> returns None.
        write_fake("#!/bin/sh\necho '{\"unexpected\":true}'\n");
        assert!(prepare_codex_catalog(&fake, &dir, "claude-opus-5-5").is_none());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pi_files_include_max_tokens_and_repair_stale_base_url() {
        let dir = store::tests::tmpdir("pi");
        let read = |f: &str| -> serde_json::Value {
            serde_json::from_slice(&fs::read(dir.join("pi").join(f)).unwrap()).unwrap()
        };
        write_pi(&dir, &ids(&["a", "claude-a", "claude-b"]), Some("claude-a")).unwrap();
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
                    active: Some("gpt\ninjected".into()),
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
            "dev-key · 残 ¥3,750"
        );
        assert_eq!(
            format_status_line(Some(&ok), "dev-key", false),
            "dev-key · ¥3,750 left"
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
