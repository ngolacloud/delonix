//! The run specification checked on its own, before any side effect.
//!
//! Every check here reads only the [`RunOpts`] — no store, no host, no network —
//! so a combination of flags that cannot mean anything is refused before an
//! image is pulled, an address is leased or a process exists.

use crate::RunOpts;
use delonix_model::{Error, Result};

/// The container a `--net container:<name>` value names — Docker/Podman parity:
/// the new container joins the network namespace of an already-running one
/// (same IP, same published ports). `None` for every other `--net` value. PURE.
///
/// `container:` is a THIRD built-in mode alongside `host`/`none`: it names no
/// SDN network, so [`custom_net_name`] must exclude it (otherwise `container:db`
/// would be taken for a network literally named `container:db` and fail at
/// `check_network`).
pub fn net_container_target(net: &str) -> Option<&str> {
    net.strip_prefix("container:").filter(|n| !n.is_empty())
}

/// The custom network a `--net` value names: `private` (the rootless default),
/// `host`, `none` and `container:<name>` are the built-in modes, anything else is
/// a network. PURE.
pub fn custom_net_name(net: &str) -> Option<String> {
    (net != "private" && net != "host" && net != "none" && net_container_target(net).is_none())
        .then(|| net.to_string())
}

/// Every capability, by number. The kernel's names are here so that a run
/// specification is judged without the Linux adapter; a test there keeps this
/// list equal to the table the engine applies.
pub const CAPABILITIES: [&str; 41] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "DAC_READ_SEARCH",
    "FOWNER",
    "FSETID",
    "KILL",
    "SETGID",
    "SETUID",
    "SETPCAP",
    "LINUX_IMMUTABLE",
    "NET_BIND_SERVICE",
    "NET_BROADCAST",
    "NET_ADMIN",
    "NET_RAW",
    "IPC_LOCK",
    "IPC_OWNER",
    "SYS_MODULE",
    "SYS_RAWIO",
    "SYS_CHROOT",
    "SYS_PTRACE",
    "SYS_PACCT",
    "SYS_ADMIN",
    "SYS_BOOT",
    "SYS_NICE",
    "SYS_RESOURCE",
    "SYS_TIME",
    "SYS_TTY_CONFIG",
    "MKNOD",
    "LEASE",
    "AUDIT_WRITE",
    "AUDIT_CONTROL",
    "SETFCAP",
    "MAC_OVERRIDE",
    "MAC_ADMIN",
    "SYSLOG",
    "WAKE_ALARM",
    "BLOCK_SUSPEND",
    "AUDIT_READ",
    "PERFMON",
    "BPF",
    "CHECKPOINT_RESTORE",
];

/// The `--log-driver` names the engine acts on. The first five all mean the
/// container's own log file.
const LOG_DRIVERS: [&str; 7] = [
    "json",
    "json-file",
    "local",
    "k8s-file",
    "cri",
    "journald",
    "syslog",
];

/// Refuses the options that name something that does not exist. Each of these
/// was accepted, and the container ran without what was asked: `--cap-drop
/// NET_RAWW` left the capability in place while the operator believed it gone
/// (#1759). PURE.
fn check_option_values(o: &RunOpts) -> Result<()> {
    let refuse = |why: String| Err(Error::Invalid(why));
    for (flag, names) in [("--cap-add", &o.cap_add), ("--cap-drop", &o.cap_drop)] {
        for name in names {
            let upper = name.trim().to_ascii_uppercase();
            let bare = upper.strip_prefix("CAP_").unwrap_or(&upper);
            if bare != "ALL" && !CAPABILITIES.contains(&bare) {
                return refuse(format!(
                    "{flag} {name}: no such capability (the names are those of \
                     capabilities(7), with or without CAP_, or ALL)"
                ));
            }
        }
    }
    if let Some(d) = o.log_driver.as_deref().filter(|d| !d.is_empty()) {
        if !LOG_DRIVERS.contains(&d) {
            return refuse(format!(
                "--log-driver {d}: not supported ({})",
                LOG_DRIVERS.join(", ")
            ));
        }
    }
    if let Some(w) = o.workdir.as_deref().filter(|w| !w.is_empty()) {
        if !w.starts_with('/') {
            return refuse(format!("--workdir {w}: it must be an absolute path"));
        }
    }
    for d in &o.dns {
        if d.trim().parse::<std::net::IpAddr>().is_err() {
            return refuse(format!("--dns {d}: not an IP address"));
        }
    }
    if let Some(h) = o.hostname.as_deref().filter(|h| !h.is_empty()) {
        let known = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_');
        // 64 is the kernel's own limit (`HOST_NAME_MAX`).
        if h.len() > 64 || !h.chars().all(known) {
            return refuse(format!(
                "--hostname '{h}': letters, digits, '-', '.' and '_', at most 64 characters"
            ));
        }
    }
    if let Some(e) = o.env.iter().find(|e| e.is_empty() || e.starts_with('=')) {
        return refuse(format!("--env '{e}': the variable has no name"));
    }
    Ok(())
}

