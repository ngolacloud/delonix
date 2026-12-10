//! Starting the workload (`docs/discovery/54_P2_COMPUTE_RUN.md`, step 3c).
//!
//! [`Launch`] is the intent of a start — where the root filesystem is, which
//! network the process joins or creates, which namespaces it inherits — and
//! [`WorkloadRuntime`] is the port that turns it into a running process. The
//! decision of who becomes the process's parent (a supervisor, or the caller)
//! and the cleanup of a start that never happened are the use case, [`start`].

use crate::{Container, Mount};
use delonix_model::records::Status;
use delonix_model::Result;

use crate::RunOpts;

/// What a start needs besides the container record.
#[derive(Debug, Clone, Default)]
pub struct Launch {
    pub rootfs: String,
    pub mounts: Vec<Mount>,
    pub detach: bool,
    /// Allocate a pty for a foreground run (`-t`). Only acts when `!detach`;
    /// the engine pumps the pty master to the operator's stdio. See
    /// [`crate::RunOpts::tty`].
    pub tty: bool,
    /// Keep the operator's stdin (`-i`) for a foreground run without a pty.
    /// See [`crate::RunOpts::stdin_open`].
    pub stdin_open: bool,
    /// The re-exec's pass inside a custom network's or a pod's namespace.
    pub second_pass: bool,
    /// `--net none`.
    pub net_none: bool,
    /// The custom network the container is on, if any.
    pub custom_net: Option<String>,
    /// A pod member.
    pub pod: bool,
    /// The address on the custom network or the pod.
    pub attached_ip: Option<String>,
    /// Ports published through the container's own slirp (see [`slirp_ports`]).
    pub slirp_ports: Vec<String>,
    /// The DEFAULT rootful network (`--net private`, the unset default) when the
    /// engine runs with privilege: the container gets a netns of its own with a
    /// veth+bridge NAT uplink (MASQUERADE in `nft`), the rootful analogue of
    /// [`Self::rootless_uplink`] — slirp4netns is a rootless-only mechanism and
    /// does not serve rootful. Set when rootful, no `--net`, no custom network, no
    /// pod, first pass. Feeds [`Self::new_netns`]; the veth hook is attached by the
    /// adapter instead of a slirp. Carries [`Self::uplink_ip`], the address the
    /// container gets on the uplink bridge.
    pub rootful_uplink: bool,
    /// The address the rootful uplink gives the container on the NAT bridge
    /// (`None` unless [`Self::rootful_uplink`]). The veth hook addresses the
    /// container's `eth0` with it.
    pub uplink_ip: Option<String>,
    /// The DEFAULT rootless network (`--net private`, the unset default): the
    /// container gets a netns of its own with a slirp4netns outbound uplink, even
    /// with no published ports — the Podman-rootless model, replacing the old
    /// `--net host` default. Set only when rootless and no other mode was asked
    /// for; `--net host` clears it (back to sharing the host netns). On rootful
    /// it stays false (that path is governed separately).
    pub rootless_uplink: bool,
    /// The pod infra container whose IPC/UTS a member joins.
    pub pod_infra_pid: Option<i32>,
    /// k8s `shareProcessNamespace`: the member also joins the infra's PID
    /// namespace (not just IPC/UTS), so the pod's containers see each other's
    /// processes. Only meaningful alongside `pod_infra_pid` on the re-exec pass.
    pub pod_shared_pid: bool,
    /// ADR-0092: a per-pod PID-namespace anchor ("pause") this member joins on THIS
    /// pass, decoupled from `pod_infra_pid` (PID only, never IPC/UTS) and UNGATED by
    /// `second_pass` — the CRI's root `shareProcessNamespace` path is single-pass and
    /// root can `setns(CLONE_NEWPID)` without a holder user namespace.
    pub pod_pidns_pid: Option<i32>,
    /// The AppArmor profile to apply, `unconfined` included.
    pub apparmor: Option<String>,
    /// Where the process's output goes, if anywhere.
    pub log_path: Option<String>,
    /// The record already exists and this start replaces its incarnation — a
    /// `start` of a stopped container, not a `run`. A record removed while the
    /// start runs then stays removed, and the start is refused.
    pub replaces_record: bool,
    /// `--rm`: the container goes away when its process exits. Under a
    /// supervisor, the supervisor removes it after the last exit (the policy
    /// restarts nothing more); it is the one process still there to do it.
    pub auto_remove: bool,
}

