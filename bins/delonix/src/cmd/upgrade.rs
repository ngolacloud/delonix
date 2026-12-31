//! `delonix system upgrade` on Linux (ADR-0119 D1): `docs/operations/upgrade-rollback.md`
//! as one command.
//!
//! `delonix_release` proves the release and swaps the files. What is here is what
//! only the engine knows: which files make up an installation, what "it works"
//! means on this node, and which processes still run the version that was
//! replaced. The macOS and Windows client has its own half, `delonix-machine`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use delonix_model::{Error, Result};
use delonix_release::{release, version, Installation, Release, Source, Version};

use super::po;

/// The servers a release ships beside `delonix`. Only the ones already installed
/// are upgraded; `delonix` refuses to run one of another version.
const SERVERS: [&str; 4] = [
    "delonix-cri",
    "delonix-mcp",
    "delonix-mgmt",
    "delonix-node-api",
];

#[derive(clap::Args)]
pub struct UpgradeArgs {
    /// The release to install (e.g. `v0.4.0`), older ones included. Default: the newest.
    #[arg(long, value_name = "VERSION")]
    to: Option<Version>,
    /// Take the release from a directory with its files, for a host with no
    /// internet: the binaries, `SHA256SUMS` and `SHA256SUMS.minisig`.
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    from_dir: Option<PathBuf>,
    /// Say what would change and stop.
    #[arg(long)]
    check: bool,
    /// Go back to the version the last upgrade replaced.
    #[arg(long, conflicts_with_all = ["to", "from_dir"])]
    rollback: bool,
    /// Also restart the `delonix-cri` service, which a Kubernetes node depends on.
    #[arg(long)]
    restart_cri: bool,
    /// Do not ask for confirmation.
    #[arg(short = 'y', long)]
    yes: bool,
}

/// The published names of a component, the best one for this CPU first.
fn assets(name: &str, arch: &str, v3: bool) -> Vec<String> {
    let mut out = vec![format!("{name}-{arch}-linux")];
    if arch == "x86_64" && v3 {
        out.insert(0, format!("{name}-{arch}-v3-linux"));
    }
    out
}

/// The x86-64-v3 build needs these; the same three `install.sh` looks for.
fn cpu_is_v3() -> bool {
    #[cfg(target_arch = "x86_64")]
    return std::is_x86_feature_detected!("avx2")
        && std::is_x86_feature_detected!("bmi2")
        && std::is_x86_feature_detected!("fma");
    #[cfg(not(target_arch = "x86_64"))]
    false
}

/// What to install: each component with the file of the release that provides it.
/// Empty when every installed file already is the release's.
fn pending(inst: &Installation, rel: &Release, names: &[String]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for name in names {
        let offered: Vec<String> = assets(name, std::env::consts::ARCH, cpu_is_v3())
            .into_iter()
            .filter(|a| rel.digest(a).is_some())
            .collect();
        let Some(best) = offered.first() else {
            return Err(Error::Unavailable(po::tf(
                "release {v} has no {name} for this machine ({arch})",
                &[
                    ("v", &rel.version().to_string()),
                    ("name", name),
                    ("arch", std::env::consts::ARCH),
                ],
            )));
        };
        // Either build of this version counts as installed.
        let have = release::sha256(&inst.dir().join(name))?;
        if !offered.iter().any(|a| rel.digest(a) == Some(&have)) {
            out.push((name.clone(), best.clone()));
        }
    }
    Ok(out)
}

