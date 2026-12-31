//! `delonix system upgrade` on macOS and Windows (ADR-0119 D1).
//!
//! An installation here is two things: this client, and the engine inside each
//! guest. Upgrading only the first is what the installers do, and it leaves
//! `delonix version` answering with the old number, because the guest is who
//! answers. So this command is not forwarded: it replaces the client, then takes
//! every running guest to the same version.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Parser;
use delonix_model::Error;
use delonix_release::{release, version, Installation, Release, Source, Version};

use crate::{host, linux, machine, Result};

const PROGRAM: &str = if cfg!(windows) {
    "delonix.exe"
} else {
    "delonix"
};

/// Upgrade Delonix on this computer: the client, and the engine in its guests.
///
/// The release has to carry the signature of the Delonix key. Each version is
/// checked after it is installed, and taken back if it does not work. A stopped
/// guest is not started: run this again when it is up.
#[derive(Parser)]
#[command(name = "delonix system upgrade")]
struct Args {
    /// The release to install (e.g. `v0.4.0`), older ones included. Default: the newest.
    #[arg(long, value_name = "VERSION")]
    to: Option<Version>,
    /// Take the client from a directory with the release's files, for a computer
    /// with no internet. Guests download their engine themselves, so it needs
    /// `--client-only`.
    #[arg(long, value_name = "DIR", requires = "client_only")]
    from_dir: Option<PathBuf>,
    /// Say what would change and stop.
    #[arg(long)]
    check: bool,
    /// Go back to the version the last upgrade replaced, in the guests too.
    #[arg(long, conflicts_with_all = ["to", "from_dir"])]
    rollback: bool,
    /// Only this guest. Repeatable. Default: every running one.
    #[arg(long, value_name = "NAME", conflicts_with = "client_only")]
    machine: Vec<String>,
    /// Leave the guests as they are.
    #[arg(long)]
    client_only: bool,
    /// Do not ask for confirmation.
    #[arg(short = 'y', long)]
    yes: bool,
}

pub fn is_ours(argv: &[String]) -> bool {
    matches!(argv, [a, b, ..] if a == "system" && b == "upgrade")
}

/// The published client for a host, when there is one.
fn asset(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("delonix-aarch64-macos"),
        ("windows", "x86_64") => Some("delonix-x86_64-windows.exe"),
        ("windows", "aarch64") => Some("delonix-aarch64-windows.exe"),
        _ => None,
    }
}

/// A guest to upgrade, and the version it has when it said one.
struct Guest {
    name: String,
    engine: String,
    version: Option<Version>,
}

fn show(v: Option<Version>) -> String {
    v.map_or("unknown".into(), |v| v.to_string())
}