impl Launch {
    /// A netns of its own: `--net none`, ports through its own slirp, the default
    /// rootless uplink, or the default rootful veth+bridge uplink — never on the
    /// re-exec's pass, which already runs inside the right one.
    pub fn new_netns(&self) -> bool {
        !self.second_pass
            && (self.net_none
                || !self.slirp_ports.is_empty()
                || self.rootless_uplink
                || self.rootful_uplink)
    }

    /// Whether a slirp4netns uplink must be attached to the new netns: either for
    /// published ports (`-p`) or for the default rootless outbound uplink. NOT for
    /// `--net none` (a netns with deliberately no connectivity), and NOT for the
    /// rootful uplink (which wires veth+bridge, not slirp — see [`Self::wants_started_hook`]).
    pub fn wants_slirp(&self) -> bool {
        !self.slirp_ports.is_empty() || self.rootless_uplink
    }

    /// Whether the new netns needs the post-start hook run at all — the slirp
    /// (rootless) OR the veth+bridge (rootful) uplink. `--net none` wants a netns
    /// with no connectivity, so it is excluded. Gated on [`Self::new_netns`] by the
    /// caller so the re-exec pass never re-attaches.
    pub fn wants_started_hook(&self) -> bool {
        self.wants_slirp() || self.rootful_uplink
    }

    /// On the re-exec's pass the process inherits the holder's user namespace
    /// instead of creating its own.
    pub fn userns(&self, container: &Container) -> bool {
        container.userns && !self.second_pass
    }

    pub fn inherit_userns(&self) -> bool {
        self.second_pass
    }

    /// Pod IPC/UTS sharing only means something on the re-exec's pass, already in
    /// the holder's user namespace where `setns` has privilege.
    pub fn pod_infra_pid(&self) -> Option<i32> {
        if self.second_pass {
            self.pod_infra_pid
        } else {
            None
        }
    }

    /// Whether this member joins the infra's PID namespace too — only on the
    /// re-exec pass, and only when there is an infra to join. Same gating as
    /// [`Self::pod_infra_pid`].
    pub fn pod_shared_pid(&self) -> bool {
        self.second_pass && self.pod_shared_pid && self.pod_infra_pid.is_some()
    }

    /// ADR-0092: the per-pod PID-namespace anchor to join on THIS pass. UNGATED by
    /// `second_pass` — the root `shareProcessNamespace` path is single-pass. PID
    /// only; `pod_infra_pid()`/`pod_shared_pid()` (IPC/UTS + native PID) are
    /// untouched, so an anchor here never changes IPC/UTS isolation.
    pub fn pod_pidns_pid(&self) -> Option<i32> {
        self.pod_pidns_pid
    }
}

/// The ports published through the container's own slirp. PURE.
///
/// Only without a custom network and outside a pod. A pod member was once
/// included: its netns belongs to the pod, so a SECOND slirp claimed a host port
/// the ingress had already published, and traffic reached neither (measured).
pub fn slirp_ports(custom_net: bool, pod: bool, ports: &[String]) -> Vec<String> {
    if custom_net || pod {
        Vec::new()
    } else {
        ports.to_vec()
    }
}

/// A restart policy that keeps a supervisor around. PURE.
pub fn policy_supervised(policy: &str) -> bool {
    matches!(
        policy.split(':').next().unwrap_or(""),
        "always" | "unless-stopped" | "on-failure"
    )
}

/// Refuses `--rm` with a restart policy that brings the container back. PURE.
///
/// The two ask for opposite things when the process exits: remove it, or start
/// it again. Docker refuses the pair («Conflicting options: --restart and
/// --rm»), and so does this, before anything is pulled or prepared.
pub fn check_auto_remove(rm: bool, restart: &str) -> Result<()> {
    if rm && policy_supervised(restart) {
        return Err(delonix_model::Error::Invalid(format!(
            "--rm and --restart {restart} conflict: --rm removes the container when it exits, the policy starts it again — pick one"
        )));
    }
    Ok(())
}