pub fn run(args: UpgradeArgs) -> Result<()> {
    let inst = Installation::of(&delonix_node::own_exe()?, "delonix")?;
    let current: Version = env!("CARGO_PKG_VERSION").parse()?;

    let (target, files, download) = if args.rollback {
        let files = inst.previous();
        let old = files.iter().find(|(n, _)| n == "delonix");
        let Some((_, exe)) = old else {
            return Err(Error::NotFound(po::tf(
                "previous version kept in {dir}",
                &[("dir", &inst.dir().display().to_string())],
            )));
        };
        (version_of(exe).map_err(Error::Unavailable)?, files, None)
    } else {
        let wanted = match (&args.from_dir, args.to) {
            (None, None) => {
                let newest = release::latest()?;
                if newest < current {
                    println!(
                        "{}",
                        po::tf(
                            "delonix {current} is newer than the newest release, {newest}. Nothing to do; --to installs an older one",
                            &[("current", &current.to_string()), ("newest", &newest.to_string())],
                        )
                    );
                    return Ok(());
                }
                Some(newest)
            }
            (_, to) => to,
        };
        let source = args.from_dir.map_or(Source::Published, Source::Dir);
        let rel = Release::open(source, wanted)?;
        let mut names = vec!["delonix".to_string()];
        names.extend(inst.present(&SERVERS));
        let pending = pending(&inst, &rel, &names)?;
        if pending.is_empty() {
            println!(
                "{}",
                po::tf(
                    "delonix {v} is already installed in {dir}",
                    &[
                        ("v", &rel.version().to_string()),
                        ("dir", &inst.dir().display().to_string()),
                    ],
                )
            );
            return Ok(());
        }
        (rel.version(), Vec::new(), Some((rel, pending)))
    };

    let names: Vec<&str> = match &download {
        Some((_, p)) => p.iter().map(|(n, _)| n.as_str()).collect(),
        None => files.iter().map(|(n, _)| n.as_str()).collect(),
    };
    println!("{}", plan(&inst, current, target, &names, args.restart_cri));
    if args.check {
        return Ok(());
    }
    if !super::prune::confirm(
        args.yes,
        po::t("there is no terminal to confirm at: pass --yes to upgrade"),
        None,
        po::t("Continue? [y/N]"),
    )? {
        println!("{}", po::t("Nothing was changed."));
        return Ok(());
    }

    // `download` owns the directory the files are in, so it outlives the swap.
    let files = match &download {
        None => files,
        Some((rel, pending)) => {
            let mut files = Vec::new();
            for (name, asset) in pending {
                println!("{}", po::tf("fetching {asset}", &[("asset", asset)]));
                files.push((name.clone(), rel.fetch(asset)?));
            }
            files
        }
    };
    let exe = inst.dir().join("delonix");
    let before = Health::of(&exe);
    let outdated = servers_running(inst.dir());
    inst.apply(&files, || verify(&exe, target, &before))?;
    println!(
        "{}",
        po::tf(
            "delonix {v} is installed and works",
            &[("v", &target.to_string())]
        )
    );

    after(&exe, args.restart_cri, &outdated);
    Ok(())
}

fn plan(
    inst: &Installation,
    from: Version,
    to: Version,
    names: &[&str],
    restart_cri: bool,
) -> String {
    let mut out = vec![
        po::tf(
            "delonix {from} -> {to} in {dir}",
            &[
                ("from", &from.to_string()),
                ("to", &to.to_string()),
                ("dir", &inst.dir().display().to_string()),
            ],
        ),
        po::tf("  replaces: {names}", &[("names", &names.join(", "))]),
        po::t("  running containers keep running, each on the version that started it until it restarts").into(),
    ];
    if inst.needs_root() {
        out.push(po::t("  asks for sudo to write there").into());
    }
    if to < from {
        out.push(
            po::t("  this is an OLDER version: it may not read what the newer one wrote").into(),
        );
    }
    if names.contains(&"delonix-cri") && !restart_cri {
        out.push(po::t("  the delonix-cri service keeps the old version until you restart it (--restart-cri does)").into());
    }
    out.join("\n")
}

/// The version a binary says it is.
fn version_of(exe: &Path) -> std::result::Result<Version, String> {
    let why = match Command::new(exe).arg("--version").output() {
        Err(e) => e.to_string(),
        Ok(out) => {
            let said = version::from_banner(&String::from_utf8_lossy(&out.stdout));
            match said.filter(|_| out.status.success()) {
                Some(v) => return Ok(v),
                None => String::from_utf8_lossy(&out.stderr).trim().to_string(),
            }
        }
    };
    Err(po::tf(
        "{exe} does not start: {why}",
        &[("exe", &exe.display().to_string()), ("why", &why)],
    ))
}

/// What a version makes of this node, to compare the new one with the old.
///
/// Compared and not judged alone: a host may have had a finding for months, and
/// that is no reason to refuse an upgrade that might fix it.
#[derive(Debug, PartialEq)]
struct Health {
    /// `system doctor --strict` passes.
    doctor: bool,
    /// How many records each listing reads; `None` when it fails.
    records: [Option<usize>; 2],
}

const LISTINGS: [(&str, &[&str]); 2] = [
    ("containers", &["container", "ps", "-a", "-o", "json"]),
    ("VMs", &["vm", "ls", "-o", "json"]),
];

impl Health {
    fn of(exe: &Path) -> Self {
        let run = |args: &[&str]| {
            let out = Command::new(exe)
                .args(args)
                .stdin(Stdio::null())
                .output()
                .ok()?;
            out.status.success().then_some(out.stdout)
        };
        let count = |args: &[&str]| {
            let v: serde_json::Value = serde_json::from_slice(&run(args)?).ok()?;
            Some(v.as_array()?.len())
        };
        Self {
            doctor: run(&["system", "doctor", "--strict"]).is_some(),
            records: LISTINGS.map(|(_, args)| count(args)),
        }
    }

    /// Why `self` is worse than `before`, if it is.
    fn worse_than(&self, before: &Self) -> Option<String> {
        for (i, (what, _)) in LISTINGS.iter().enumerate() {
            match (before.records[i], self.records[i]) {
                (Some(_), None) => {
                    return Some(po::tf("it cannot list the {what}", &[("what", what)]))
                }
                (Some(b), Some(n)) if n < b => {
                    return Some(po::tf(
                        "it sees {n} {what} where there were {b}",
                        &[("n", &n.to_string()), ("b", &b.to_string()), ("what", what)],
                    ))
                }
                _ => {}
            }
        }
        (before.doctor && !self.doctor)
            .then(|| po::t("`delonix system doctor --strict` passed before and fails now").into())
    }
}

