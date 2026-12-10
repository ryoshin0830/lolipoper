mod gateway;
mod launch;
mod panel;
mod store;
mod tui;

use std::path::PathBuf;
use std::sync::atomic::{Ordering, compiler_fence};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Overwrites a `String`'s heap buffer with zeros using volatile writes before clearing.
fn zeroize_string(s: &mut String) {
    // SAFETY: writing zero bytes to valid UTF-8 storage keeps valid UTF-8 (all NULs),
    // and we immediately clear the string afterward.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    s.clear();
}

/// Secret string wrapper that zeroes its buffer on `Drop` and redacts `Debug`.
#[derive(Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(s)
    }

    pub fn as_str(&self) -> &str {
        &self.0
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

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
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
        "lolipoper {}\n\n{}\n\nUsage:\n  lolipoper [--dir <abs-path>]\n  lolipoper -V | --version\n  lolipoper -h | --help",
        env!("CARGO_PKG_VERSION"),
        t(
            "ロリポップ！AIゲートウェイ利用者による非公式ランチャー (herdr 内で claude / codex / pi を自動接続)",
            "Unofficial Lolipop! AI Gateway launcher (auto-routes claude / codex / pi inside herdr)"
        )
    );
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
    let (dir, rest) = match args {
        [flag, d, rest @ ..] if flag == "--dir" => {
            let p = PathBuf::from(d);
            if !p.is_absolute() {
                return Err(t(
                    "--dir には絶対パスを指定してください。",
                    "--dir must be an absolute path.",
                )
                .into());
            }
            (p, rest)
        }
        _ => (store::config_dir()?, args),
    };
    match rest {
        [] => {
            launch::check_not_nested()?;
            if tui::run(&dir)? {
                launch::exec_herdr(&dir)?;
            }
            Ok(())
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
        _ => Err("usage: lolipoper [--version | --help]".into()),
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
        assert_eq!(s.as_str(), "super-secret");
        s.clear();
        assert!(s.is_empty());
    }
}
