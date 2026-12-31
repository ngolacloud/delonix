//! `plugin install` of a private plugin, from a host where the engine is in a
//! guest: the GitHub login of `gh` is on THIS side, and the guest cannot see it.
//!
//! The engine says «does not exist, or private» with exit 4. Then, and only at a
//! terminal and with a yes, the token goes to the guest through stdin, for that
//! one download. It is never in an argument and the engine does not keep it.

use std::io::{IsTerminal, Write};
use std::process::{Command, Stdio};

/// The engine's «no such resource».
const NOT_FOUND: i32 = 4;

/// Whether these arguments install a plugin by name with no login of their own.
fn installs_by_name(argv: &[String]) -> bool {
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let ["plugin", "install", rest @ ..] = words.as_slice() else {
        return false;
    };
    let own_login = ["--token-stdin", "--allow-unsigned", "--key", "-h", "--help"];
    !rest
        .iter()
        .any(|w| own_login.contains(w) || w.starts_with("--key="))
        && rest
            .iter()
            .any(|w| !w.starts_with('-') && !w.contains('/') && !w.ends_with(".json"))
}

fn gh_token() -> Option<Vec<u8>> {
    let out = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    (out.status.success() && !out.stdout.trim_ascii().is_empty()).then_some(out.stdout)
}

fn agreed() -> bool {
    eprint!("If the plugin is private: use your GitHub login (gh) for this download? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).is_ok()
        && matches!(
            answer.trim().to_lowercase().as_str(),
            "y" | "yes" | "s" | "sim"
        )
}

/// After `code` from the engine: the code of a second try with the login, or
/// `code` itself when there is nothing to try.
pub fn retry(argv: &[String], code: i32) -> i32 {
    let ask = code == NOT_FOUND
        && installs_by_name(argv)
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal();
    let Some(token) = ask.then(gh_token).flatten() else {
        return code;
    };
    if !agreed() {
        return code;
    }
    // Itself again, because a forwarded command already passes stdin through.
    let again = || -> std::io::Result<i32> {
        let mut child = Command::new(std::env::current_exe()?)
            .args(argv)
            .arg("--token-stdin")
            .stdin(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&token)?;
        }
        Ok(child.wait()?.code().unwrap_or(code))
    };
    again().unwrap_or(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plugin_named_with_no_login_of_its_own_is_offered_one() {
        let yes = |line: &str| {
            let argv: Vec<String> = line.split(' ').map(str::to_string).collect();
            installs_by_name(&argv)
        };
        assert!(yes("plugin install acme"));
        assert!(yes("plugin install acme@1.0.0 --index official"));
        for no in [
            "plugin ls",
            "plugin rm acme",
            "plugin install",
            "plugin install ./acme.json --allow-unsigned",
            "plugin install ./acme.json",
            "plugin install acme --token-stdin",
            "plugin install --help",
            "container exec c plugin install acme",
        ] {
            assert!(!yes(no), "{no}");
        }
    }
}