/// Every detached start is supervised when the caller can fork: only the real
/// parent can collect the exit code, whatever the restart policy. PURE.
pub fn should_supervise(_policy: &str, detach: bool, forkable: bool) -> bool {
    detach && forkable
}

/// Runs the workload.
pub trait WorkloadRuntime {
    /// Starts the process with the caller as its parent. In the foreground it
    /// returns once the process has exited, with its status.
    fn create(&self, container: &mut Container, launch: &Launch) -> Result<Status>;
    /// Starts the process under a detached supervisor that becomes its parent.
    fn supervise(&self, container: &mut Container, launch: &Launch, policy: &str) -> Result<()>;
    /// Removes what a start that never happened left behind (rootfs, directory),
    /// unless a record of the container exists.
    fn discard_unstarted(&self, id: &str);
}

/// How a start ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Started {
    /// A supervisor owns the process.
    Supervised,
    /// The caller owned it; in the foreground, this is its final status.
    Created(Status),
}

/// Starts the container: under a supervisor for a detached start the caller can
/// fork for, otherwise as the caller's child. A refused start discards what it
/// left behind.
pub fn start<W: WorkloadRuntime>(
    o: &RunOpts,
    container: &mut Container,
    launch: &Launch,
    runtime: &W,
) -> Result<Started> {
    container.health = o.health.clone();
    container.no_healthcheck = o.no_healthcheck;
    if should_supervise(&o.restart, o.detach, !o.no_supervisor) {
        if policy_supervised(&o.restart) {
            container.restart_policy = Some(o.restart.clone());
        }
        if let Err(e) = runtime.supervise(container, launch, &o.restart) {
            runtime.discard_unstarted(&container.id);
            return Err(e);
        }
        return Ok(Started::Supervised);
    }
    match runtime.create(container, launch) {
        Ok(status) => Ok(Started::Created(status)),
        Err(e) => {
            runtime.discard_unstarted(&container.id);
            Err(e)
        }
    }
}

