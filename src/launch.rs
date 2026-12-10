//! Starting herdr, right-side panels, status-line, shell wrapper, and CLI shims.

use crate::gateway::{self, BudgetState, ExpiryState, GatewayError};
use crate::store::{self, Models, State, StatusCache};
use crate::tui::{truncate_width, yen};
use crate::{Result, SecretString, is_ja, t};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::PermissionsExt;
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

/// Codex's name for a gateway OpenAI model (`openai/gpt-5-6-sol` -> `gpt-5.6-sol`),
/// preserving `-YYYY-MM-DD` date suffixes intact (P1-7).
pub fn codex_name(id: &str) -> Option<String> {
    let rest = id.strip_prefix("openai/")?;
    let tokens: Vec<&str> = rest.split('-').collect();
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let is_short_ver = |s: &str| (1..=2).contains(&s.len()) && is_digits(s);
    let is_year = |s: &str| s.len() == 4 && is_digits(s);

    let mut out = String::with_capacity(rest.len());
    for (i, tok) in tokens.iter().enumerate() {
        if i > 0 {
            let prev = tokens[i - 1];
            let prev_prev_is_year = i >= 2 && is_year(tokens[i - 2]);
            let join_dot = is_short_ver(prev) && is_short_ver(tok) && !prev_prev_is_year;
            out.push(if join_dot { '.' } else { '-' });
        }
        out.push_str(tok);
    }
    Some(out)
}

