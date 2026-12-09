//! `lolipoper shell <shell>` with real shells: after the user's rc files prepend
//! their own dir to PATH, `claude` must still resolve to lolipoper's shim.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

fn exe(p: &Path) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, "#!/bin/sh\n").unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
}

fn find_shell(name: &str) -> Option<String> {
    ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"]
        .iter()
        .map(|d| format!("{d}/{name}"))
        .find(|p| Path::new(p).exists())
}

fn check(name: &str, rc_files: &[&str], script: &str) {
    let Some(sh) = find_shell(name) else {
        eprintln!("{name} not installed; skipped");
        return;
    };
    let root = std::env::temp_dir().join(format!("lolipoper-shell-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let home = root.join("home");
    exe(&home.join("userbin/claude"));
    let xdg = root.join("xdg");
    // fish reads $XDG_CONFIG_HOME/fish, and the test points XDG_CONFIG_HOME at `xdg`.
    let rc_path = |f: &str| match f.strip_prefix(".config/") {
        Some(rest) => xdg.join(rest),
        None => home.join(f),
    };
    let rc_line = "export PATH=\"$HOME/userbin:$PATH\"\n";
    for f in rc_files {
        let p = rc_path(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, rc_line).unwrap();
    }
    let shim = xdg.join("lolipoper/shims/claude");
    exe(&shim);

    let mut child = Command::new(env!("CARGO_BIN_EXE_lolipoper"))
        .args(["shell", &sh])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_CONFIG_HOME", &xdg)
        .env("TERM", "dumb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    assert!(
        out.contains(&format!("CLAUDE={}", shim.display())),
        "{name}: {out}"
    );
    // The user's rc files ran and were not edited.
    assert!(
        out.contains(&format!("{}/userbin", home.display())),
        "{name}: {out}"
    );
    for f in rc_files {
        assert_eq!(fs::read_to_string(rc_path(f)).unwrap(), rc_line);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn zsh_keeps_shims_first() {
    check(
        "zsh",
        &[".zshenv", ".zprofile", ".zshrc", ".zlogin"],
        "echo \"CLAUDE=$(command -v claude)\"; echo \"PATH=$PATH\"; echo \"ZDOTDIR=$ZDOTDIR\"; exit\n",
    );
}

#[test]
fn bash_keeps_shims_first() {
    check(
        "bash",
        &[".bash_profile"],
        "echo \"CLAUDE=$(command -v claude)\"; echo \"PATH=$PATH\"; exit\n",
    );
}

#[test]
fn fish_keeps_shims_first() {
    check(
        "fish",
        &[".config/fish/config.fish"],
        "echo \"CLAUDE=\"(command -v claude); echo \"PATH=$PATH\"; exit\n",
    );
}