/// Refuses the flag combinations that cannot mean anything. PURE.
///
/// `--net-bps` without a custom network was checked only AFTER the workload had
/// been created: in the foreground the process ran to completion and the command
/// then failed, leaving the record behind; with `-d` the supervisor returned
/// first and the flag was accepted and silently ignored. Both measured.
pub fn check_run_opts(o: &RunOpts) -> Result<()> {
    check_option_values(o)?;
    // `--tmpfs` options split into mount flags and tmpfs data here, so an
    // unknown word is refused by name before anything exists instead of failing
    // as `EINVAL` inside the container's init (#1079).
    for spec in &o.tmpfs {
        crate::tmpfs::parse_tmpfs(spec).map_err(Error::Invalid)?;
    }
    // `--net container:<name>`: the netns (its address, its routes, its ports)
    // belongs to the TARGET, so every flag that would configure a network of
    // OUR own is incompatible — refused here, before anything is created, with a
    // message that names the target rather than the generic "requires --net
    // <network>" the checks below would give. Docker/Podman refuse the same set.
    if let Some(target) = net_container_target(&o.net) {
        if !o.ports.is_empty() {
            return Err(Error::Invalid(format!(
                "-p/--publish is not compatible with --net container:{target} — the network \
                 namespace belongs to '{target}'; publish the port when you run '{target}'"
            )));
        }
        if o.expose.is_some() {
            return Err(Error::Invalid(format!(
                "--expose is not compatible with --net container:{target} — the netns and its \
                 routes belong to '{target}'"
            )));
        }
        if o.ip.is_some() {
            return Err(Error::Invalid(format!(
                "--ip is not compatible with --net container:{target} — the address is '{target}'s"
            )));
        }
        if o.net_bps.is_some() || o.net_burst.is_some() {
            return Err(Error::Invalid(format!(
                "--net-bps/--net-burst are not compatible with --net container:{target} — shaping \
                 is a property of '{target}'s netns"
            )));
        }
        return Ok(());
    }
    if o.net_burst.is_some() && o.net_bps.is_none() {
        return Err(Error::Invalid(
            "--net-burst only makes sense together with --net-bps".into(),
        ));
    }
    let custom = custom_net_name(&o.net);
    if o.net_bps.is_some() && custom.is_none() {
        return Err(Error::Invalid(
            "--net-bps only applies with `--net <network>` (shaping is on the ingress veth)".into(),
        ));
    }
    // `--ip` with `--net host/none` has no SDN address to fix, and accepting it
    // there would silently do nothing.
    if o.ip.is_some() && custom.is_none() {
        return Err(Error::Invalid(
            "--ip requires --net <network> — a fixed address only makes sense on the SDN, not with --net host/none"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(net: &str) -> RunOpts {
        RunOpts {
            net: net.into(),
            ..Default::default()
        }
    }

    #[test]
    fn an_option_that_names_nothing_is_refused_by_name() {
        let one = |s: &str| vec![s.to_string()];
        let cases: Vec<(RunOpts, &str)> = vec![
            (
                RunOpts {
                    cap_drop: one("NET_RAWW"),
                    ..Default::default()
                },
                "NET_RAWW",
            ),
            (
                RunOpts {
                    cap_add: one("BOGUS"),
                    ..Default::default()
                },
                "BOGUS",
            ),
            (
                RunOpts {
                    log_driver: Some("bogus".into()),
                    ..Default::default()
                },
                "bogus",
            ),
            (
                RunOpts {
                    workdir: Some("rel".into()),
                    ..Default::default()
                },
                "rel",
            ),
            (
                RunOpts {
                    dns: one("bogus"),
                    ..Default::default()
                },
                "bogus",
            ),
            (
                RunOpts {
                    hostname: Some("bad host!".into()),
                    ..Default::default()
                },
                "bad host!",
            ),
            (
                RunOpts {
                    hostname: Some("h".repeat(65)),
                    ..Default::default()
                },
                "64",
            ),
            (
                RunOpts {
                    env: one("=x"),
                    ..Default::default()
                },
                "=x",
            ),
        ];
        for (o, named) in cases {
            let e = check_run_opts(&o).expect_err(named).to_string();
            assert!(e.contains(named), "{e}");
        }
    }

    #[test]
    fn the_usual_spellings_still_pass() {
        let o = RunOpts {
            cap_drop: vec!["all".into(), "CAP_NET_RAW".into()],
            cap_add: vec![
                "net_admin".into(),
                "ALL".into(),
                "CHECKPOINT_RESTORE".into(),
            ],
            log_driver: Some("json-file".into()),
            workdir: Some("/app".into()),
            dns: vec!["1.1.1.1".into(), "2606:4700:4700::1111".into()],
            hostname: Some("db_1.example".into()),
            env: vec!["A=".into(), "FROM_HOST".into(), "B=a=b".into()],
            ..Default::default()
        };
        check_run_opts(&o).expect("valid");
    }

    #[test]
    fn host_and_none_are_not_custom_networks() {
        assert_eq!(custom_net_name("host"), None);
        assert_eq!(custom_net_name("none"), None);
        assert_eq!(custom_net_name("pnet"), Some("pnet".to_string()));
    }

    #[test]
    fn container_join_is_a_third_built_in_mode_not_a_network() {
        // `container:<name>` names a container to share a netns with, never a
        // custom SDN network: `custom_net_name` must not route it to `attach`.
        assert_eq!(net_container_target("container:db"), Some("db"));
        assert_eq!(net_container_target("container:team/db"), Some("team/db"));
        assert_eq!(custom_net_name("container:db"), None);
        // Degenerate / unrelated values are not a join.
        assert_eq!(net_container_target("container:"), None);
        assert_eq!(net_container_target("host"), None);
        assert_eq!(net_container_target("pnet"), None);
        // A real network whose name merely contains the word is untouched.
        assert_eq!(
            custom_net_name("my-container-net"),
            Some("my-container-net".to_string())
        );
    }

    #[test]
    fn container_join_refuses_its_own_network_flags() {
        let join = || opts("container:db");
        // -p / --publish
        let mut o = join();
        o.ports = vec!["8080:80".into()];
        assert!(check_run_opts(&o).is_err());
        // --expose
        let mut o = join();
        o.expose = Some(80);
        assert!(check_run_opts(&o).is_err());
        // --ip
        let mut o = join();
        o.ip = Some("10.0.0.9".into());
        assert!(check_run_opts(&o).is_err());
        // --net-bps / --net-burst
        let mut o = join();
        o.net_bps = Some("1mbit".into());
        assert!(check_run_opts(&o).is_err());
        // Nothing of ours asked for: accepted.
        assert!(check_run_opts(&join()).is_ok());
    }

    #[test]
    fn net_bps_needs_a_custom_network() {
        let mut o = opts("none");
        o.net_bps = Some("1mbit".into());
        assert!(check_run_opts(&o).is_err());
        o.net = "host".into();
        assert!(check_run_opts(&o).is_err());
        o.net = "pnet".into();
        assert!(check_run_opts(&o).is_ok());
    }

    #[test]
    fn net_burst_needs_net_bps() {
        let mut o = opts("pnet");
        o.net_burst = Some("32kb".into());
        assert!(check_run_opts(&o).is_err());
        o.net_bps = Some("1mbit".into());
        assert!(check_run_opts(&o).is_ok());
    }

    #[test]
    fn a_fixed_ip_needs_a_custom_network() {
        let mut o = opts("host");
        o.ip = Some("10.200.0.9".into());
        assert!(check_run_opts(&o).is_err());
        o.net = "pnet".into();
        assert!(check_run_opts(&o).is_ok());
        assert!(check_run_opts(&opts("host")).is_ok());
    }
}