/// Decide whether a container should be restarted, given the policy, the state
/// it died with, and how many times it's already been restarted. **Pure**
/// function — the restart state machine is tested without cloning any processes.
///
/// Docker semantics: `no` never; `on-failure[:max]` only on exit ≠ 0 (or signal),
/// up to `max` attempts (no `max` = no limit); `always`/`unless-stopped` always.
/// The real distinction between `always` and `unless-stopped` is what happens on
/// **host reboot** (`unless-stopped` doesn't resurrect a container the user
/// stopped) — without a daemon doing a boot-time reconcile, here the two behave
/// the same WHILE ALIVE; documented so as not to promise what isn't there.
pub fn should_restart(policy: &str, status: &Status, restarts: u32) -> bool {
    use Status as S;
    let failed = matches!(status, S::Failed(_) | S::Crashed);
    let (kind, max) = match policy.split_once(':') {
        Some((k, m)) => (k, m.parse::<u32>().ok()),
        None => (policy, None),
    };
    match kind {
        "always" | "unless-stopped" => true,
        "on-failure" => failed && max.map(|m| restarts < m).unwrap_or(true),
        _ => false, // "no" and anything unknown: don't restart
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rm_is_refused_only_with_a_policy_that_restarts() {
        use super::check_auto_remove;
        for p in ["always", "unless-stopped", "on-failure", "on-failure:3"] {
            let err = check_auto_remove(true, p).unwrap_err().to_string();
            assert!(err.contains("--rm and --restart"), "{p}: {err}");
        }
        assert!(check_auto_remove(true, "no").is_ok());
        assert!(check_auto_remove(true, "").is_ok());
        assert!(check_auto_remove(false, "always").is_ok());
    }

    #[test]
    fn restart_policy_docker_semantics() {
        use delonix_model::records::Status as S;
        // `no` (and unknown ones): never restarts, however it died.
        for st in [S::Stopped, S::Failed(1), S::Crashed] {
            assert!(!should_restart("no", &st, 0));
            assert!(!should_restart("qualquer-coisa", &st, 0));
        }
        // `always`/`unless-stopped`: always, even on a clean exit.
        for p in ["always", "unless-stopped"] {
            assert!(should_restart(p, &S::Stopped, 0));
            assert!(should_restart(p, &S::Failed(1), 99));
            assert!(should_restart(p, &S::Crashed, 99));
        }
        // `on-failure`: only on failure; exit 0 stops.
        assert!(!should_restart("on-failure", &S::Stopped, 0));
        assert!(should_restart("on-failure", &S::Failed(2), 0));
        assert!(should_restart("on-failure", &S::Crashed, 0));
        // `on-failure:max` respects the cap (the `max` counts RESTARTS already done).
        assert!(should_restart("on-failure:3", &S::Failed(1), 2));
        assert!(!should_restart("on-failure:3", &S::Failed(1), 3));
        assert!(!should_restart("on-failure:0", &S::Failed(1), 0));
        // `on-failure` without `max` has no cap.
        assert!(should_restart("on-failure", &S::Failed(1), 10_000));
    }

    use super::*;
    use delonix_model::Error;
    use std::cell::RefCell;

    #[derive(Default)]
    struct FakeRuntime {
        calls: RefCell<Vec<String>>,
        fail: bool,
    }

    impl WorkloadRuntime for FakeRuntime {
        fn create(&self, c: &mut Container, _: &Launch) -> Result<Status> {
            self.calls.borrow_mut().push(format!("create {}", c.id));
            if self.fail {
                return Err(Error::Invalid("clone failed".into()));
            }
            Ok(Status::Stopped)
        }
        fn supervise(&self, c: &mut Container, _: &Launch, policy: &str) -> Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("supervise {} {policy}", c.id));
            if self.fail {
                return Err(Error::Invalid("clone failed".into()));
            }
            Ok(())
        }
        fn discard_unstarted(&self, id: &str) {
            self.calls.borrow_mut().push(format!("discard {id}"));
        }
    }

    fn container() -> Container {
        Container::new(
            "c1".into(),
            "web".into(),
            "img".into(),
            vec!["sh".into()],
            "64M".into(),
        )
    }

    #[test]
    fn a_detached_start_is_supervised_and_records_a_supervised_policy() {
        let rt = FakeRuntime::default();
        let o = RunOpts {
            detach: true,
            restart: "on-failure:3".into(),
            ..Default::default()
        };
        let mut c = container();
        assert_eq!(
            start(&o, &mut c, &Launch::default(), &rt).unwrap(),
            Started::Supervised
        );
        assert_eq!(c.restart_policy.as_deref(), Some("on-failure:3"));
        assert_eq!(*rt.calls.borrow(), ["supervise c1 on-failure:3"]);

        let o = RunOpts {
            detach: true,
            restart: "no".into(),
            ..Default::default()
        };
        let mut c = container();
        start(&o, &mut c, &Launch::default(), &FakeRuntime::default()).unwrap();
        assert_eq!(c.restart_policy, None);
    }

    #[test]
    fn foreground_or_unforkable_is_created_by_the_caller() {
        let rt = FakeRuntime::default();
        let mut c = container();
        let o = RunOpts {
            restart: "always".into(),
            ..Default::default()
        };
        assert_eq!(
            start(&o, &mut c, &Launch::default(), &rt).unwrap(),
            Started::Created(Status::Stopped)
        );
        let o = RunOpts {
            detach: true,
            no_supervisor: true,
            ..Default::default()
        };
        start(&o, &mut container(), &Launch::default(), &rt).unwrap();
        assert_eq!(*rt.calls.borrow(), ["create c1", "create c1"]);
    }

    #[test]
    fn a_refused_start_discards_what_it_left() {
        for detach in [true, false] {
            let rt = FakeRuntime {
                fail: true,
                ..Default::default()
            };
            let o = RunOpts {
                detach,
                ..Default::default()
            };
            assert!(start(&o, &mut container(), &Launch::default(), &rt).is_err());
            assert_eq!(
                rt.calls.borrow().last().map(String::as_str),
                Some("discard c1")
            );
        }
    }

    #[test]
    fn the_namespaces_follow_the_pass() {
        let first = Launch {
            slirp_ports: vec!["8080:80".into()],
            pod_infra_pid: Some(7),
            pod_shared_pid: true,
            ..Default::default()
        };
        let mut c = container();
        c.userns = true;
        assert!(first.new_netns() && first.userns(&c) && !first.inherit_userns());
        assert_eq!(first.pod_infra_pid(), None);
        // Shared PID follows the same pass gate as the infra pid: nothing on the
        // first pass, honored on the re-exec pass.
        assert!(!first.pod_shared_pid());
        let second = Launch {
            second_pass: true,
            ..first
        };
        assert!(!second.new_netns() && !second.userns(&c) && second.inherit_userns());
        assert_eq!(second.pod_infra_pid(), Some(7));
        assert!(second.pod_shared_pid());
        // Asked for, but no infra to join → not shared.
        assert!(!Launch {
            second_pass: true,
            pod_shared_pid: true,
            pod_infra_pid: None,
            ..Default::default()
        }
        .pod_shared_pid());
        assert!(Launch {
            net_none: true,
            ..Default::default()
        }
        .new_netns());
    }

    #[test]
    fn slirp_ports_only_without_a_network_or_a_pod() {
        let p = vec!["8080:80".to_string()];
        assert_eq!(slirp_ports(false, false, &p), p);
        assert!(slirp_ports(true, false, &p).is_empty());
        assert!(slirp_ports(false, true, &p).is_empty());
    }

    /// The default rootless uplink (`--net private`): its own netns WITH a slirp,
    /// even with no published ports. `--net none` also gets a netns but NO slirp.
    #[test]
    fn the_rootless_uplink_gets_a_netns_and_a_slirp() {
        let uplink = Launch {
            rootless_uplink: true,
            ..Default::default()
        };
        assert!(uplink.new_netns(), "default uplink must own a netns");
        assert!(uplink.wants_slirp(), "default uplink must attach a slirp");

        // `--net none`: a netns, but deliberately no connectivity (no slirp).
        let none = Launch {
            net_none: true,
            ..Default::default()
        };
        assert!(none.new_netns());
        assert!(!none.wants_slirp(), "--net none must NOT attach a slirp");

        // The host default (nothing set): shares the host netns, no slirp.
        let host = Launch::default();
        assert!(!host.new_netns());
        assert!(!host.wants_slirp());

        // The re-exec pass never re-creates the netns even with the flag set.
        let reexec = Launch {
            rootless_uplink: true,
            second_pass: true,
            ..Default::default()
        };
        assert!(
            !reexec.new_netns(),
            "re-exec pass must not re-create the netns"
        );
    }

    /// The default rootful uplink (`--net private` with privilege): its own netns
    /// WITH a hook, but NOT a slirp — the hook wires veth+bridge+NAT. `--net none`
    /// gets a netns and no hook.
    #[test]
    fn the_rootful_uplink_gets_a_netns_and_a_veth_hook_not_a_slirp() {
        let uplink = Launch {
            rootful_uplink: true,
            uplink_ip: Some("10.88.0.2".into()),
            ..Default::default()
        };
        assert!(uplink.new_netns(), "rootful uplink must own a netns");
        assert!(
            !uplink.wants_slirp(),
            "rootful uplink must NOT attach a slirp (veth, not slirp)"
        );
        assert!(
            uplink.wants_started_hook(),
            "rootful uplink must run the started hook (the veth wiring)"
        );

        // `--net none` gets a netns but no hook of any kind.
        let none = Launch {
            net_none: true,
            ..Default::default()
        };
        assert!(none.new_netns());
        assert!(!none.wants_started_hook(), "--net none wires nothing");

        // The rootless uplink also wants the hook (via `wants_slirp`).
        let rootless = Launch {
            rootless_uplink: true,
            ..Default::default()
        };
        assert!(rootless.wants_started_hook());

        // The re-exec pass never re-creates the netns, rootful flag or not.
        let reexec = Launch {
            rootful_uplink: true,
            second_pass: true,
            ..Default::default()
        };
        assert!(
            !reexec.new_netns(),
            "re-exec pass must not re-create the netns"
        );
    }
}
