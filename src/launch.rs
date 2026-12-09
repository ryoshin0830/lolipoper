//! Starting herdr, the pane shell wrapper, and the claude / codex / pi shims.

use crate::Result;
use crate::gateway;
use crate::store::{self, Models, State};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Pinned herdr release. Updating it is a PR that changes the version and digests.
pub const HERDR_VERSION: &str = "0.9.5";
/// (os, arch, asset, sha256) from the GitHub release's asset digests.
const HERDR_ASSETS: &[(&str, &str, &str, &str)] = &[
    (
        "macos",
        "aarch64",
        "herdr-macos-aarch64",
        "fb77c2232a05a8035421382c894392f4174e4e38a18e48af3dd0290157c3a7e2",
    ),
    (
        "macos",
        "x86_64",
        "herdr-macos-x86_64",
        "5fb0a908ec7f6745e3e245738b06bfad56c46391c391ab3c0955fbead01f1369",
    ),
    (
        "linux",
        "aarch64",
        "herdr-linux-aarch64",
        "17d7536f2da50859523680ef279dffcac8e4a235f4e46fe8da6c2ec44141897c",
    ),
    (
        "linux",
        "x86_64",
        "herdr-linux-x86_64",
        "14d9e8bc8b4a9e0118d77c32266f76d461f09b40342eb23752960bd89f59929d",
    ),
];

/// Each CLI's own default model (Claude Code: model-config docs; Codex 0.169: first
/// picker model in `codex debug models`). Used as is when the gateway serves it.
const CLAUDE_DEFAULT: &str = "claude-opus-5-5";
const CLAUDE_HAIKU_DEFAULT: &str = "claude-haiku-5-5";
const CODEX_DEFAULT: &str = "gpt-6.2-sol";

pub const CLIS: [&str; 3] = ["claude", "codex", "pi"];

fn is_ja() -> bool {
    std::env::var("LANG").is_ok_and(|l| l.starts_with("ja"))
}

/// `default` if the gateway serves it, else the `prefix` model sharing the
/// longest prefix with it (first in list order on ties).
pub fn choose(default: &str, prefix: &str, ids: &[String]) -> Option<String> {
    if ids.iter().any(|i| i == default) {
        return Some(default.to_string());
    }
    let common = |i: &str| {
        i.bytes()
            .zip(default.bytes())
            .take_while(|(a, b)| a == b)
            .count()
    };
    ids.iter()
        .enumerate()
        .filter(|(_, i)| i.starts_with(prefix))
        .max_by_key(|(n, i)| (common(i), std::cmp::Reverse(*n)))
        .map(|(_, i)| i.clone())
}

pub fn pick_models(ids: &[String]) -> Models {
    Models {
        claude: choose(CLAUDE_DEFAULT, "claude-", ids),
        claude_haiku: choose(CLAUDE_HAIKU_DEFAULT, "claude-", ids),
        codex: choose(CODEX_DEFAULT, "gpt-", ids),
    }
}

fn sha256_hex(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// Downloads `url` to `dest` only if its SHA-256 is `sha`.
fn fetch_verified(url: &str, sha: &str, dest: &Path) -> Result<()> {
    let bytes = ureq::get(url)
        .call()?
        .body_mut()
        .with_config()
        .limit(200 * 1024 * 1024)
        .read_to_vec()?;
    let got = sha256_hex(&bytes);
    if got != sha {
        return Err(format!("digest mismatch for {url}: expected {sha}, got {got}").into());
    }
    write_exec(dest, bytes)
}

/// Returns the pinned herdr binary, downloading and verifying it when missing or altered.
fn ensure_herdr(dir: &Path) -> Result<PathBuf> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let (_, _, asset, sha) = HERDR_ASSETS
        .iter()
        .find(|a| a.0 == os && a.1 == arch)
        .ok_or(format!("unsupported platform: {os}/{arch}"))?;
    let bin_dir = dir.join("herdr").join(HERDR_VERSION);
    let bin = bin_dir.join("herdr");
    if fs::read(&bin).is_ok_and(|b| sha256_hex(&b) == *sha) {
        return Ok(bin);
    }
    fs::create_dir_all(&bin_dir)?;
    eprintln!("lolipoper: downloading herdr {HERDR_VERSION} ({asset})…");
    let url =
        format!("https://github.com/herdrdev/herdr/releases/download/v{HERDR_VERSION}/{asset}");
    fetch_verified(&url, sha, &bin)?;
    Ok(bin)
}

/// Single-quotes for sh.
fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Double-quoted TOML string.
fn toml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

fn write_exec(path: &Path, body: impl AsRef<[u8]>) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, body)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    fs::rename(tmp, path)?;
    Ok(())
}

