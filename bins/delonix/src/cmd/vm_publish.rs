//! A VM publishes a port on the host, the way a container does (ADR-0130).
//!
//! `vm create --publish` and the `spec.ports` of `kind: VirtualMachine` come in
//! here: each spec is expanded (a range is one publish per port, as for
//! `container run -p`), normalised to the canonical `addr:hostPort:guestPort/proto`
//! (the bind address made explicit, `127.0.0.1` by default — D1, the owner's
//! answer 1) and refused by name when its host port is already held (D3), before
//! anything of the VM exists.
//!
//! A VM holds its published ports for as long as its record exists: `vm stop`
//! keeps them, `vm destroy` releases them with the record. So the holders a new
//! publish is checked against are the records of the other VMs, the live
//! containers, and any host process this engine does not track.

use std::path::Path;

use delonix_model::{Error, Result};

/// How the operator asked for the ports — it decides the ready-to-copy way out a
/// refusal prints, so the recipe is the one they would actually retype.
#[derive(Clone, Copy)]
pub(crate) enum Asked<'a> {
    /// `delonix vm create <name> --publish …`.
    Flag(&'a str),
    /// `spec.ports` of the `kind: VirtualMachine` named here.
    Manifest(&'a str),
    /// `delonix vm update <name> --publish-add …`.
    Update(&'a str),
}

impl Asked<'_> {
    fn vm(self) -> String {
        match self {
            Asked::Flag(n) | Asked::Manifest(n) | Asked::Update(n) => n.to_string(),
        }
    }

    /// The command (or manifest line) that publishes `guest` on host port `alt`.
    fn retry(self, alt: u32, guest: &str) -> String {
        match self {
            Asked::Flag(n) => format!("delonix vm create {n} --publish {alt}:{guest} ..."),
            Asked::Manifest(n) => {
                format!("ports: [\"{alt}:{guest}\"]    # in the VirtualMachine '{n}'")
            }
            Asked::Update(n) => format!("delonix vm update {n} --publish-add {alt}:{guest}"),
        }
    }
}

/// The published ports a VM may be created with: every spec expanded and
/// normalised, then checked against every other holder of its host port. The
/// first conflict is refused by name, with the ways out; nothing is created.
///
/// A port the VM itself forwards is busy on the host because of the VM, not
/// because someone else has it ([`forwarded_by`]). That is looked up HERE, from
/// `namespace` and the name in `asked`, and is not the caller's to pass: it was
/// an argument once, `stack apply` and `vm create` both passed an empty list,
/// and applying the same document twice was refused for the VM's own port.
pub(crate) fn resolve(
    base: &Path,
    asked: Asked<'_>,
    namespace: &str,
    specs: &[String],
) -> Result<Vec<String>> {
    let ports: Vec<String> = specs
        .iter()
        .map(|s| delonix_sdn::expand_publish_range(s).map_err(Error::from))
        .collect::<Result<Vec<_>>>()?
        .concat()
        .iter()
        .map(|s| delonix_sdn::normalize_publish_spec(s).map_err(Error::from))
        .collect::<Result<Vec<_>>>()?;
    // Nothing asked for, nothing to look up: most VMs publish no port.
    let own = match ports.is_empty() {
        true => Vec::new(),
        false => forwarded_by(&delonix_vm::list(base)?, namespace, &asked.vm()),
    };
    let mut seen: Vec<(String, String)> = Vec::new();
    for spec in &ports {
        let (addr, hp, gp, proto) = delonix_sdn::parse_publish_addr(spec)?;
        let key = (hp.clone(), proto.clone());
        if seen.contains(&key) {
            return Err(Error::Invalid(super::po::tf(
                "port {hp}/{proto} is published twice for VM '{vm}'",
                &[("hp", &hp), ("proto", &proto), ("vm", &asked.vm())],
            )));
        }
        seen.push(key);
        let port: u16 = hp.parse().map_err(|_| {
            Error::Invalid(super::po::tf("invalid host port '{hp}'", &[("hp", &hp)]))
        })?;
        let alt = port as u32 + 10000;
        let bind = delonix_sdn::publish_bind_addr(addr.as_deref());
        let transport = delonix_sdn::Proto::parse(&proto)?;
        if !delonix_sdn::can_bind_host_port(&bind, port, transport) {
            return Err(Error::Invalid(super::po::tf(
                "host port {hp} needs privilege to bind — rootless cannot publish \
                 ports below net.ipv4.ip_unprivileged_port_start\n\
                 \n\
                 fix it with:\n\
                 \x20 {retry}",
                &[
                    ("hp", &hp),
                    ("retry", &asked.retry(port as u32 + 8000, &gp)),
                ],
            )));
        }
        if let Some(owner) = vm_holding(base, &hp, Some(&asked.vm()))? {
            return Err(Error::Invalid(super::po::tf(
                "port {hp} is already published by VM '{owner}', which keeps it until it is destroyed\n\
                 \n\
                 fix it with ONE of these:\n\
                 \x20 delonix vm destroy {owner}    # releases port {hp}\n\
                 \x20 {retry}    # or publish on another port",
                &[
                    ("hp", &hp),
                    ("owner", &owner),
                    ("retry", &asked.retry(alt, &gp)),
                ],
            )));
        }
        let (_images, store) = super::util::open_stores()?;
        if let Some(owner) = super::container::port_owner(&store, &hp)? {
            return Err(Error::Invalid(super::po::tf(
                "port {hp} is already published by container '{owner}'\n\
                 \n\
                 fix it with ONE of these:\n\
                 \x20 delonix container stop {owner}    # stops whoever holds port {hp}\n\
                 \x20 {retry}    # or publish on another port",
                &[
                    ("hp", &hp),
                    ("owner", &owner),
                    ("retry", &asked.retry(alt, &gp)),
                ],
            )));
        }
        if !holds(&own, &hp) && delonix_sdn::host_port_busy(&bind, port, transport) {
            let who = delonix_sdn::host_port_owner_process(port)
                .unwrap_or_else(|| super::po::t("another process").to_string());
            return Err(Error::Invalid(super::po::tf(
                "port {hp}/{proto} is already in use on the host by {who} — not a delonix container or VM\n\
                 \n\
                 fix it with ONE of these:\n\
                 \x20 {retry}    # publish on another port\n\
                 \x20 ss -tlnp | grep :{hp}    # or find and stop whoever holds it",
                &[
                    ("hp", &hp),
                    ("proto", &proto),
                    ("who", &who),
                    ("retry", &asked.retry(alt, &gp)),
                ],
            )));
        }
    }
    Ok(ports)
}

/// The ports the VM `(namespace, name)` is forwarding right now. Only what it
/// was BOOTED with, and only while it is up: a stopped VM forwards nothing, and
/// a port waiting for the next boot is not forwarded yet, so whoever has either
/// of those is somebody else. **Pure.**
fn forwarded_by(vms: &[delonix_compute::Vm], namespace: &str, name: &str) -> Vec<String> {
    use delonix_model::records::Status;
    vms.iter()
        .filter(|v| v.name == name && super::vm::vm_ns(v) == namespace)
        .filter(|v| matches!(v.status, Status::Running | Status::Paused))
        .flat_map(|v| v.boot.published_ports.iter().cloned())
        .collect()
}

/// The VM whose record publishes host port `host_port`, other than `except`.
/// A record holds its ports whatever the VM's state: only `vm destroy` gives
/// them back (ADR-0130 D3). Used by `container run -p` too, so a container is
/// refused a port a VM holds, as a VM is refused one a container holds.
pub(crate) fn vm_holding(
    base: &Path,
    host_port: &str,
    except: Option<&str>,
) -> Result<Option<String>> {
    for vm in delonix_vm::list(base)? {
        if Some(vm.name.as_str()) == except {
            continue;
        }
        if vm
            .held_ports()
            .any(|p| holds(std::slice::from_ref(p), host_port))
        {
            return Ok(Some(vm.name));
        }
    }
    Ok(None)
}

/// `vm update --publish-rm`/`--publish-add` (ADR-0130 D1): the VM's next set of
/// published ports — its current one (a change already pending included)
/// without what `rm` names, plus `add` checked like a create's — recorded at
/// once. Returns the record and whether the change waits for the next boot.
pub(crate) fn update(
    base: &Path,
    name: &str,
    add: &[String],
    rm: &[String],
) -> Result<(delonix_compute::Vm, bool)> {
    let vm = delonix_vm::status(base, name)?;
    let mut next: Vec<String> = vm.next_published_ports().to_vec();
    for r in rm {
        let before = next.len();
        next.retain(|p| !removes(r, p));
        if next.len() == before {
            return Err(Error::Invalid(super::po::tf(
                "VM '{vm}' does not publish '{spec}' — `delonix describe vm {vm}` lists its ports",
                &[("vm", name), ("spec", r)],
            )));
        }
    }
    let added = resolve(base, Asked::Update(name), super::vm::vm_ns(&vm), add)?;
    for spec in &added {
        let (_, hp, _, proto) = delonix_sdn::parse_publish_addr(spec)?;
        let taken = next.iter().any(|p| {
            delonix_sdn::parse_publish_addr(p).is_ok_and(|(_, h, _, pr)| h == hp && pr == proto)
        });
        if taken {
            return Err(Error::Invalid(super::po::tf(
                "port {hp}/{proto} is already published by VM '{vm}' — remove it first with `--publish-rm {hp}`",
                &[("hp", &hp), ("proto", &proto), ("vm", name)],
            )));
        }
        next.push(spec.clone());
    }
    Ok(delonix_vm::set_published_ports(base, name, next)?)
}

/// Whether the `--publish-rm` operand `r` names the canonical port `p`:
/// `hostPort`, `hostPort/proto`, `hostIp:hostPort[/proto]` or the whole spec.
/// A part it leaves out matches anything. **Pure.**
fn removes(r: &str, p: &str) -> bool {
    let Ok((addr, hp, gp, proto)) = delonix_sdn::parse_publish_addr(p) else {
        return false;
    };
    let bind = delonix_sdn::publish_bind_addr(addr.as_deref());
    let (rest, want_proto) = match r.rsplit_once('/') {
        Some((rest, pr)) => (rest, Some(pr)),
        None => (r, None),
    };
    if want_proto.is_some_and(|w| w != proto) {
        return false;
    }
    let parts: Vec<&str> = rest.rsplitn(3, ':').collect();
    match parts.as_slice() {
        [h] => *h == hp.as_str(),
        // `ip:host` or `host:guest`: the left side decides which.
        [right, left] => {
            if left.parse::<u16>().is_ok() {
                *left == hp.as_str() && *right == gp.as_str()
            } else {
                *right == hp.as_str() && *left == bind.as_str()
            }
        }
        [g, h, ip] => *g == gp.as_str() && *h == hp.as_str() && *ip == bind.as_str(),
        _ => false,
    }
}

/// Whether one of `ports` (canonical specs) publishes `host_port`.
fn holds(ports: &[String], host_port: &str) -> bool {
    ports
        .iter()
        .filter_map(|p| delonix_sdn::parse_publish(p).ok())
        .any(|(hp, _, _)| hp == host_port)
}

/// On a backend whose forwarding ADR-0130 P2 has not built yet, a published
/// port is recorded and held but does not reach the guest: say so after a
/// create, rather than let the operator find out from a connection that never
/// answers.
pub(crate) fn warn_not_forwarded(vm: &delonix_compute::Vm) {
    if forwards(&vm.backend) {
        return;
    }
    let backend = vm.backend.clone();
    if let Some(list) = shown(&vm.boot.published_ports) {
        super::output::warn(&super::po::tf(
            "published ports recorded and held: {list} — the {backend} backend does not forward them to the guest yet (ADR-0130 P2)",
            &[("list", &list), ("backend", &backend)],
        ));
    }
}

/// Whether a VM on `backend` forwards its published ports to the guest
/// (ADR-0130 D2): the cloud-hypervisor VM, whose tap is on the engine's
/// network, takes the path a container's `-p` takes; a libvirt VM has them as
/// passt's forwards in user mode and through the engine's relay on a nat
/// network (a bridged one is refused them when it boots).
fn forwards(backend: &str) -> bool {
    matches!(backend, "cloud-hypervisor" | "libvirt")
}

/// Runs this binary as the published-port relay of a libvirt nat VM (ADR-0130
/// D2): registered by `main`, so the provider never re-runs "its own binary"
/// — in another process that would be another program.
pub(crate) struct PortRelay;

impl delonix_compute::ports::PortRelayLauncher for PortRelay {
    fn launch(&self, config: &Path, log: std::fs::File) -> std::io::Result<std::process::Child> {
        use std::os::unix::process::CommandExt;
        let exe = delonix_node::own_exe()?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg(delonix_vm::port_forward::SUBCOMMAND)
            .arg("--config")
            .arg(config)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::from(log));
        // SAFETY: setsid only, post-fork and pre-exec: the relay leaves the
        // CLI's session so it outlives this command, like the host `ingress-proxy`.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn()
    }
}