pub fn run(argv: &[String]) -> Result<i32> {
    // clap prints its own help and usage errors, with its own exit codes.
    let name = "delonix system upgrade".to_string();
    let args = Args::parse_from(std::iter::once(&name).chain(&argv[2..]));
    let exe = std::env::current_exe()?;
    let inst = Installation::of(&exe.canonicalize().unwrap_or(exe), PROGRAM)?;
    let current: Version = env!("CARGO_PKG_VERSION").parse()?;

    // `rel` owns the directory the download is in, so it outlives the swap.
    let rel;
    let (target, client) = if args.rollback {
        let old = inst.previous().into_iter().find(|(n, _)| n == PROGRAM);
        let (name, from) = old.ok_or_else(|| {
            Error::NotFound(format!("previous version kept in {}", inst.dir().display()))
        })?;
        (
            client_version(&from).map_err(Error::Unavailable)?,
            Some((name, Replacement::Kept(from))),
        )
    } else {
        let source = args.from_dir.clone().map_or(Source::Published, Source::Dir);
        let wanted = match (&source, args.to) {
            (Source::Published, None) => Some(release::latest()?),
            (_, to) => to,
        };
        if args.to.is_none() && wanted.is_some_and(|w| w < current) {
            println!(
                "this client, {current}, is newer than the newest release, {}. \
                 Nothing to do; --to installs an older one",
                show(wanted)
            );
            return Ok(0);
        }
        rel = Release::open(source, wanted)?;
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let asset = asset(os, arch)
            .filter(|a| rel.digest(a).is_some())
            .ok_or_else(|| {
                Error::Unavailable(format!(
                    "release {} has no client for {os} on {arch}",
                    rel.version()
                ))
            })?;
        let same = rel.digest(asset) == Some(release::sha256(&inst.dir().join(PROGRAM))?.as_str());
        let client = (!same).then(|| (PROGRAM.to_string(), Replacement::Published(asset, &rel)));
        (rel.version(), client)
    };

    let (guests, stopped) = if args.client_only {
        (Vec::new(), Vec::new())
    } else {
        guests(&args.machine)?
    };
    let guests: Vec<Guest> = guests
        .into_iter()
        .filter(|g| g.version != Some(target))
        .collect();

    if client.is_some() {
        let dir = inst.dir().display();
        if target == current {
            let with = if args.rollback {
                "previous"
            } else {
                "published"
            };
            println!("client   {target} in {dir}, replaced by the {with} build");
        } else {
            println!("client   {current} -> {target} in {dir}");
        }
        if inst.needs_root() {
            println!("         asks for sudo to write there");
        }
    } else {
        println!("client   {target}, already installed");
    }
    for g in &guests {
        println!("guest    {}: {} -> {target}", g.name, show(g.version));
    }
    for name in &stopped {
        println!("guest    {name}: stopped, left as it is");
    }
    if client.is_none() && guests.is_empty() {
        println!("nothing to upgrade");
        return Ok(0);
    }
    if !guests.is_empty() {
        println!("Containers in the guests keep running. The guests' Docker API restarts.");
    }
    if target < current || guests.iter().any(|g| g.version.is_some_and(|v| target < v)) {
        println!("This is an OLDER version: it may not read what the newer one wrote.");
    }
    if args.check {
        return Ok(0);
    }
    if !args.yes && !confirmed()? {
        println!("Nothing was changed.");
        return Ok(0);
    }

    if let Some((name, new)) = client {
        let from = match new {
            Replacement::Kept(p) => p,
            Replacement::Published(asset, rel) => {
                eprintln!("fetching {asset}");
                rel.fetch(asset)?
            }
        };
        let installed = inst.dir().join(PROGRAM);
        inst.apply(&[(name, from)], || check_client(&installed, target))?;
        println!("client   {target} is installed and works");
    }

    let mut failed = Vec::new();
    for g in &guests {
        eprintln!("upgrading the engine in {}, which downloads it", g.name);
        match upgrade_guest(g, target) {
            Ok(()) => println!("guest    {}: {target} is installed and works", g.name),
            Err(e) => {
                eprintln!("guest {}: {e}", g.name);
                failed.push(g.name.as_str());
            }
        }
    }
    if failed.is_empty() {
        return Ok(0);
    }
    // The client is done and good. Running this again tries only what is left.
    Err(Error::Unavailable(format!(
        "not upgraded: {}. Run `delonix system upgrade --to v{target}` to try again",
        failed.join(", ")
    )))
}

/// Where the new client comes from.
enum Replacement<'a> {
    Kept(PathBuf),
    Published(&'static str, &'a Release),
}

fn confirmed() -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Err(Error::Invalid(
            "there is no terminal to confirm at: pass --yes to upgrade".into(),
        ));
    }
    print!("Continue? [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_lowercase().as_str(),
        "y" | "yes" | "s" | "sim"
    ))
}

/// The version a client says it is.
fn client_version(exe: &Path) -> std::result::Result<Version, String> {
    let out = Command::new(exe)
        .arg("--version")
        .output()
        .map_err(|e| format!("{} does not start: {e}", exe.display()))?;
    version::from_banner(&String::from_utf8_lossy(&out.stdout))
        .filter(|_| out.status.success())
        .ok_or_else(|| format!("{} does not start", exe.display()))
}

