mod gateway;
mod launch;
mod store;
mod tui;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn run(args: &[String]) -> Result<()> {
    let dir = store::config_dir();
    match args {
        [] => match tui::run(&dir)? {
            Some(id) => launch::start(&dir, &id),
            None => Ok(()),
        },
        // Used by Codex `auth.command` and pi `apiKey`.
        [cmd] if cmd == "token" => launch::token(&dir),
        // Written into the shims and herdr's `default_shell`.
        [cmd, cli, rest @ ..] if cmd == "shim" && launch::CLIS.contains(&cli.as_str()) => {
            launch::shim(&dir, cli, rest)
        }
        [cmd, user_shell] if cmd == "shell" => launch::shell(&dir, user_shell),
        _ => Err("usage: lolipoper".into()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("lolipoper: {e}");
        std::process::exit(1);
    }
}
