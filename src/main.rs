mod gateway;
mod launch;
mod panel;
mod store;
mod tui;

use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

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

fn run(args: &[String]) -> Result<()> {
    let (dir, rest) = match args {
        [flag, d, rest @ ..] if flag == "--dir" => (PathBuf::from(d), rest),
        _ => (store::config_dir(), args),
    };
    match rest {
        [] => {
            launch::check_not_nested()?;
            match tui::run(&dir)? {
                Some(plan) => launch::exec_herdr(&dir, plan),
                None => Ok(()),
            }
        }
        [flag] if flag == "--version" || flag == "-V" => {
            println!("lolipoper {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        // Used by Codex `auth.command` and pi `apiKey`.
        [cmd] if cmd == "token" => launch::token(&dir),
        // Written into the shims and herdr's `default_shell`.
        [cmd, cli, cli_args @ ..] if cmd == "shim" && launch::CLIS.contains(&cli.as_str()) => {
            launch::shim(&dir, cli, cli_args)
        }
        [cmd, user_shell] if cmd == "shell" => launch::shell(&dir, user_shell),
        [cmd, mode, flags @ ..] if cmd == "panel" => {
            let popup = flags.iter().any(|f| f == "--popup");
            panel::run(&dir, mode, popup)
        }
        [cmd] if cmd == "ensure-panel" => launch::ensure_panel(&dir, None),
        [cmd, cols, rows] if cmd == "ensure-panel" => {
            let size = cols.parse::<u64>().ok().zip(rows.parse::<u64>().ok());
            launch::ensure_panel(&dir, size)
        }
        [cmd] if cmd == "toggle-panel" => launch::toggle_panel(&dir),
        [cmd] if cmd == "status-line" => launch::status_line(&dir),
        _ => Err("usage: lolipoper [--version]".into()),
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
}