fn check_client(exe: &Path, target: Version) -> std::result::Result<(), String> {
    let got = client_version(exe)?;
    if got != target {
        return Err(format!("it says it is {got} and not {target}"));
    }
    host::refuse_client(exe).map_or(Ok(()), Err)
}

/// The running guests, and the names of the stopped ones. `only` limits both, and
/// naming one that does not exist or is stopped is an error.
fn guests(only: &[String]) -> Result<(Vec<Guest>, Vec<String>)> {
    let names = if only.is_empty() {
        machine::names(&machine::state_root()?)
    } else {
        only.to_vec()
    };
    let (mut up, mut stopped) = (Vec::new(), Vec::new());
    for name in names {
        if host::is_running(&name)? {
            let engine = host::engine_of(&name)?;
            let version = guest_version(&name, &engine)?;
            up.push(Guest {
                name,
                engine,
                version,
            });
        } else if only.is_empty() {
            stopped.push(name);
        } else {
            return Err(crate::machine_not_running(&name));
        }
    }
    Ok((up, stopped))
}

fn guest_version(name: &str, engine: &str) -> Result<Option<Version>> {
    let (_, said) = host::guest_script(name, &format!("{engine} --version"))?;
    Ok(version::from_banner(&said))
}

fn upgrade_guest(g: &Guest, target: Version) -> Result<()> {
    let Err(cause) = install_in_guest(g, target) else {
        return Ok(());
    };
    // Verified before it is written, so most failures change nothing.
    let now = guest_version(&g.name, &g.engine).ok().flatten();
    let end = match g.version {
        Some(old) if now != Some(old) => match install_in_guest(g, old) {
            Ok(()) => format!("version {old} was put back"),
            Err(e) => format!("putting {old} back ALSO failed: {e}"),
        },
        _ => format!("it still has {}", show(now)),
    };
    Err(Error::Unavailable(format!("{cause}\n{end}")))
}

fn install_in_guest(g: &Guest, v: Version) -> Result<()> {
    let script = linux::upgrade_script(&g.engine, &v.to_string());
    let (ok, said) = host::guest_script(&g.name, &script)?;
    if !ok {
        return Err(Error::Unavailable(format!(
            "the engine {v} was not installed:\n{}",
            tail(&said, 15)
        )));
    }
    match guest_version(&g.name, &g.engine)? {
        Some(got) if got == v => Ok(()),
        got => Err(Error::Unavailable(format!(
            "the installer finished and the engine says it is {}",
            show(got)
        ))),
    }
}

/// The last lines of an installer's output, where the reason is.
fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn only_system_upgrade_is_kept_from_the_guest() {
        assert!(is_ours(&words("system upgrade --check")));
        assert!(!is_ours(&words("system info")));
        assert!(!is_ours(&words("system")));
        assert!(!is_ours(&words("container run img system upgrade")));
    }

    #[test]
    fn the_arguments_parse_and_contradictions_are_refused() {
        use clap::CommandFactory;
        Args::command().debug_assert();
        let parse = |s: &str| Args::try_parse_from(&words(s)[1..]);
        let a = parse("system upgrade --to v0.4.0 --machine a --machine b -y").unwrap();
        assert_eq!(a.to.map(|v| v.to_string()).as_deref(), Some("0.4.0"));
        assert_eq!(a.machine, ["a", "b"]);
        for bad in [
            "system upgrade --to latest",
            "system upgrade --rollback --to v0.4.0",
            "system upgrade --client-only --machine a",
            // The guest would still go to the network.
            "system upgrade --from-dir /tmp/x",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_host_without_a_published_client_has_none() {
        assert_eq!(asset("macos", "aarch64"), Some("delonix-aarch64-macos"));
        assert_eq!(asset("macos", "x86_64"), None);
        assert_eq!(
            asset("windows", "x86_64"),
            Some("delonix-x86_64-windows.exe")
        );
    }

    #[test]
    fn the_reason_is_at_the_end_of_the_output() {
        assert_eq!(tail("a\nb\nc", 2), "b\nc");
        assert_eq!(tail("a", 5), "a");
    }
}