/// Writes lolipoper's own files: a stable copy of this binary (npx caches move),
/// the shims, the pane shell wrapper and herdr's config. Returns the config path.
fn prepare(dir: &Path, user_shell: &str) -> Result<PathBuf> {
    let bin = dir.join("bin");
    let shims = dir.join("shims");
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&shims)?;
    let me = bin.join("lolipoper");
    let tmp = me.with_extension("tmp");
    fs::copy(std::env::current_exe()?, &tmp)?;
    fs::rename(tmp, &me)?;
    let me = sq(&me.to_string_lossy());
    for cli in CLIS {
        write_exec(
            &shims.join(cli),
            format!("#!/bin/sh\nexec {me} shim {cli} \"$@\"\n"),
        )?;
    }
    let shell = bin.join("shell");
    write_exec(
        &shell,
        format!("#!/bin/sh\nexec {me} shell {}\n", sq(user_shell)),
    )?;
    let config = dir.join("herdr").join("config.toml");
    let old = fs::read_to_string(&config).unwrap_or_default();
    fs::write(&config, herdr_config(&old, &shell.to_string_lossy())?)?;
    Ok(config)
}

/// herdr writes its own settings (theme, ...) back to this file, so keep them
/// and only set lolipoper's keys. `onboarding = false` skips first-run setup,
/// whose integration installer writes to ~/.claude, ~/.codex and others.
fn herdr_config(old: &str, shell: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = old.parse()?;
    doc["onboarding"] = toml_edit::value(false);
    for (table, key, v) in [
        ("terminal", "default_shell", toml_edit::value(shell)),
        ("update", "version_check", toml_edit::value(false)),
    ] {
        doc.entry(table).or_insert(toml_edit::table())[key] = v;
    }
    Ok(doc.to_string())
}

/// pi gets its own agent dir: `models.json` from `/v1/models`, and a first-run default model.
fn write_pi(dir: &Path, ids: &[String]) -> Result<()> {
    let pi = dir.join("pi");
    fs::create_dir_all(&pi)?;
    let me = dir.join("bin").join("lolipoper");
    let models: Vec<_> = ids
        .iter()
        .map(|id| serde_json::json!({ "id": id }))
        .collect();
    let json = serde_json::json!({
        "providers": { "lolipop": {
            "name": "Lolipop! AI Gateway",
            "baseUrl": format!("{}/v1", gateway::base_url()),
            "api": "openai-completions",
            "apiKey": format!("!{} token", sq(&me.to_string_lossy())),
            "models": models,
        }}
    });
    fs::write(pi.join("models.json"), serde_json::to_vec_pretty(&json)?)?;
    let settings = pi.join("settings.json");
    if !settings.exists() {
        let first = ids.iter().find(|i| *i == "auto").or(ids.first());
        if let Some(m) = first {
            let s = serde_json::json!({ "defaultProvider": "lolipop", "defaultModel": m });
            fs::write(settings, serde_json::to_vec_pretty(&s)?)?;
        }
    }
    Ok(())
}

/// After the key is picked: refresh models, write files, then replace this process with herdr.
pub fn start(dir: &Path, key_id: &str) -> Result<()> {
    let mut state = State::load(dir)?;
    let key = store::get_secret(dir, key_id)?;
    match gateway::models(&gateway::base_url(), &key) {
        Ok(ids) => {
            state.models = pick_models(&ids);
            state.save(dir)?;
            write_pi(dir, &ids)?;
        }
        Err(e) => eprintln!("lolipoper: could not list models ({e}); keeping the previous choice"),
    }
    let herdr = ensure_herdr(dir)?;
    let user_shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty() && !s.starts_with(&*dir.to_string_lossy()))
        .unwrap_or_else(|| "/bin/sh".into());
    let config = prepare(dir, &user_shell)?;
    let mut cmd = Command::new(herdr);
    // Started from inside another herdr pane, these would point at that server.
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("HERDR_") {
            cmd.env_remove(k);
        }
    }
    Err(cmd
        .args(["--session", "lolipoper"])
        .env("HERDR_CONFIG_PATH", config)
        .exec()
        .into())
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

