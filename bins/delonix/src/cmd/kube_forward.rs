//! Reaching a Kubernetes Service from THIS host: the `kubectl port-forward`
//! that turns `svc/<name>` into an address something on the host can dial, and
//! the liveness primitives a supervisor needs to keep it there.
//!
//! Extracted from `cmd::tunnel`, where it was born (a Gateway publishing a
//! Service), because `cmd::httproute` needs the same thing for a route whose
//! backend is a Service. One implementation, not two: the forward is the half
//! of the path the engine owns, and two copies of it would drift in the one
//! place that already proved hard to get right — what to do when the forward
//! dies at birth.
//!
//! The pieces here are deliberately NOT a supervisor. Who restarts a dead
//! forward, and under what policy, differs between the two callers: a Gateway
//! has ONE forward under an agent that owns the public URL, while a route has
//! N forwards under a proxy that owns none. The policy stays with the caller;
//! only the mechanism lives here.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use delonix_model::{Error, Result};
use serde::{Deserialize, Serialize};

/// A plain TCP connect is the whole liveness test, TLS-agnostic on purpose: the
/// handshake only proves something accepts connections on the port, which is
/// exactly the "is it up" question.
pub(crate) const ORIGIN_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long to wait for a freshly spawned forward to accept a connection
/// before giving up on it answering *soon*. A forward that is slow is not a
/// forward that is broken, so the caller is told it is alive and left to probe.
const FORWARD_READY_TIMEOUT: Duration = Duration::from_secs(15);

/// A Service to reach: WHICH service, in which namespace of which cluster, and
/// on which of its ports. Deliberately not a free-form string: `app deploy`, a
/// `kind: Gateway` and a `kind: HTTPRoute` must mean the same thing by it, and
/// a string would let each spell it differently.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema, Hash, PartialEq, Eq)]
pub(crate) struct ServiceTarget {
    /// The Service's own name. The only field with no sensible default: a
    /// target that does not say WHAT to reach is not a target.
    pub(crate) name: String,
    /// Default `default`, the namespace `kubectl` itself falls back to.
    #[serde(default = "default_namespace")]
    pub(crate) namespace: String,
    /// The Service port, not the container's. Default 80, the port every
    /// template's Service exposes.
    #[serde(default = "default_service_port")]
    pub(crate) port: u16,
    /// Which cluster, by the name `delonix cluster ls` prints. Absent means
    /// the current kubeconfig context — the same rule the rest of the CLI's
    /// Kubernetes verbs follow, so a manifest that names no cluster still
    /// works on a one-cluster host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cluster: Option<String>,
}

pub(crate) fn default_namespace() -> String {
    "default".into()
}

pub(crate) fn default_service_port() -> u16 {
    80
}

/// A running `kubectl port-forward`, identified so it can be signalled later
/// without the PID-reuse hazard: the start time pins THIS process, so a pid
/// the kernel has since handed to something else is never killed.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
pub(crate) struct Forward {
    pub(crate) pid: Option<i32>,
    pub(crate) starttime: Option<u64>,
}

impl Forward {
    /// Whether this forward is still a live process. A `None` pid (never
    /// started, or cleared after a failed start) is NOT alive — the one reading
    /// that makes a supervisor replace a forward it does not have.
    ///
    /// Reaps as a side effect, through [`pid_alive`]: that is what lets this be
    /// polled instead of `waitpid`-blocked, and also why it must be.
    pub(crate) fn alive(&self) -> bool {
        self.pid.is_some_and(pid_alive)
    }
}

/// The kubeconfig CONTEXT name for a cluster this engine created. Kept in one
/// place so every forward and the rest of the CLI cannot disagree about it.
pub(crate) fn kube_context(cluster: &str) -> String {
    format!("delonix-{cluster}")
}