/// `delonix vm-port-forward --config <file>`: the relay `PortRelay` starts.
/// It tells `boot` on stdout whether it holds every port (`ready`, or
/// `error: <why>`), then serves until it is killed.
pub(crate) fn run_port_forward(config: &Path) -> Result<()> {
    use std::io::Write;
    let relay = match delonix_vm::port_forward::prepare(config) {
        Ok(r) => r,
        Err(why) => {
            println!("error: {why}");
            return Err(Error::Invalid(why));
        }
    };
    println!("ready");
    let _ = std::io::stdout().flush();
    // `boot` stops reading after that line: stdout must never be written
    // again, or the next write would fail on a closed pipe.
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        use std::os::unix::io::AsRawFd;
        // SAFETY: dup2 onto fd 1 of two fds this process owns.
        unsafe { libc::dup2(null.as_raw_fd(), 1) };
    }
    relay.serve();
    Ok(())
}

/// The published ports as `vm describe` and `vm ls` print them:
/// `127.0.0.1:8080→8000/tcp`, comma-separated; `None` when there are none.
pub(crate) fn shown(ports: &[String]) -> Option<String> {
    if ports.is_empty() {
        return None;
    }
    Some(
        ports
            .iter()
            .map(|p| match delonix_sdn::parse_publish_addr(p) {
                Ok((addr, hp, gp, proto)) => format!(
                    "{}:{hp}→{gp}/{proto}",
                    delonix_sdn::publish_bind_addr(addr.as_deref())
                ),
                Err(_) => p.clone(),
            })
            .collect::<Vec<_>>()
            .join(", "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-0130 P2: the cloud-hypervisor and libvirt VMs forward their
    /// ports, so the «not built yet» warning is for the rest.
    #[test]
    fn only_a_backend_without_forwarding_is_warned_about() {
        assert!(forwards("cloud-hypervisor"));
        assert!(forwards("libvirt"));
        assert!(!forwards("proxmox"));
    }

    #[test]
    fn a_record_holds_the_host_port_it_publishes_and_no_other() {
        let ports = vec![
            "127.0.0.1:8080:8000/tcp".to_string(),
            "0.0.0.0:5353:53/udp".to_string(),
        ];
        assert!(holds(&ports, "8080"));
        assert!(holds(&ports, "5353"));
        assert!(!holds(&ports, "8000"), "the guest port is not a host port");
        assert!(!holds(&[], "8080"));
    }

    /// D3: the record holds its ports whatever the VM's state (a VM made by
    /// `Vm::new` is not running), never against itself, and only its HOST ports.
    #[test]
    fn a_vm_record_holds_its_host_ports_against_everyone_but_itself() {
        let dir = tempfile::tempdir().unwrap();
        let st: delonix_state::JsonStore<delonix_compute::Vm> =
            delonix_state::JsonStore::open(delonix_compute::vm::vms_root(dir.path(), "default"))
                .unwrap();
        let mut vm = delonix_compute::Vm::new(
            "web".into(),
            "/d".into(),
            "/o".into(),
            1,
            "1G".into(),
            "ingress".into(),
            "tap".into(),
            "52:54:00:00:00:01".into(),
            String::new(),
        );
        vm.boot.published_ports = vec!["127.0.0.1:18080:8000/tcp".into()];
        st.save("web", &vm).unwrap();
        assert_eq!(
            vm_holding(dir.path(), "18080", None).unwrap().as_deref(),
            Some("web")
        );
        assert_eq!(vm_holding(dir.path(), "18080", Some("web")).unwrap(), None);
        assert_eq!(vm_holding(dir.path(), "8000", None).unwrap(), None);
    }

    /// The port a VM forwards is its own only while it does: same name AND
    /// namespace, up, and from this boot. Each `false` row is a port that is
    /// busy because of somebody else, and must stay refused.
    #[test]
    fn a_vm_owns_the_host_ports_it_is_forwarding_and_no_others() {
        use delonix_model::records::Status;
        let vm = |ns: &str, status: Status| {
            let mut v = delonix_compute::Vm::new(
                "web".into(),
                "/d".into(),
                "/o".into(),
                1,
                "1G".into(),
                "ingress".into(),
                "tap".into(),
                "52:54:00:00:00:01".into(),
                String::new(),
            );
            v.namespace = ns.into();
            v.status = status;
            v.boot.published_ports = vec!["127.0.0.1:18080:8000/tcp".into()];
            v.pending_published_ports = Some(vec!["127.0.0.1:19090:9000/tcp".into()]);
            v
        };
        let owns =
            |v: delonix_compute::Vm, port: &str| holds(&forwarded_by(&[v], "default", "web"), port);
        assert!(owns(vm("default", Status::Running), "18080"));
        assert!(
            owns(vm("", Status::Running), "18080"),
            "no namespace is default"
        );
        assert!(owns(vm("default", Status::Paused), "18080"));
        assert!(
            !owns(vm("default", Status::Running), "19090"),
            "next boot's"
        );
        assert!(!owns(vm("default", Status::Stopped), "18080"));
        assert!(!owns(vm("default", Status::Crashed), "18080"));
        assert!(!owns(vm("ops", Status::Running), "18080"), "a homonym");
        assert!(forwarded_by(&[vm("default", Status::Running)], "default", "db").is_empty());
    }

    /// `--publish-rm` names a port by what the operator remembers of it; a
    /// part left out matches anything, a part given must match.
    #[test]
    fn publish_rm_names_a_port_by_any_prefix_of_its_spec() {
        let p = "127.0.0.1:8080:8000/tcp";
        for r in [
            "8080",
            "8080/tcp",
            "127.0.0.1:8080",
            "127.0.0.1:8080/tcp",
            "8080:8000",
            "127.0.0.1:8080:8000/tcp",
        ] {
            assert!(removes(r, p), "{r} should name {p}");
        }
        for r in ["8000", "8080/udp", "0.0.0.0:8080", "8080:9000", "9090"] {
            assert!(!removes(r, p), "{r} should not name {p}");
        }
    }

    /// A port added while the VM runs is held at once, against everyone but
    /// the VM itself (ADR-0130 D1, D3).
    #[test]
    fn a_pending_port_is_held_from_the_moment_it_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let st: delonix_state::JsonStore<delonix_compute::Vm> =
            delonix_state::JsonStore::open(delonix_compute::vm::vms_root(dir.path(), "default"))
                .unwrap();
        let mut vm = delonix_compute::Vm::new(
            "web".into(),
            "/d".into(),
            "/o".into(),
            1,
            "1G".into(),
            "ingress".into(),
            "tap".into(),
            "52:54:00:00:00:01".into(),
            String::new(),
        );
        vm.boot.published_ports = vec!["127.0.0.1:18080:8000/tcp".into()];
        vm.pending_published_ports = Some(vec!["127.0.0.1:19090:9000/tcp".into()]);
        st.save("web", &vm).unwrap();
        assert_eq!(
            vm_holding(dir.path(), "19090", None).unwrap().as_deref(),
            Some("web"),
            "the port the next boot publishes"
        );
        assert_eq!(
            vm_holding(dir.path(), "18080", None).unwrap().as_deref(),
            Some("web"),
            "the port the running VM still forwards"
        );
        assert_eq!(vm_holding(dir.path(), "19090", Some("web")).unwrap(), None);
    }

    #[test]
    fn shown_names_the_bind_address_the_host_port_and_the_guest_port() {
        assert_eq!(shown(&[]), None);
        assert_eq!(
            shown(&[
                "127.0.0.1:8080:8000/tcp".to_string(),
                "0.0.0.0:5353:53/udp".to_string()
            ])
            .as_deref(),
            Some("127.0.0.1:8080→8000/tcp, 0.0.0.0:5353→53/udp")
        );
    }

    #[test]
    fn the_retry_is_the_form_the_operator_used() {
        assert_eq!(
            Asked::Flag("web").retry(18080, "8000"),
            "delonix vm create web --publish 18080:8000 ..."
        );
        assert_eq!(
            Asked::Manifest("web").retry(18080, "8000"),
            "ports: [\"18080:8000\"]    # in the VirtualMachine 'web'"
        );
    }
}
