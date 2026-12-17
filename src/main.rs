mod browser;
mod gateway;
mod launch;
mod mgmt;
mod panel;
mod store;
mod theme;
mod tui;

use std::path::PathBuf;
use std::sync::atomic::{Ordering, compiler_fence};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Overwrites a byte slice with zeros using volatile writes.
pub(crate) fn zeroize_slice(bytes: &mut [u8]) {
    for b in bytes {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Overwrites a `String`'s heap buffer with zeros using volatile writes before clearing.
fn zeroize_string(s: &mut String) {
    // SAFETY: writing zero bytes to valid UTF-8 storage keeps valid UTF-8 (all NULs),
    // and we immediately clear the string afterward.
    unsafe {
        zeroize_slice(s.as_bytes_mut());
    }
    s.clear();
}

/// Secret string wrapper that zeroes its buffer on `Drop` and redacts `Debug`.
#[derive(Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(s)
    }

    pub fn push(&mut self, c: char) {
        self.0.push(c);
    }

    pub fn push_str(&mut self, s: &str) {
        self.0.push_str(s);
    }

    pub fn pop(&mut self) -> Option<char> {
        self.0.pop()
    }

    pub fn clear(&mut self) {
        zeroize_string(&mut self.0);
    }

    pub fn trim_end_in_place(&mut self) {
        let len = self.0.trim_end().len();
        self.0.truncate(len);
    }
}

impl std::ops::Deref for SecretString {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString(***)")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

/// Checks POSIX locale env vars in order: `LC_ALL` -> `LC_MESSAGES` -> `LANG`.
pub fn is_ja() -> bool {
    locale_is_ja(
        std::env::var("LC_ALL").ok().as_deref(),
        std::env::var("LC_MESSAGES").ok().as_deref(),
        std::env::var("LANG").ok().as_deref(),
    )
}

pub fn locale_is_ja(lc_all: Option<&str>, lc_messages: Option<&str>, lang: Option<&str>) -> bool {
    [lc_all, lc_messages, lang]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty())
        .is_some_and(|l| l.starts_with("ja"))
}

pub fn t<'a>(ja: &'a str, en: &'a str) -> &'a str {
    if is_ja() { ja } else { en }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn print_help() {
    println!(
        "lolipoper {}\n\n{}\n\nUsage:\n  lolipoper [--dir <abs-path>] [--cwd <path>]\n  lolipoper [--dir <abs-path>] stop\n  lolipoper -V | --version\n  lolipoper -h | --help",
        env!("CARGO_PKG_VERSION"),
        t(
            "ロリポップ！AIゲートウェイ利用者による非公式ランチャー (herdr 内で claude / codex / pi / dsh を自動接続)",
            "Unofficial Lolipop! AI Gateway launcher (auto-routes claude / codex / pi / dsh inside herdr)"
        )
    );
}

fn resolve_cwd_arg(raw: &str) -> Result<PathBuf> {
    let abs = std::path::absolute(raw)?;
    if !abs.is_dir() {
        return Err(format!(
            "{}: {}",
            t(
                "--cwd に指定されたディレクトリが存在しません",
                "--cwd directory does not exist"
            ),
            abs.display()
        )
        .into());
    }
    Ok(abs)
}

fn run(args: &[String]) -> Result<()> {
    match args {
        [flag] if flag == "--version" || flag == "-V" => {
            println!("lolipoper {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        [flag] if flag == "--help" || flag == "-h" => {
            print_help();
            return Ok(());
        }
        _ => {}
    }
    let mut dir_override: Option<PathBuf> = None;
    let mut cwd_override: Option<PathBuf> = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--dir" => {
                let d = args
                    .get(idx + 1)
                    .ok_or("usage: lolipoper [--dir <abs-path>] [--cwd <path>]")?;
                dir_override = Some(store::require_abs_dir("--dir", PathBuf::from(d))?);
                idx += 2;
            }
            "--cwd" => {
                let p = args
                    .get(idx + 1)
                    .ok_or("usage: lolipoper [--dir <abs-path>] [--cwd <path>]")?;
                cwd_override = Some(resolve_cwd_arg(p)?);
                idx += 2;
            }
            _ => break,
        }
    }
    let dir = match dir_override {
        Some(d) => d,
        None => store::config_dir()?,
    };
    let rest = &args[idx..];
    if cwd_override.is_some() && !rest.is_empty() {
        return Err(
            "usage: lolipoper [--dir <abs-path>] [--cwd <path>] | stop | --version | --help".into(),
        );
    }
    match rest {
        [] => {
            launch::check_not_nested()?;
            let lock = store::open_lock(&dir, "launcher.lock")?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(t(
                        "この設定ディレクトリでは別のランチャーが起動しています。",
                        "Another launcher is using this configuration directory.",
                    )
                    .into());
                }
                Err(e) => return Err(std::io::Error::from(e).into()),
            }
            let should_launch = tui::run(&dir)?;
            drop(lock);
            if should_launch {
                launch::exec_herdr(&dir, cwd_override.as_deref())?;
            }
            Ok(())
        }
        [cmd] if cmd == "stop" || cmd == "quit" => launch::stop_command(&dir),
        [cmd] if cmd == "mgmt-refresh" => mgmt::refresh_cache(&dir, false).map(|_| ()),
        [cmd, flag] if cmd == "mgmt-refresh" && flag == "--manual" => {
            mgmt::refresh_cache(&dir, true).map(|_| ())
        }
        [cmd] if cmd == "token" => launch::token(&dir),
        [cmd, cli, cli_args @ ..] if cmd == "shim" && launch::CLIS.contains(&cli.as_str()) => {
            launch::shim(&dir, cli, cli_args)
        }
        [cmd, user_shell] if cmd == "shell" => launch::shell(&dir, user_shell),
        [cmd, mode, flags @ ..] if cmd == "panel" => {
            panel::run(&dir, mode, flags.iter().any(|f| f == "--popup"))
        }
        [cmd] if cmd == "ensure-panel" => launch::ensure_panel(&dir),
        [cmd] if cmd == "toggle-panel" => launch::toggle_panel(&dir),
        [cmd] if cmd == "status-line" => launch::status_line(&dir),
        _ => Err(
            "usage: lolipoper [--dir <abs-path>] [--cwd <path>] | stop | --version | --help".into(),
        ),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("lolipoper: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_follows_posix_precedence() {
        assert!(locale_is_ja(Some("ja_JP.UTF-8"), Some("en_US"), Some("C")));
        assert!(!locale_is_ja(
            Some("en_US.UTF-8"),
            Some("ja_JP"),
            Some("ja_JP")
        ));
        assert!(locale_is_ja(Some(""), Some("ja_JP.UTF-8"), Some("C")));
        assert!(locale_is_ja(None, None, Some("ja_JP.UTF-8")));
        assert!(!locale_is_ja(None, None, Some("C")));
        assert!(!locale_is_ja(None, None, None));
    }

    #[test]
    fn secret_string_redacts_debug_and_zeroes_on_clear() {
        let mut s = SecretString::new("super-secret".into());
        assert_eq!(format!("{s:?}"), "SecretString(***)");
        assert_eq!(&*s, "super-secret");
        s.clear();
        assert!(s.is_empty());
    }
}