fn verify(exe: &Path, target: Version, before: &Health) -> std::result::Result<(), String> {
    let got = version_of(exe)?;
    if got != target {
        return Err(po::tf(
            "it says it is {got} and not {target}",
            &[("got", &got.to_string()), ("target", &target.to_string())],
        ));
    }
    match Health::of(exe).worse_than(before) {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// The long-lived servers started from `dir`: pid and command line.
///
/// Read BEFORE the swap, when the link in `/proc` still is the installed path.
fn servers_running(dir: &Path) -> Vec<(i32, String)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        let Ok(exe) = std::fs::read_link(e.path().join("exe")) else {
            continue;
        };
        if exe.parent() != Some(dir) {
            continue;
        }
        let raw = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
        let argv: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        if is_server(&exe, &argv) {
            out.push((pid, argv.join(" ")));
        }
    }
    out
}

/// A process that answers others until somebody stops it, as opposed to a
/// container's supervisor or a command that is about to end.
fn is_server(exe: &Path, argv: &[String]) -> bool {
    match exe.file_name().and_then(|n| n.to_str()) {
        Some("delonix") => argv.get(1).is_some_and(|a| a == "serve"),
        Some(name) => SERVERS.contains(&name),
        None => false,
    }
}

/// Move what outlives a command onto the new version. The upgrade is done and
/// good by now, so nothing here undoes it: what fails is said, with the command.
fn after(exe: &Path, restart_cri: bool, outdated: &[(i32, String)]) {
    // The network's control plane, inside the namespaces that keep the wires.
    if delonix_sdn::infra::status().holder_pid.is_some() {
        let ok = Command::new(exe)
            .args(["net", "netns", "up"])
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!(
                "{}",
                po::t("warning: the network control plane still runs the old version; run `delonix net netns up`")
            );
        }
    }
    let mut cri_done = false;
    if restart_cri {
        cri_done = systemctl_restart("delonix-cri");
        if !cri_done {
            eprintln!(
                "{}",
                po::t("warning: could not restart delonix-cri; run `sudo systemctl restart delonix-cri`")
            );
        }
    }
    for (pid, cmd) in outdated {
        if cri_done && cmd.contains("delonix-cri") {
            continue;
        }
        println!(
            "{}",
            po::tf(
                "still on the old version until you restart it: pid {pid}, {cmd}",
                &[("pid", &pid.to_string()), ("cmd", cmd)],
            )
        );
    }
}

fn systemctl_restart(unit: &str) -> bool {
    let mut c = if delonix_node::is_rootless() {
        let mut c = Command::new("sudo");
        c.arg("systemctl");
        c
    } else {
        Command::new("systemctl")
    };
    c.args(["restart", unit])
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_v3_cpu_prefers_its_build_and_falls_back_to_the_generic_one() {
        assert_eq!(
            assets("delonix-cri", "x86_64", true),
            ["delonix-cri-x86_64-v3-linux", "delonix-cri-x86_64-linux"]
        );
        assert_eq!(assets("delonix", "x86_64", false), ["delonix-x86_64-linux"]);
        assert_eq!(
            assets("delonix", "aarch64", true),
            ["delonix-aarch64-linux"]
        );
    }

    #[test]
    fn only_a_node_that_got_worse_undoes_an_upgrade() {
        let h = |doctor, containers, vms| Health {
            doctor,
            records: [containers, vms],
        };
        let before = h(true, Some(3), Some(1));
        assert_eq!(h(true, Some(3), Some(1)).worse_than(&before), None);
        // Something was created in the meantime.
        assert_eq!(h(true, Some(4), Some(1)).worse_than(&before), None);
        for bad in [
            h(true, None, Some(1)),
            h(true, Some(2), Some(1)),
            h(true, Some(3), None),
            h(false, Some(3), Some(1)),
        ] {
            assert!(bad.worse_than(&before).is_some(), "{bad:?}");
        }
        // What the old version could not do either is not the new one's fault.
        let ill = h(false, None, None);
        assert_eq!(h(false, None, None).worse_than(&ill), None);
    }

    #[test]
    fn a_supervisor_is_not_a_server_to_restart() {
        let argv = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let is = |exe: &str, a: &str| is_server(Path::new(exe), &argv(a));
        assert!(is("/b/delonix", "delonix serve docker-api"));
        assert!(is("/b/delonix-cri", "/b/delonix-cri"));
        assert!(!is("/b/delonix", "delonix container run -d nginx"));
        assert!(!is("/b/delonix", "delonix netns control"));
    }
}
