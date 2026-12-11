//! `lolipoper shell <shell>` with real shells: after the user's rc files or dynamic PATH
//! hooks (mise/direnv/nvm/fnm) prepend their own dir to PATH, `claude` must still resolve
//! to lolipoper's shim.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

unsafe extern "C" {
    fn setsid() -> std::ffi::c_int;
}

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

fn check(name: &str, tag: &str, rc_files: &[&str], script: &str) -> Option<String> {
    let Some(sh) = find_shell(name) else {
        eprintln!("{name} not installed; skipped");
        return None;
    };
    let root = std::env::temp_dir().join(format!(
        "lolipoper-shell-{name}-{tag}-{}",
        std::process::id()
    ));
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

    let mut command = Command::new(env!("CARGO_BIN_EXE_lolipoper"));
    // Interactive login shells must use the test pipes even when cargo runs in a PTY.
    unsafe {
        command.pre_exec(|| {
            if setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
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
        "{name} ({tag}): {out}"
    );
    assert!(
        out.contains(&format!("AFTER_HOOK={}", shim.display())),
        "{name} ({tag}) dynamic PATH hook lost shim: {out}"
    );
    // The user's rc files ran and were not edited.
    assert!(
        out.contains(&format!("{}/userbin", home.display())),
        "{name} ({tag}): {out}"
    );
    for f in rc_files {
        assert_eq!(fs::read_to_string(rc_path(f)).unwrap(), rc_line);
    }
    let _ = fs::remove_dir_all(&root);
    Some(out)
}

#[test]
fn zsh_keeps_shims_first_and_unsets_zdotdir() {
    // Simulate mise/direnv prepending $HOME/userbin then firing precmd_functions.
    let script = concat!(
        "echo \"CLAUDE=$(command -v claude)\"\n",
        "echo \"ZDOTDIR_SET=${ZDOTDIR+yes}\"\n",
        "path=(\"$HOME/userbin\" $path)\n",
        "for fn in $precmd_functions; do $fn; done\n",
        "echo \"AFTER_HOOK=$(command -v claude)\"\n",
        "echo \"PATH=$PATH\"\n",
        "exit\n",
    );
    if let Some(out) = check(
        "zsh",
        "default",
        &[".zshenv", ".zprofile", ".zshrc", ".zlogin"],
        script,
    ) {
        assert!(
            out.contains("ZDOTDIR_SET=\n"),
            "ZDOTDIR should be unset when originally unset: {out}"
        );
    }
}

#[test]
fn bash_keeps_shims_first_with_profile_and_bashrc_fallback() {
    let script = concat!(
        "echo \"CLAUDE=$(command -v claude)\"\n",
        "PATH=\"$HOME/userbin:$PATH\"; export PATH\n",
        "eval \"$PROMPT_COMMAND\"\n",
        "echo \"AFTER_HOOK=$(command -v claude)\"\n",
        "echo \"PATH=$PATH\"\n",
        "exit\n",
    );
    check("bash", "profile", &[".bash_profile"], script);
    // Non-login-style Linux/WSL2 setup where only ~/.bashrc exists (P1-8).
    check("bash", "bashrc", &[".bashrc"], script);
}

#[test]
fn fish_keeps_shims_first() {
    let script = concat!(
        "echo \"CLAUDE=\"(command -v claude)\n",
        "set -gx PATH \"$HOME/userbin\" $PATH\n",
        "echo \"AFTER_HOOK=\"(command -v claude)\n",
        "echo \"PATH=$PATH\"\n",
        "exit\n",
    );
    check("fish", "default", &[".config/fish/config.fish"], script);
}