pub fn pick_models(ids: &[String]) -> Models {
    let codex: Vec<_> = ids.iter().filter_map(|i| codex_name(i)).collect();
    let claude = choose(CLAUDE_DEFAULT, "claude-", ids);
    let claude_haiku = choose(CLAUDE_HAIKU_DEFAULT, "claude-haiku-", ids)
        .or_else(|| choose("claude-sonnet-5-5", "claude-sonnet-", ids));
    let pi = claude.clone().or_else(|| ids.first().cloned());
    Models {
        claude,
        claude_haiku,
        codex: choose(CODEX_DEFAULT, "gpt-", &codex).or_else(|| codex.first().cloned()),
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
    let env_shell = std::env::var("SHELL").ok();
    let user_shell = resolve_user_shell(dir, env_shell.as_deref());
    prepare(dir, &user_shell)?;
    // If a lolipoper herdr server is already running (e.g. upgraded from 0.1.x), reload
    // config.toml so new keybindings, tab-bar status, and default_shell take effect immediately.
    let _ = herdr_cli(dir)
        .args(["server", "reload-config"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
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

fn process_info_matches_rev(v: &serde_json::Value, rev_flag: &str) -> bool {
    v.pointer("/result/process_info/foreground_processes")
        .and_then(|p| p.as_array())
        .is_some_and(|ps| {
            ps.iter().any(|p| {
                p.get("name").and_then(|n| n.as_str()) == Some("lolipoper")
                    && p.get("argv")
                        .and_then(|a| a.as_array())
                        .is_some_and(|argv| argv.iter().any(|a| a.as_str() == Some(rev_flag)))
            })
        })
}

fn pane_runs_current_lolipoper(dir: &Path, pane_id: &str, rev_flag: &str) -> bool {
    herdr_cli(dir)
        .args(["pane", "process-info", "--pane", pane_id])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
        .is_some_and(|v| process_info_matches_rev(&v, rev_flag))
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
            if snap.area_w == 0 {
                continue;
            }
            let had_panels = !snap.all_panels.is_empty();
            if had_panels {
                let rev_flag = sha256_file(&dir.join("bin").join("lolipoper"))
                    .ok()
                    .and_then(|h| h.get(..12).map(|s| format!("--rev={s}")));
                if let Some(flag) = rev_flag.as_deref()
                    && snap
                        .all_panels
                        .iter()
                        .all(|id| pane_runs_current_lolipoper(dir, id, flag))
                {
                    return Ok(());
                }
                close_panes(dir, &snap.all_panels);
            }
            if (had_panels || snap.area_w >= AUTO_PANEL_MIN_AREA_WIDTH)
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

fn shim_command(cli: &str, real: &Path, dir: &Path, key: &str, m: &Models) -> Command {
    let mut cmd = Command::new(real);
    match cli {
        "claude" => {
            // Clear competing provider/auth/model env vars so Claude Code never bypasses
            // the gateway or bills a personal provider account (S-18, P1-7).
            for var in [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
                "ANTHROPIC_SMALL_FAST_MODEL",
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
                "CLAUDE_CODE_USE_FOUNDRY",
                "ANTHROPIC_CUSTOM_HEADERS",
            ] {
                cmd.env_remove(var);
            }
            cmd.env("ANTHROPIC_BASE_URL", gateway::base_url())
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
                let thinking = std::env::var("MAX_THINKING_TOKENS").ok();
                cmd.env(
                    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
                    claude_max_output_tokens(thinking.as_deref()),
                );
            }
        }
        "codex" => {
            for var in ["OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_API_KEY"] {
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
            ]);
            if let Some(x) = m.codex.as_deref().filter(|s| gateway::is_valid_model_id(s)) {
                cmd.args(["-c", &format!("model={}", toml_str(x))]);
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
        }
    }
    cmd
}

pub fn shim(dir: &Path, cli: &str, args: &[String]) -> Result<()> {
    let Some(real) = find_real(cli, dir) else {
        eprintln!("{}", install_hint(cli));
        std::process::exit(127);
    };
    // Allow `--version` / `--help` directly without blocking on gateway model state (P1-7).
    if cli == "codex" && is_info_only_args(args) {
        return Err(wrap_exec_error(
            Command::new(&real).args(args).exec(),
            &real,
        ));
    }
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
        "claude" => {
            warn_claude_settings_conflict();
            store::get_secret(dir, id)?
        }
        _ => SecretString::default(),
    };
    Err(wrap_exec_error(
        shim_command(cli, &real, dir, &key, &models)
            .args(args)
            .exec(),
        &real,
    ))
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
    fn codex_names_preserve_dates_and_pick_models() {
        assert_eq!(
            codex_name("openai/gpt-5-6-sol").as_deref(),
            Some("gpt-5.6-sol")
        );
        assert_eq!(codex_name("openai/gpt-6-sol").as_deref(), Some("gpt-6-sol"));
        assert_eq!(codex_name("openai/gpt-5-4").as_deref(), Some("gpt-5.4"));
        assert_eq!(
            codex_name("openai/gpt-5-2026-01-15").as_deref(),
            Some("gpt-5-2026-01-15")
        );
        assert_eq!(
            codex_name("openai/gpt-5-6-2026-01-15").as_deref(),
            Some("gpt-5.6-2026-01-15")
        );
        assert_eq!(codex_name("openai/o4-mini").as_deref(), Some("o4-mini"));
        assert_eq!(codex_name("claude-opus-5-5"), None);

        // Haiku does not fall back to expensive Opus when only Opus is present (P1-7).
        let opus_only = ids(&["claude-opus-5-5", "openai/o3"]);
        let picked = pick_models(&opus_only);
        assert_eq!(picked.claude.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(picked.claude_haiku, None);
        assert_eq!(picked.codex.as_deref(), Some("o3"));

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
    fn shims_strip_competing_provider_envs() {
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
        assert!(envs.contains(&("ANTHROPIC_MODEL".into(), Some("claude-x".into()))));
        assert!(envs.contains(&(
            "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
            Some("claude-h".into())
        )));
        assert_eq!(claude_max_output_tokens(None), "8192");
        assert_eq!(claude_max_output_tokens(Some("10000")), "11024");

        let cx = shim_command("codex", Path::new("/bin/codex"), Path::new("/d"), "", &m);
        let cx_envs: Vec<_> = cx
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.is_some()))
            .collect();
        for removed in ["OPENAI_API_KEY", "OPENAI_BASE_URL", "CODEX_API_KEY"] {
            assert!(
                cx_envs.contains(&(removed.into(), false)),
                "codex should remove {removed}"
            );
        }
        let args: Vec<_> = cx
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[1], "model_provider=\"lolipop\"");
        assert!(args[3].contains("args=[\"--dir\",\"/d\",\"token\"]"));
        assert_eq!(args[5], "model=\"gpt-x\"");

        let pi = shim_command("pi", Path::new("/bin/pi"), Path::new("/d"), "", &m);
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
    fn process_info_rev_matching() {
        let mk = |name: &str, argv: &[&str]| {
            serde_json::json!({
                "result": { "process_info": { "foreground_processes": [{ "name": name, "argv": argv }] } }
            })
        };
        assert!(process_info_matches_rev(
            &mk(
                "lolipoper",
                &["lolipoper", "panel", "status", "--rev=abcdef012345"]
            ),
            "--rev=abcdef012345"
        ));
        assert!(!process_info_matches_rev(
            &mk("lolipoper", &["lolipoper", "panel", "status"]),
            "--rev=abcdef012345"
        ));
        assert!(!process_info_matches_rev(
            &mk(
                "lolipoper",
                &["lolipoper", "panel", "status", "--rev=000000000000"]
            ),
            "--rev=abcdef012345"
        ));
        assert!(!process_info_matches_rev(
            &mk("zsh", &["zsh", "--rev=abcdef012345"]),
            "--rev=abcdef012345"
        ));
    }
}
