//! The arguments of a forwarded command that name a file on THIS machine.
//!
//! The command runs in the guest, which sees only the directories shared with it.
//! `cp web:/x ./y` from anywhere else wrote `./y` in the guest's home and returned
//! 0: the operator was told the copy worked and had no file (#1749).

use std::path::{Path, PathBuf};

use delonix_model::Error;

/// Rewrites each local path in `argv` to where the guest sees it, or refuses the
/// command when the guest does not see it at all. `shared` answers with the guest's
/// path for a host one.
pub fn for_guest(
    argv: &[String],
    cwd: &Path,
    shared: impl Fn(&Path) -> Option<PathBuf>,
) -> Result<Vec<String>, Error> {
    let mut out = argv.to_vec();
    for (i, skip) in positions(argv) {
        let given = &argv[i][skip..];
        let host = absolute(cwd, given);
        let Some(there) = shared(&host) else {
            let dir = if host.is_dir() {
                host.as_path()
            } else {
                host.parent().unwrap_or(&host)
            };
            return Err(Error::Unavailable(format!(
                "{given:?} is on this machine, and the guest the engine runs in does not see \
                 {dir}. Share it and run the command again:  delonix machine mount add {dir}  \
                 (it takes effect after `delonix machine stop` and `start`)",
                dir = dir.display()
            )));
        };
        // `dir/.` means the CONTENTS of `dir` and `dir/` that it is one, and a
        // `Path` drops both.
        let dot = match given {
            g if g.ends_with("/.") || g == "." => "/.",
            g if g.ends_with('/') => "/",
            _ => "",
        };
        out[i] = format!("{}{}{dot}", &argv[i][..skip], there.display());
    }
    Ok(out)
}

/// `given` from `cwd`, without `.` and `..`. Lexical: the destination of a copy
/// need not exist yet.
fn absolute(cwd: &Path, given: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for c in cwd.join(given).components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Where the local paths are: the index in `argv` and how many bytes of that word
/// come before the path (`--output=`). Only the commands whose whole point is a
/// local file, and that would otherwise answer 0 without one. PURE.
fn positions(argv: &[String]) -> Vec<(usize, usize)> {
    let start = argv
        .iter()
        .position(|a| !a.starts_with('-'))
        .unwrap_or(argv.len());
    let word = |i: usize| argv.get(i).map(String::as_str).unwrap_or_default();
    let (verb, rest) = match word(start) {
        "container" | "pod" | "image" => (word(start + 1), start + 2),
        v => (v, start + 1),
    };
    match verb {
        "cp" => {
            let mut found = Vec::new();
            let mut value = false;
            for (i, a) in argv.iter().enumerate().skip(rest) {
                if std::mem::take(&mut value) {
                    continue;
                }
                if a == "--container" || a == "-c" {
                    value = true;
                } else if !a.starts_with('-') && !names_a_container(a) {
                    found.push((i, 0));
                }
            }
            found
        }
        "export" | "save" => option_value(argv, rest, "-o", "--output"),
        "load" => option_value(argv, rest, "-i", "--input"),
        _ => Vec::new(),
    }
}

/// `name:/path`, by the engine's own rule: a `/` before the first `:` makes it a
/// local path.
fn names_a_container(arg: &str) -> bool {
    arg.split_once(':')
        .is_some_and(|(name, _)| !name.is_empty() && !name.contains('/'))
}

fn option_value(argv: &[String], from: usize, short: &str, long: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for (i, a) in argv.iter().enumerate().skip(from) {
        if (a == short || a == long) && argv.get(i + 1).is_some_and(|v| v != "-") {
            found.push((i + 1, 0));
        } else if a
            .strip_prefix(long)
            .is_some_and(|v| v.starts_with('=') && v != "=-")
        {
            found.push((i, long.len() + 1));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Vec<String>, String> {
        let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        for_guest(&argv, Path::new("/Users/me/p"), |h| {
            h.strip_prefix("/Users/me/shared")
                .ok()
                .map(|r| Path::new("/mnt/s").join(r))
        })
        .map_err(|e| e.to_string())
    }

    #[test]
    fn a_copy_to_a_directory_the_guest_does_not_see_is_refused() {
        for args in [
            ["cp", "web:/x", "./y"],
            ["cp", "./y", "web:/x"],
            ["cp", "/etc/hosts", "web:/x"],
        ] {
            let e = run(&args).unwrap_err();
            assert!(e.contains("machine mount add"), "{e}");
        }
        assert!(run(&["container", "cp", "web:/x", "y"]).is_err());
        assert!(run(&["pod", "cp", "--container", "a", "p:/x", "y"]).is_err());
        assert!(run(&["export", "web", "--output=w.tar"]).is_err());
        assert!(run(&["image", "save", "-o", "w.tar", "alpine"]).is_err());
    }

    #[test]
    fn a_shared_path_arrives_as_the_guest_names_it() {
        assert_eq!(
            run(&["cp", "web:/x", "../shared/a/y"]).unwrap(),
            ["cp", "web:/x", "/mnt/s/a/y"]
        );
        assert_eq!(
            run(&["cp", "../shared/a/.", "web:/x"]).unwrap()[1],
            "/mnt/s/a/."
        );
        assert_eq!(
            run(&["cp", "web:/x", "../shared/a/"]).unwrap()[2],
            "/mnt/s/a/",
            "a trailing / says it is a directory"
        );
        assert_eq!(
            run(&["export", "web", "--output=../shared/w.tar"]).unwrap()[2],
            "--output=/mnt/s/w.tar"
        );
    }

    #[test]
    fn a_command_without_a_local_file_is_left_alone() {
        for args in [
            &["run", "--rm", "alpine", "cp", "a", "b"][..],
            &["exec", "web", "cp", "a", "b"],
            &["container", "ls", "-o", "json"],
            &["export", "web"],
            &["cp", "-", "web:/x"],
            &["cp", "web:/x", "-"],
            &["export", "-o", "-", "web"],
        ] {
            assert_eq!(run(args).unwrap(), args);
        }
    }
}