/// The real CLI's command line with gateway settings. The key goes only to this process.
fn shim_command(cli: &str, real: &Path, dir: &Path, key: &str, m: &Models) -> Command {
    let mut cmd = Command::new(real);
    match cli {
        "claude" => {
            // The gateway rejects requests with more than one auth header.
            cmd.env_remove("ANTHROPIC_API_KEY")
                .env("ANTHROPIC_BASE_URL", gateway::base_url())
                .env("ANTHROPIC_AUTH_TOKEN", key);
            if let Some(x) = &m.claude {
                cmd.env("ANTHROPIC_MODEL", x);
            }
            if let Some(x) = &m.claude_haiku {
                cmd.env("ANTHROPIC_DEFAULT_HAIKU_MODEL", x);
            }
        }
        "codex" => {
            let me = dir.join("bin").join("lolipoper");
            cmd.args([
                "-c",
                "model_provider=\"lolipop\"",
                "-c",
                &format!(
                    "model_providers.lolipop={{name=\"Lolipop! AI Gateway\",base_url={},wire_api=\"responses\",auth={{command={},args=[\"token\"]}}}}",
                    toml_str(&format!("{}/v1", gateway::base_url())),
                    toml_str(&me.to_string_lossy())
                ),
            ]);
            if let Some(x) = &m.codex {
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
    let state = State::load(dir)?;
    let id = state
        .last
        .as_deref()
        .ok_or("no key selected; run lolipoper")?;
    // codex and pi fetch the key themselves through `lolipoper token`.
    let key = match cli {
        "claude" => store::get_secret(dir, id)?,
        _ => String::new(),
    };
    Err(shim_command(cli, &real, dir, &key, &state.models)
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
            "_lp_shims={}\npath=(\"$_lp_shims\" ${{path:#$_lp_shims}})\nunset _lp_shims\n\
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
                fs::write(zdir.join(f), zsh_file(f, &shims_s))?;
            }
            let user = std::env::var_os("ZDOTDIR").unwrap_or_else(|| store::home().into());
            cmd.env("LOLIPOPER_USER_ZDOTDIR", user)
                .env("ZDOTDIR", zdir)
                .args(["-l", "-i"]);
        }
        Some("bash") => {
            let rc = dir.join("bash-rc");
            fs::write(&rc, bash_rc(&shims_s))?;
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
    }

    #[test]
    fn fetch_verified_checks_digest() {
        let dir = std::env::temp_dir().join(format!("lolipoper-fetch-{}", std::process::id()));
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
            let a = HERDR_ASSETS
                .iter()
                .find(|a| a.0 == os && a.1 == arch)
                .unwrap();
            assert_eq!(a.3.len(), 64);
        }
    }

    #[test]
    fn claude_gets_one_auth_and_models() {
        let m = Models {
            claude: Some("claude-x".into()),
            claude_haiku: Some("claude-h".into()),
            codex: None,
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
        assert!(envs.contains(&("ANTHROPIC_AUTH_TOKEN".into(), Some("test-key".into()))));
        assert!(envs.contains(&("ANTHROPIC_BASE_URL".into(), Some(gateway::BASE_URL.into()))));
        assert!(envs.contains(&("ANTHROPIC_MODEL".into(), Some("claude-x".into()))));
        assert!(envs.contains(&(
            "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
            Some("claude-h".into())
        )));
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
            "model_providers.lolipop={name=\"Lolipop! AI Gateway\",base_url=\"https://ai-gateway.lolipop.jp/v1\",wire_api=\"responses\",auth={command=\"/d/bin/lolipoper\",args=[\"token\"]}}"
        );
        assert_eq!(args[5], "model=\"gpt-x\"");
    }

    #[test]
    fn pi_gets_its_own_agent_dir() {
        let c = shim_command(
            "pi",
            Path::new("/bin/pi"),
            Path::new("/d"),
            "",
            &Models::default(),
        );
        let envs: Vec<_> = c.get_envs().collect();
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].0, "PI_CODING_AGENT_DIR");
        assert_eq!(envs[0].1.unwrap(), "/d/pi");
    }

    #[test]
    fn pi_files() {
        let dir = std::env::temp_dir().join(format!("lolipoper-pi-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_pi(&dir, &ids(&["auto", "claude-a"])).unwrap();
        let m: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("pi/models.json")).unwrap()).unwrap();
        let p = &m["providers"]["lolipop"];
        assert_eq!(p["baseUrl"], "https://ai-gateway.lolipop.jp/v1");
        assert_eq!(p["models"][1]["id"], "claude-a");
        assert!(p["apiKey"].as_str().unwrap().starts_with("!'"));
        let s: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("pi/settings.json")).unwrap()).unwrap();
        assert_eq!(s["defaultModel"], "auto");
        // A later choice made inside pi is kept.
        fs::write(dir.join("pi/settings.json"), "{}").unwrap();
        write_pi(&dir, &ids(&["auto"])).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("pi/settings.json")).unwrap(),
            "{}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn herdr_config_keeps_herdr_settings() {
        let first = herdr_config("", "/x/shell").unwrap();
        assert!(first.contains("onboarding = false"));
        assert!(first.contains("[terminal]") && first.contains("[update]"));
        assert!(first.contains("default_shell = \"/x/shell\""));
        assert!(first.contains("version_check = false"));
        // What herdr wrote back after onboarding; the shell path moved since.
        let herdr = format!("{first}\n[theme]\nname = \"catppuccin\"\n");
        let next = herdr_config(&herdr, "/y/shell").unwrap();
        assert!(next.contains("name = \"catppuccin\""));
        assert!(next.contains("default_shell = \"/y/shell\""));
        assert!(!next.contains("/x/shell"));
        let v: toml_edit::DocumentMut = next.parse().unwrap();
        assert_eq!(v["onboarding"].as_bool(), Some(false));
    }

    #[test]
    fn quoting() {
        assert_eq!(sq("a'b"), r"'a'\''b'");
        assert_eq!(toml_str(r#"a"b\c"#), r#""a\"b\\c""#);
    }
}