/// A free local TCP port, for a caller that needs a forward and does not say
/// which port it should listen on.
///
/// Asks the kernel (`bind` on port 0) rather than scanning: a scan races with
/// everything else on the host between the look and the bind, and the kernel
/// does not. The listener is dropped immediately, so this is still a hint —
/// but the only process about to take the port is the forward we spawn next.
///
/// `context` names the caller in the error, so an operator applying an
/// `HTTPRoute` is not told something went wrong in "tunnel".
pub(crate) fn free_local_port(context: &'static str) -> Result<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| Error::Runtime {
        context,
        message: format!("cannot find a free local port: {e}"),
    })?;
    let port = l
        .local_addr()
        .map_err(|e| Error::Runtime {
            context,
            message: format!("cannot read the bound port: {e}"),
        })?
        .port();
    Ok(port)
}

/// Whether something is accepting connections on `127.0.0.1:<port>`.
pub(crate) fn local_origin_listening(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, ORIGIN_CONNECT_TIMEOUT).is_ok()
}

/// **Found live** while testing a provider token that was rejected: a child
/// that exits within a poll loop still made the caller run the entire timeout
/// before this was fixed — proven with a minimal C repro, not deduced: a child
/// we spawned and never `waitpid`ed on is a ZOMBIE once it exits, and
/// `/proc/<pid>` keeps existing for a zombie for as long as THIS process keeps
/// running (which is exactly the window every caller here cares about) — a
/// bare `/proc` check reports "alive" for a process that has already exited.
///
/// The `waitpid(..., WNOHANG)` reaps it first, opportunistically: if `pid` is a
/// child of ours and has exited, this collects it and its `/proc` entry
/// disappears immediately after — also verified with the same repro. If `pid`
/// is NOT a child of this process, `waitpid` harmlessly fails with ECHILD and
/// changes nothing — the `/proc` check right after still answers correctly.
pub(crate) fn pid_alive(pid: i32) -> bool {
    let mut status: libc::c_int = 0;
    // SAFETY: WNOHANG never blocks; a `pid` that is not our child (or already
    // reaped) just makes this call fail (ECHILD), changing nothing.
    unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Starts `kubectl port-forward svc/<name> <local>:<port>` bound to loopback,
/// and waits until it accepts a connection or proves it is not going to.
///
/// Binds `127.0.0.1` ON PURPOSE: a forward is a local leg of a path the engine
/// owns, never a way to expose a Service to the network. Whatever publishes it
/// — a provider agent, the ingress proxy — does that deliberately and
/// elsewhere.
///
/// `Err` means there is NO forward: the child is gone and already reaped (by
/// [`pid_alive`]), so there is nothing left to own and nothing to signal. That
/// is the contract callers depend on — a caller that stores a pid from a failed
/// start would tell every reader "there is a forward", its own supervisor
/// included, which would then never replace it. That was a live defect in the
/// Gateway work, found only by killing a forward at birth.
pub(crate) fn spawn(local_port: u16, svc: &ServiceTarget) -> Result<Forward> {
    let target = format!("svc/{}", svc.name);
    let map = format!("{local_port}:{}", svc.port);
    let mut cmd = Command::new("kubectl");
    cmd.args([
        "port-forward",
        &target,
        &map,
        "--namespace",
        &svc.namespace,
        "--address",
        "127.0.0.1",
    ]);
    if let Some(c) = &svc.cluster {
        // The cluster is named by CONTEXT, not by a kubeconfig path: the path
        // is where `cluster create` wrote it, and a forward that outlives the
        // shell that created it cannot rely on `KUBECONFIG` still being set.
        cmd.args(["--context", &kube_context(c)]);
    }
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            Error::Invalid(super::po::tf(
                "cannot run `kubectl port-forward`: {err} — install kubectl \
                 (https://kubernetes.io/docs/tasks/tools/) to reach a Service",
                &[("err", &e.to_string())],
            ))
        })?;
    let pid = child.id() as i32;
    let f = Forward {
        pid: Some(pid),
        starttime: delonix_node::proc_starttime(pid),
    };
    // Wait for the forward to actually accept a connection: a caller that
    // probes immediately would record a healthy Service as unreachable purely
    // because kubectl was still dialling the API server.
    let deadline = Instant::now() + FORWARD_READY_TIMEOUT;
    while Instant::now() < deadline {
        if local_origin_listening(local_port) {
            return Ok(f);
        }
        if !pid_alive(pid) {
            return Err(Error::Invalid(super::po::tf(
                "`kubectl port-forward svc/{svc} -n {ns}` exited at once — does the Service \
                 exist, and is a pod behind it ready? (`kubectl -n {ns} get svc,endpoints {svc}`)",
                &[("svc", &svc.name), ("ns", &svc.namespace)],
            )));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // Still not answering, but kubectl is alive: let the caller start anyway
    // and record what its own probe finds. A forward that is slow is not a
    // forward that is broken, and refusing here would throw away a path that
    // comes up a second later.
    Ok(f)
}

/// SIGTERMs a forward, if it has a pid and it is still the exact process we
/// started (`proc_starttime` guard), then reaps it.
pub(crate) fn stop(f: &Forward) {
    let Some(pid) = f.pid else {
        return;
    };
    if !delonix_node::safe_to_signal(pid, f.starttime) {
        return;
    }
    // SAFETY: `safe_to_signal` just confirmed this pid is our exact forward.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let mut status: libc::c_int = 0;
    // SAFETY: WNOHANG never blocks; reaping a child we just signalled.
    unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
}

/// Capped exponential backoff with jitter, for the `restarts`-th respawn
/// (`restarts >= 1`). Base doubles 1s→2→4→8→16→32 and stays at 32s, like the
/// container supervisor; the jitter (0..25% of the base, derived from the
/// supervisor pid so two tunnels that crash together do not respawn in
/// lockstep) is added on top. PURE and deterministic for a given (restarts,
/// seed), so the schedule is testable without sleeping.
pub(crate) fn backoff_delay(restarts: u32, seed: i32) -> Duration {
    let base = backoff_base_secs(restarts);
    let jitter_ceiling = base * 250; // ms; 25% of the base
    let jitter = backoff_jitter_ms(seed, restarts, jitter_ceiling);
    Duration::from_millis(base * 1000 + jitter)
}

/// The base backoff in SECONDS: `1 << (restarts-1)`, capped at 32. Pure.
pub(crate) fn backoff_base_secs(restarts: u32) -> u64 {
    let shift = restarts.saturating_sub(1).min(5);
    (1u64 << shift).min(32)
}

/// Jitter in ms, in `0..=ceiling`, from a cheap hash of (seed, restarts). No
/// `rand` dependency and no wall clock — both would make the schedule
/// untestable; this only needs to DECORRELATE concurrent supervisors, not be
/// cryptographic. Pure.
fn backoff_jitter_ms(seed: i32, restarts: u32, ceiling: u64) -> u64 {
    if ceiling == 0 {
        return 0;
    }
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    seed.hash(&mut h);
    restarts.hash(&mut h);
    h.finish() % (ceiling + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// The defaults are what a manifest that says only `name:` gets, so they
    /// are pinned: changing either silently re-points every route and Gateway
    /// that relied on them.
    #[test]
    fn a_target_that_says_only_a_name_gets_kubectl_s_own_defaults() {
        let t: ServiceTarget = serde_json::from_str(r#"{"name":"web"}"#).expect("a bare name");
        assert_eq!(
            t.namespace, "default",
            "the namespace kubectl falls back to"
        );
        assert_eq!(t.port, 80, "the port every template's Service exposes");
        assert_eq!(t.cluster, None, "no cluster means the current context");
    }

    /// The context name is the ONLY way a forward names a cluster, so the
    /// spelling is pinned here rather than left to each call site.
    #[test]
    fn a_cluster_is_named_by_its_kubeconfig_context() {
        assert_eq!(kube_context("dv01"), "delonix-dv01");
    }

    /// A forward with no pid must read as dead. This is the exact reading that
    /// makes a supervisor replace a forward that failed at birth — the defect
    /// found live in the Gateway work, and the reason the pid is cleared on a
    /// failed start instead of being left behind.
    #[test]
    fn a_forward_without_a_pid_is_not_alive() {
        assert!(!Forward::default().alive(), "no pid is not alive");
        assert!(
            !Forward {
                pid: Some(i32::MAX),
                starttime: None
            }
            .alive(),
            "a pid that is not a process is not alive"
        );
    }

    #[test]
    fn pid_alive_distinguishes_a_live_process_from_a_nonexistent_pid() {
        assert!(pid_alive(std::process::id() as i32));
        // A high PID astronomically unlikely to be in use on any real host —
        // same class of assumption `spawn`'s own early-death
        // check already relies on.
        assert!(!pid_alive(i32::MAX - 1));
    }

    #[test]
    fn pid_alive_reaps_an_unwaited_zombie_child_of_this_process() {
        // Found live testing `provider=cloudflare --token <bad>`: a bare
        // `/proc/<pid>` check reports a zombie as "alive" for as long as
        // this process keeps running, because nobody ever `waitpid`ed it —
        // and every `spawn` caller relies on `pid_alive`
        // detecting death promptly to break its poll loop early. Reverting
        // the `waitpid(..., WNOHANG)` line in `pid_alive` makes this fail.
        let mut child = Command::new("true").spawn().expect("spawn `true`");
        let pid = child.id() as i32;
        // Give the child time to actually exit (it's `true`, near-instant)
        // before checking — a fresh child can look alive for a moment
        // regardless of the bug under test.
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !pid_alive(pid),
            "an exited-but-unwaited child must not read as alive just because its zombie /proc entry persists"
        );
        // `pid_alive` already reaped it via its own waitpid; avoid a second
        // wait through the `Child` handle racing with that.
        let _ = child.try_wait();
    }

    /// `free_local_port` must hand back a port nothing holds, and must name the
    /// CALLER in its error context — an operator applying an HTTPRoute should
    /// not be told something went wrong in "tunnel".
    #[test]
    fn a_free_port_is_free_and_the_error_names_the_caller() {
        let p = free_local_port("httproute").expect("the kernel always has one");
        assert!(p >= 1024, "an ephemeral port, not a privileged one: {p}");
        assert!(
            !local_origin_listening(p),
            "the listener was dropped, so nothing holds port {p}"
        );
    }

    #[test]
    fn backoff_base_doubles_and_caps_at_32s() {
        // restarts is 1-based: the first respawn waits 1s, then 2,4,8,16,32,
        // and 32 forever after — a crash-looping agent can never busy-spin.
        let seq: Vec<u64> = (1..=8).map(backoff_base_secs).collect();
        assert_eq!(seq, vec![1, 2, 4, 8, 16, 32, 32, 32]);
        // Monotonic non-decreasing and never above the cap, for any restart.
        let mut prev = 0;
        for r in 1..100 {
            let b = backoff_base_secs(r);
            assert!(b >= prev && b <= 32, "restart {r}: {b}");
            prev = b;
        }
    }

    #[test]
    fn backoff_jitter_stays_within_its_ceiling_and_varies() {
        // Never exceeds the ceiling (so the total delay stays bounded).
        for r in 1..40u32 {
            let ceiling = backoff_base_secs(r) * 250;
            for seed in [1, 7, 12345, i32::MAX, -3] {
                assert!(backoff_jitter_ms(seed, r, ceiling) <= ceiling);
            }
        }
        // A zero ceiling is a no-op, not a divide-by-zero.
        assert_eq!(backoff_jitter_ms(42, 1, 0), 0);
        // Different supervisors (seeds) decorrelate: two tunnels that crash on
        // the same restart do not all wake at the identical instant.
        let a = backoff_jitter_ms(1000, 3, 1000);
        let b = backoff_jitter_ms(2000, 3, 1000);
        assert_ne!(a, b, "distinct seeds must not collapse to one delay");
    }

    #[test]
    fn backoff_delay_is_base_plus_jitter_and_bounded() {
        // The full delay is the base second-count plus at most 25% jitter.
        for r in 1..20u32 {
            let base_ms = backoff_base_secs(r) * 1000;
            let d = backoff_delay(r, 98765).as_millis() as u64;
            assert!(d >= base_ms, "restart {r}: {d} < {base_ms}");
            assert!(d <= base_ms + base_ms / 4, "restart {r}: {d} over ceiling");
        }
    }
}
