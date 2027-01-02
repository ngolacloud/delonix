//! `delonix-sdn` — Delonix Engine networking and firewall.
//!
//! Philosophy (from the architecture): **native netfilter, don't reinvent the firewall**.
//! This crate orchestrates the kernel tools — `ip` (iproute2) for
//! `bridge`/`veth`/`netns` and `nft` (nftables) for NAT and firewall — behind
//! a clean Rust API. It's the same pattern as `dockerd`, which invokes `iptables`.
//!
//! Network model (bridge, `docker0` style):
//! - bridge `delonix0` on a **free auto-detected** `/16` (avoids collision with
//!   Docker `172.17/16`, Podman `10.88/16` and the host's networks), with IP
//!   forwarding and `MASQUERADE`;
//! - each container gets a `veth` (`eth0`) attached to the bridge, with a
//!   deterministic IP derived from its id;
//! - the per-container firewall is a chain of its OWN in table `inet dlxing`,
//!   reached through a verdict map (`@fwmap`) keyed by IP — so dispatch costs
//!   the same with one container as with fifty.
//!
//! **The attach lives in [`infra`], not here.** This crate used to carry a
//! `Net` manager that ran `ip`/`nft` directly in the calling process; that is
//! gone (it could not work rootless, and with privilege it reached the HOST's
//! network, outside the isolation). Today the runtime creates the `netns` and
//! `infra::attach_container` asks the **holder** for the wiring over a control
//! socket.

mod error;

pub use error::{Error, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};

// Re-exported from `delonix-net-rules`, where they live: they are PURE rules,
// and a client computing the same value (the name of the bridge this engine
// creates) must get exactly the same answer. Re-exported rather than moving the
// callers: no call site in this crate had to change.
pub(crate) use delonix_net_rules::fnv32;
pub use delonix_net_rules::{
    bridge_name, derive_ip_in, derive_ula_in, in_vm_dhcp_pool, matches_labels, parse_overlay_peer,
    valid_ip_in_subnet, vm_dhcp_lease_ip, vm_dhcp_pool, vm_mac_of_ip, Cidr,
};

pub mod bpf;
pub mod cni;
pub mod discover;
mod flock;
pub mod gc;
/// The role ports and owner marks moved to the networking context (ADR-0059
/// F2a); re-exported under their old paths so no caller changes.
pub use delonix_networking::{gateway, ownership, segment};
pub mod infra;
pub mod ipam;
/// Rootful realization of the `macvlan`/`ipvlan` LAN drivers (see the module).
pub mod lan;
mod listen_queue;
/// KRN-0001: native netlink (currently the `link_exists` query), replacing `ip`.
mod netlink;
pub mod netops;
pub mod overlay;
mod pin_userns;
pub mod policy_nft;
pub mod provider_report;
pub mod route_plan;
pub mod run_network;
pub mod service_lb;
pub mod uplink;
pub mod vm_network;
pub mod wg;

/// ONE process-wide lock for the environment variables the tests rewrite.
///
/// # Why this exists, and why it is a type rather than a convention
///
/// `std::env` is process-global and `cargo test` runs the crate's tests on
/// several threads of ONE process. A test that writes `DELONIX_ROOT` changes
/// where EVERY concurrent test resolves its state.
///
/// This crate has already paid for that twice. The first time, `ipam`'s tests
/// each had a `static LOCK` of their own — and two distinct mutexes serialize
/// nothing, so a read-only root leaked into a concurrent `allocate` (see the
/// note in `ipam::tests`). That was fixed by sharing one mutex *inside*
/// `ipam`. The second time, measured 2026-08-29, was the same bug one module
/// over: `infra`'s `base_root_e_runtime_dir_honram_env_vars_explicitas` wrote
/// `DELONIX_ROOT` while holding **no lock at all**, because `ipam`'s mutex was
/// private to `ipam`. Reproduced 10 times out of 10 — the `ipam` test read a
/// root full of somebody else's leases, and the workspace battery needed a
/// second try to go green.
///
/// A third mutex would have been the same mistake a third time. So the lock is
/// not something a test is asked to remember: [`EnvGuard`] is the ONLY way to
/// write these variables, it cannot be constructed without taking the mutex,
/// and it restores what it found when it drops. `env_writes_all_go_through_the_guard`
/// fails the build if anyone reaches around it.
#[cfg(test)]
pub(crate) mod testenv {
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    static LOCK: Mutex<()> = Mutex::new(());

    thread_local! {
        /// Whether THIS thread holds [`LOCK`] — set by [`lock`], cleared by
        /// [`EnvGuard`]'s `Drop`.
        static HOLDS_LOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Called by every reader of the ambient roots (`DELONIX_ROOT`,
    /// `DELONIX_NET_RUNTIME_DIR`): a test thread that resolves them without
    /// holding the lock FAILS, on every run.
    ///
    /// # Why a check and not a review rule
    ///
    /// The lock serialises the WRITERS of the variables; the readers are
    /// production code and take no lock. So a test that reaches an ambient
    /// reader unpinned reads whichever root another test pinned at that
    /// instant — and if the path writes, it writes INTO that test's temp dir.
    /// Measured 2026-11-24 (CI `main`, run 45284855461, `test (arm64)`):
    /// `lan::tests::plan_refuses_a_non_lan_network` called
    /// `Network::default_bridge()` unpinned, `default_base_in` picked an octet
    /// and persisted `<root>/net/default-base` into the root of
    /// `ipam::tests_transactional::two_vms_on_one_dhcp_address_are_refused`
    /// while that test's [`TempRoot::close`] was removing it, and the removal
    /// failed with `Directory not empty`. With no root pinned, the same test
    /// wrote into the developer's real `~/.local/share/delonix`.
    ///
    /// The race needs two tests to overlap within microseconds; this check
    /// needs none, so the rule holds on every run instead of failing one CI
    /// run in a few hundred.
    ///
    /// libtest names each test's thread after the test. A thread a test
    /// spawns is unnamed and runs under the lock its test took (the test joins
    /// it before releasing), so unnamed threads — and `main`, where a
    /// single-threaded harness may run tests inline with nothing to race —
    /// are not checked.
    pub(crate) fn assert_pinned(reader: &str) {
        if HOLDS_LOCK.with(|h| h.get()) {
            return;
        }
        let thread = std::thread::current();
        let Some(test) = thread.name().filter(|n| *n != "main") else {
            return;
        };
        panic!(
            "test `{test}` resolved the ambient root through `{reader}` without holding \
             `crate::testenv::lock()`: it reads (and may write into) whichever root another \
             test pinned at that instant — pin one with `crate::testenv::TempRoot` or take \
             the lock"
        );
    }

    /// Holds the lock, and remembers what it overwrote.
    pub(crate) struct EnvGuard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(String, Option<OsString>)>,
    }

    /// Takes the process-wide lock. Blocks until any other test writing the
    /// environment is done. A poisoned mutex is recovered rather than
    /// propagated: one failing test must not cascade into every other.
    pub(crate) fn lock() -> EnvGuard {
        let guard = EnvGuard {
            _lock: LOCK.lock().unwrap_or_else(|e| e.into_inner()),
            saved: Vec::new(),
        };
        HOLDS_LOCK.with(|h| h.set(true));
        guard
    }

    impl EnvGuard {
        /// Remembers the ambient value the FIRST time a key is touched, so a
        /// test that writes the same key three times still restores the value
        /// the process started with.
        fn remember(&mut self, key: &str) {
            if !self.saved.iter().any(|(k, _)| k == key) {
                self.saved.push((key.to_string(), std::env::var_os(key)));
            }
        }

        pub(crate) fn set(&mut self, key: &str, value: impl AsRef<std::ffi::OsStr>) {
            self.remember(key);
            // SAFETY: single writer — the mutex in `_lock` is the only path here.
            unsafe { std::env::set_var(key, value) };
        }

        pub(crate) fn unset(&mut self, key: &str) {
            self.remember(key);
            // SAFETY: as above.
            unsafe { std::env::remove_var(key) };
        }
    }

    /// The guard is worth nothing if the next person writes `std::env::set_var`
    /// directly, which is exactly how this bug arrived twice. So the rule is a
    /// test, not a comment: no file in this crate writes the process
    /// environment except this module.
    ///
    /// A source scan rather than a type-level ban because `std::env` is always
    /// in scope — there is no way to make the free function unreachable. This
    /// is the same shape as the workspace's `architecture.rs` gates: cheap,
    /// exact, and it fails on the line that broke the rule.
    #[test]
    fn env_writes_all_go_through_the_guard() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).expect("src/") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                // This module IS the exception — it is the guard.
                if path.file_name().and_then(|f| f.to_str()) == Some("lib.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).expect("read");
                for (n, line) in text.lines().enumerate() {
                    if line.contains("env::set_var") || line.contains("env::remove_var") {
                        offenders.push(format!("{}:{}", path.display(), n + 1));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "these write the process environment directly instead of going through \
             `crate::testenv::lock()`, which is how one test silently redirected another \
             test's state root: {offenders:?}",
        );
    }

    impl Drop for EnvGuard {
        /// Puts back exactly what was there — including «was not set».
        /// Without this, a test that legitimately needs the variable UNSET for
        /// its last assertion leaves it unset for whatever runs next.
        fn drop(&mut self) {
            HOLDS_LOCK.with(|h| h.set(false));
            for (key, old) in self.saved.drain(..) {
                // SAFETY: still holding the mutex — it drops after this.
                unsafe {
                    match old {
                        Some(v) => std::env::set_var(&key, v),
                        None => std::env::remove_var(&key),
                    }
                }
            }
        }
    }

    /// A temp state root pinned into `DELONIX_ROOT` for ONE test, and removed
    /// when the test ends — also on panic.
    ///
    /// # Why this is a type and not three lines per test
    ///
    /// The ORDER matters, and every fixture in this crate had it wrong:
    ///
    /// ```ignore
    /// let mut env = crate::testenv::lock();        // dropped SECOND
    /// let dir = tempfile::tempdir().unwrap();      // dropped FIRST
    /// env.set("DELONIX_ROOT", dir.path());
    /// ```
    ///
    /// Locals drop in reverse, so the directory went first and `DELONIX_ROOT`
    /// kept naming a path that no longer existed until the guard dropped. The
    /// lock serialises WRITERS of the variable; production code READS it with no
    /// lock at all, so a concurrent test could resolve that dead root and
    /// `create_dir_all` it back into existence — one stray `.tmpXXXXXX` in
    /// `TMPDIR` per lost race (measured 2026-10-07: `cargo test -p delonix-sdn`
    /// left 3, 0 and 1 entries over three runs, which is the
    /// `scripts/tmp_roots_gate.py` flake). `TempDir`'s own `Drop` reported
    /// nothing, because the removal had SUCCEEDED; the directory came back
    /// afterwards.
    ///
    /// So this unpins the environment FIRST and removes the directory SECOND, on
    /// both paths, and [`TempRoot::close`] makes a removal that fails fail the
    /// test instead of leaving a leftover nobody looks at.
    pub(crate) struct TempRoot {
        env: Option<EnvGuard>,
        dir: Option<tempfile::TempDir>,
    }

    impl TempRoot {
        /// Pins `DELONIX_ROOT` at a fresh directory.
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().expect("temp root");
            let mut env = lock();
            env.set("DELONIX_ROOT", dir.path());
            Self {
                env: Some(env),
                dir: Some(dir),
            }
        }

        /// Pins `DELONIX_ROOT` **and** `DELONIX_NET_RUNTIME_DIR` (`<root>/run`).
        ///
        /// Both or neither: a test that isolates only the state root still sends
        /// its `control_send` to this host's real holder.
        pub(crate) fn with_runtime_dir() -> Self {
            let mut this = Self::new();
            let run = this.path().join("run");
            std::fs::create_dir_all(&run).expect("runtime dir");
            this.env().set("DELONIX_NET_RUNTIME_DIR", &run);
            this
        }

        pub(crate) fn path(&self) -> &std::path::Path {
            self.dir.as_ref().expect("live temp root").path()
        }

        /// The guard, for a test that pins further variables of its own.
        pub(crate) fn env(&mut self) -> &mut EnvGuard {
            self.env.as_mut().expect("live temp root")
        }

        /// Unpins the environment and removes the directory, FAILING the test if
        /// it cannot be removed. Called on the way out of a passing test; the
        /// panic path falls back to `Drop`, which cannot fail a test.
        pub(crate) fn close(mut self) {
            self.env.take();
            if let Some(dir) = self.dir.take() {
                let path = dir.path().to_path_buf();
                dir.close()
                    .unwrap_or_else(|e| panic!("temp root {} not removed: {e}", path.display()));
            }
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            // Environment first, directory second — see the type's doc.
            self.env.take();
            self.dir.take();
        }
    }
}

pub use discover::{discover_ports, DiscoveredPort};

const BRIDGE: &str = "delonix0";

/// Base octet (`10.<base>.0.0/16`) of the default network. To **not collide**
/// with Docker (`172.17.0.0/16`), Podman (`10.88.0.0/16`) or the networks
/// already present on the host, we detect a free `/16` on the FIRST bridge creation
/// and **persist it** — the derived IPs have to be stable across invocations.
/// `DELONIX_SUBNET_BASE` forces a value; otherwise it reads the persisted file; otherwise
/// it scans the host and picks a free one.
fn default_base() -> u8 {
    default_base_in(&ambient_root())
}

/// [`default_base`] for an EXPLICIT root, so a caller that already knows which
/// root it is working on never persists into another one.
///
/// **The bug this closes** (measured 2026-10-07): `NetworkStore::get("bridge")`
/// resolved this cache from the process environment while the store itself lived
/// at the root it was opened with. The two are the same path on a node, which is
/// why nothing showed — but a `NetworkStore::open(A)` whose caller had
/// `DELONIX_ROOT=B` read B's octet and wrote B's file, i.e. a store silently
/// writing outside its own root. In the test suite, where `DELONIX_ROOT` points
/// at another test's temp dir, that `create_dir_all` RE-CREATED a directory the
/// other test had already removed, leaving a stray `.tmpXXXXXX` in `TMPDIR` on
/// every run that lost the race (`scripts/tmp_roots_gate.py`, 3/0/1 entries over
/// three runs). The cleanup had not failed: the directory came BACK after it.
fn default_base_in(root: &std::path::Path) -> u8 {
    if let Ok(Ok(b)) = std::env::var("DELONIX_SUBNET_BASE").map(|s| s.trim().parse::<u8>()) {
        return b;
    }
    let path = net_state_path_in(root);
    if let Ok(Ok(b)) = std::fs::read_to_string(&path).map(|s| s.trim().parse::<u8>()) {
        return b;
    }
    let base = pick_free_base();
    // Persist the pick — but NEVER resurrect a root we do not own. When this
    // resolves an AMBIENT root (`default_base()` reads `DELONIX_ROOT`), that
    // path may be a concurrent test's temp root which it has ALREADY removed;
    // `create_dir_all` here would bring it back as a stray `.tmpXXXXXX` that
    // `scripts/tmp_roots_gate.py` then fails on (the residual of the race the
    // `testenv::TempRoot` doc measured, 3/0/1 over three runs). `create_dir`
    // (one level, not `_all`) makes `<root>/net` only while `<root>` still
    // exists and never recreates `<root>` itself, so a vanished root stays
    // gone. On a real node the store root always exists by the time a base is
    // picked, so this persists exactly as before.
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir(parent);
    }
    let _ = delonix_state::write_atomic(&path, base.to_string().as_bytes());
    base
}

/// The root when the caller names none. Deliberately NOT `infra::base_root`:
/// that one resolves a rootless engine to `$XDG_DATA_HOME/delonix`, and moving
/// this cache there would re-pick the default network's `/16` on a node that
/// already has one. Kept byte for byte as it was so this fix changes where a
/// store with its OWN root writes, and nothing else.
fn ambient_root() -> std::path::PathBuf {
    #[cfg(test)]
    testenv::assert_pinned("ambient_root");
    std::env::var_os("DELONIX_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/var/lib/delonix"))
}

fn net_state_path_in(root: &std::path::Path) -> std::path::PathBuf {
    root.join("net").join("default-base")
}

/// `10.X` octets already in use in the host's routes/addresses (avoids collision with the
/// host, Docker, Podman and other active Delonix networks).
fn used_10_octets() -> std::collections::HashSet<u8> {
    let mut used = std::collections::HashSet::new();
    used.insert(88); // Podman's default
    used.insert(90); // Delonix service VIPs
    for args in [["-o", "addr"].as_slice(), ["route"].as_slice()] {
        if let Ok(out) = capture("ip", args) {
            for tok in out.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
                if let Some(rest) = tok.strip_prefix("10.") {
                    if let Some(Ok(b)) = rest.split('.').next().map(|o| o.parse::<u8>()) {
                        used.insert(b);
                    }
                }
            }
        }
    }
    used
}

/// Picks a free `10.X` base octet (preferring `200..=239`, far from the
/// Docker/Podman defaults and the most common user networks).
fn pick_free_base() -> u8 {
    let used = used_10_octets();
    (200..=239)
        .chain(11..=87)
        .chain(91..=199)
        .find(|b| !used.contains(b))
        .unwrap_or(201)
}

/// The `prefix` of the default network (derived from the base octet). The
/// gateway and subnet are derived in [`Network::default_bridge_in`], which has a
/// root to resolve the octet against and reads it once for all three.
fn default_prefix() -> String {
    format!("10.{}", default_base())
}

// ---- process helpers -----------------------------------------------------

/// A tool that did not start. Said as «No such file or directory», a missing one
/// sent the reader looking for a path (#1833).
fn spawn_failed(prog: &str, e: &std::io::Error) -> Error {
    let message = if e.kind() == std::io::ErrorKind::NotFound {
        let package = match prog {
            "nft" => "nftables",
            "ip" | "tc" => "iproute2",
            other => other,
        };
        format!("`{prog}` is not in the PATH — install the package `{package}`")
    } else {
        format!("{prog}: {e}")
    };
    Error::Command {
        context: "spawn",
        message,
    }
}

/// Runs a command; errors if the exit code is not zero.
fn run(prog: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| spawn_failed(prog, &e))?;
    if !out.status.success() {
        return Err(Error::Command {
            context: "net cmd",
            message: format!(
                "{prog} {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        });
    }
    Ok(())
}

/// Runs a command ignoring the result (for idempotent/cleanup steps).
fn run_ok(prog: &str, args: &[&str]) {
    let _ = Command::new(prog).args(args).output();
}

/// Runs a command and returns the stdout.
fn capture(prog: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| spawn_failed(prog, &e))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn link_exists(name: &str) -> bool {
    // KRN-0001: native netlink (`RTM_GETLINK`) instead of `ip link show`.
    netlink::link_exists(name)
}

// ---- deterministic names and IPs -----------------------------------------

// Veths of an *extra* interface (multi-homing): suffixed by the index (>=1) so as
// not to collide with the primary interface's nor between networks. <= 15 chars.

/// Deterministic IP in `10.88.A.B`, derived from the id (avoids .0/.1/.255).
/// Parses `hostPort:contPort[/tcp|udp]`, `contPort` or `hp:cp`. Returns
/// `(host_port, cont_port, proto)` — the host ADDRESS, if the spec carries one, is
/// dropped here; use [`parse_publish_addr`] when you need it (the bind side).
pub fn parse_publish(spec: &str) -> Result<(String, String, String)> {
    let (_, h, c, p) = parse_publish_addr(spec)?;
    Ok((h, c, p))
}

/// Parses the FULL publish spec, Docker-style: `[hostIp:]hostPort:contPort[/tcp|udp]`
/// (or a bare `contPort`). Returns `(host_addr, host_port, cont_port, proto)`.
///
/// `host_addr` is `None` when the spec doesn't name one — the caller then falls back to
/// `DELONIX_PUBLISH_ADDR` and, failing that, to the safe default `127.0.0.1`. Naming the
/// address in the spec is the ONLY way to expose a published port beyond the host's own
/// loopback without an environment variable: `-p 0.0.0.0:8080:80` (whole LAN),
/// `-p 192.168.1.106:8080:80` (one interface), `-p 192.168.122.1:8080:80` (the libvirt
/// gateway — reachable from VMs on that network, see `delonix vm reach`).
///
/// Only IPv4 is accepted: it is interpolated into the slirp api-socket's JSON, and the
/// `Ipv4Addr` parse is what keeps that boundary safe (same reason `DELONIX_PUBLISH_ADDR`
/// is validated). An IPv6 literal would also collide with the `:` splitting below.
pub fn parse_publish_addr(spec: &str) -> Result<(Option<String>, String, String, String)> {
    let (mapping, proto) = match spec.split_once('/') {
        Some((m, p)) => (m, p.to_lowercase()),
        None => (spec, "tcp".to_string()),
    };
    if proto != "tcp" && proto != "udp" {
        return Err(Error::InvalidPublishSpec(format!(
            "invalid protocol in '{spec}' (tcp|udp)"
        )));
    }
    // Split from the RIGHT: `contPort` is always last, `hostPort` before it, and
    // whatever remains in front is the host address.
    let (head, cont_port) = match mapping.rsplit_once(':') {
        Some((h, c)) => (h.trim(), c.trim()),
        None => (mapping.trim(), mapping.trim()),
    };
    let (host_addr, host_port) = match head.rsplit_once(':') {
        Some((a, p)) => (Some(a.trim()), p.trim()),
        None => (None, head),
    };
    let valid = |p: &str| {
        !p.is_empty()
            && p.chars().all(|c| c.is_ascii_digit())
            && p.parse::<u16>().map(|n| n > 0).unwrap_or(false)
    };
    if !valid(host_port) || !valid(cont_port) {
        // A range (`8000-8010:8000-8010`) is the shape people reach for next, and the
        // generic "invalid port" left them guessing whether it was the syntax or the
        // range that was wrong. Name it: expanding a range means N hostfwds and N DNAT
        // rules, which `expand_publish_range` does at the CLI boundary — this parser
        // stays one-spec-one-port on purpose, since everything downstream (port
        // ownership, unpublish, the store's `ports`) is keyed on a single port.
        let ranged = host_port.contains('-') || cont_port.contains('-');
        let hint = if ranged {
            " — a port RANGE has to be expanded first (`8000-8010:8000-8010` becomes one publish per port)"
        } else {
            " (e.g. 8080:80)"
        };
        return Err(Error::InvalidPublishSpec(format!(
            "invalid port in '{spec}'{hint}"
        )));
    }
    let host_addr = match host_addr {
        Some(a) if a.parse::<std::net::Ipv4Addr>().is_ok() => Some(a.to_string()),
        Some(a) => {
            return Err(Error::InvalidPublishSpec(format!(
                "invalid host address '{a}' in '{spec}' (an IPv4 literal, e.g. 0.0.0.0:8080:80)"
            )))
        }
        None => None,
    };
    Ok((
        host_addr,
        host_port.to_string(),
        cont_port.to_string(),
        proto,
    ))
}

/// Expands a publish spec that carries a port RANGE into one spec per port —
/// `-p 8000-8002:9000-9002` becomes `8000:9000`, `8001:9001`, `8002:9002`. A spec
/// without a range comes back unchanged (one element), so callers can pipe every
/// spec through this unconditionally.
///
/// Docker/Podman accept ranges and this engine did not: `parse_publish_addr` takes a
/// single port because everything downstream — port ownership, `unpublish`, the
/// container's stored `ports` — is keyed on one port, and that is worth keeping.
/// Expanding at the boundary gives the familiar syntax without making a range a
/// second kind of thing the whole stack has to understand.
///
/// Both sides must have the SAME width; a one-sided range (`8000-8002:80`) is refused
/// rather than guessed at. The host side may also be a single port with a ranged
/// container side, which Docker reads as "start here" — also refused, because it makes
/// the host allocation implicit and it is the shape people get wrong.
pub fn expand_publish_range(spec: &str) -> Result<Vec<String>> {
    let (mapping, proto_suffix) = match spec.split_once('/') {
        Some((m, p)) => (m, format!("/{p}")),
        None => (spec, String::new()),
    };
    if !mapping.contains('-') {
        return Ok(vec![spec.to_string()]);
    }
    // Split off the container port from the right, exactly like `parse_publish_addr`,
    // so a `hostIp:` head keeps working (`0.0.0.0:8000-8002:9000-9002`).
    let Some((head, cont)) = mapping.rsplit_once(':') else {
        return Err(Error::InvalidPortRange(format!(
            "invalid port range in '{spec}' (expected hostStart-hostEnd:contStart-contEnd)"
        )));
    };
    let (addr_prefix, host) = match head.rsplit_once(':') {
        Some((a, p)) => (format!("{a}:"), p),
        None => (String::new(), head),
    };
    let bounds = |s: &str| -> Option<(u32, u32)> {
        match s.split_once('-') {
            Some((a, b)) => Some((a.trim().parse().ok()?, b.trim().parse().ok()?)),
            None => {
                let n = s.trim().parse().ok()?;
                Some((n, n))
            }
        }
    };
    let (Some((hs, he)), Some((cs, ce))) = (bounds(host), bounds(cont)) else {
        return Err(Error::InvalidPortRange(format!(
            "invalid port range in '{spec}' (ports must be numbers)"
        )));
    };
    if hs > he || cs > ce || he > 65535 || ce > 65535 || hs == 0 || cs == 0 {
        return Err(Error::InvalidPortRange(format!(
            "invalid port range in '{spec}' (start must be <= end, within 1-65535)"
        )));
    }
    if he - hs != ce - cs {
        return Err(Error::InvalidPortRange(format!(
            "port range mismatch in '{spec}': {} host port(s) for {} container port(s) — both sides must be the same width",
            he - hs + 1,
            ce - cs + 1
        )));
    }
    Ok((0..=(he - hs))
        .map(|i| format!("{addr_prefix}{}:{}{proto_suffix}", hs + i, cs + i))
        .collect())
}

/// The address a published port should BIND to on the host: the spec's own
/// `hostIp` if it names one, else `DELONIX_PUBLISH_ADDR`, else the safe default
/// `127.0.0.1`. Single source of truth — the two publish datapaths (per-container
/// slirp and the single ingress slirp) must not diverge on this.
pub fn publish_bind_addr(spec_addr: Option<&str>) -> String {
    spec_addr
        .map(|a| a.to_string())
        .or_else(|| {
            std::env::var("DELONIX_PUBLISH_ADDR")
                .ok()
                .filter(|a| a.parse::<std::net::Ipv4Addr>().is_ok())
        })
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

/// The transport a published port speaks. The two host-side probes need it:
/// `tcp/5070` and `udp/5070` are independent bindings, and asking about one tells
/// you nothing about the other — a UDP publish onto a host port whose UDP side is
/// already taken sailed through a TCP-only busy check and only failed later, in the
/// slirp, with its opaque `add_hostfwd` JSON.
///
/// An enum and not the `&str` the specs carry, on purpose: `"sctp"` (which the CRI
/// can emit) and a typo must be REFUSED at this boundary, not silently probed as
/// TCP. Everything upstream already validated the string, so the conversion is a
/// `?` and the fail-closed edge stays visible at each call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    /// The `tcp`/`udp` of a publish spec. Anything else is an error — see the
    /// type's doc comment for why there is no default.
    pub fn parse(proto: &str) -> Result<Self> {
        match proto {
            "tcp" => Ok(Proto::Tcp),
            "udp" => Ok(Proto::Udp),
            other => Err(Error::InvalidPublishSpec(format!(
                "unknown protocol '{other}' (tcp|udp)"
            ))),
        }
    }
}

/// A publish spec with its host bind address made EXPLICIT: resolves it through
/// [`publish_bind_addr`] and writes it into the spec, so the canonical
/// `addr:hostPort:contPort/proto` is what gets stored and compared.
///
/// This exists because the record used to keep the spec exactly as typed, which
/// left the bind address as state that was USED at publish time and never
/// PERSISTED — the trap this codebase has paid for four times already (`-v`, `-p`
/// on a custom network, extra networks, `Container.pod`). Measured 2026-10-07 on
/// an isolated root: `DELONIX_PUBLISH_ADDR=0.0.0.0 … publish web 51072:80` bound
/// `0.0.0.0`, stored the string `51072:80`, and the next `container start` — which
/// is what a `net boot enable` unit runs, with no environment of its own — brought
/// it back on `127.0.0.1`. Silently, rc 0, with `net ingress ls` printing the same
/// row before and after. The inverse measured too, and it is the one that matters:
/// a port published deliberately WITHOUT an address (loopback only) came back on
/// `0.0.0.0`, exposed to the whole LAN, because the operator's shell happened to
/// export the variable — and the engine's own `vm reach` hint is what teaches them
/// to export it.
///
/// Idempotent: a spec that already names an address keeps it (the spec always wins
/// over the environment), so re-normalizing on the `--net <network>` re-exec's
/// second pass, or on a record written by an earlier call, changes nothing.
pub fn normalize_publish_spec(spec: &str) -> Result<String> {
    let (addr, host_port, cont_port, proto) = parse_publish_addr(spec)?;
    let bind = publish_bind_addr(addr.as_deref());
    Ok(format!("{bind}:{host_port}:{cont_port}/{proto}"))
}

/// Can this process bind `port` on `addr`, as far as PERMISSION goes? Ports below
/// `net.ipv4.ip_unprivileged_port_start` (1024 by default) need `CAP_NET_BIND_SERVICE`,
/// which a rootless engine does not have — and the bind that publishes a port happens
/// on the HOST side, performed by `slirp4netns` as this same unprivileged user. Hence
/// `-p 80:80` failing with the slirp's raw `add_hostfwd` JSON while `-p 8080:80` works.
///
/// Probes with a REAL bind instead of comparing against the sysctl: the sysctl is not
/// the whole rule (a binary carrying `CAP_NET_BIND_SERVICE` binds 80 with the sysctl
/// untouched), and only the kernel knows for sure. `EADDRINUSE` is deliberately NOT a
/// failure here — a busy port is a different diagnosis, with its own error that names
/// the owner, and this check must not steal it.
pub fn can_bind_host_port(addr: &str, port: u16, proto: Proto) -> bool {
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
    let ip: Ipv4Addr = addr.parse().unwrap_or(Ipv4Addr::LOCALHOST);
    let sa = SocketAddrV4::new(ip, port);
    // The privilege threshold is the same for both transports, but the probe has to
    // speak the one being published: a TCP probe for a UDP publish answers about a
    // binding nobody asked for.
    let err = match proto {
        Proto::Tcp => TcpListener::bind(sa).err(),
        Proto::Udp => UdpSocket::bind(sa).err(),
    };
    match err {
        None => true,
        Some(e) => !matches!(e.kind(), std::io::ErrorKind::PermissionDenied),
    }
}

/// Is `port` already held on `addr` — right now, by SOME process — with no privilege
/// question involved? This is the diagnosis `can_bind_host_port`'s doc-comment
/// promises exists ("a busy port has its own diagnosis, with its own error that
/// names the owner") but that, until this function, only ever ran against
/// `port_owner` — which only knows about THIS engine's own containers. A host
/// process delonix never heard of (another user's server, a stray `nc`, a sibling
/// tool) passed both the privilege probe (`can_bind_host_port` deliberately answers
/// `true` for `EADDRINUSE`, on purpose — see above) and `port_owner` (`None`, it
/// isn't one of ours) silently, and the conflict only surfaced deep inside the
/// slirp handshake — for `container run`/`stack apply`/compose/the Docker API,
/// AFTER a real container had already been created for it.
///
/// A REAL bind, not a `/proc/net/tcp` scan: only the kernel knows for sure, and a
/// scan would miss a listener bound to a DIFFERENT address on the same port (e.g.
/// `0.0.0.0` vs `127.0.0.1`) that would still collide with this exact bind.
pub fn host_port_busy(addr: &str, port: u16, proto: Proto) -> bool {
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
    let ip: Ipv4Addr = addr.parse().unwrap_or(Ipv4Addr::LOCALHOST);
    let sa = SocketAddrV4::new(ip, port);
    // Per-transport, for the reason in [`Proto`]: a free TCP port says nothing
    // about the UDP side of the same number, and a UDP publish used to be checked
    // against TCP — blind by construction.
    let err = match proto {
        Proto::Tcp => TcpListener::bind(sa).err(),
        Proto::Udp => UdpSocket::bind(sa).err(),
    };
    matches!(err, Some(e) if e.kind() == std::io::ErrorKind::AddrInUse)
}

/// Best-effort name of whatever holds `port` on the host right now (any protocol,
/// any address) — used to make [`host_port_busy`]'s error name the owner instead of
/// leaving the operator to go find it themselves. Reads the CALLER's own netns
/// (`/proc/self/net/{tcp,tcp6,udp,udp6}`, host-visible from here since this runs
/// before the container's own netns exists) via the same reader `discover` uses for
/// a workload's ports. Resolution to a process name needs matching `/proc/<pid>/fd`
/// access (same-uid processes only, same as `discover`) — `None` when it can't be
/// resolved, never a reason to fail the check itself.
pub fn host_port_owner_process(port: u16) -> Option<String> {
    discover::discover_ports(std::process::id() as i32)
        .into_iter()
        .find(|d| d.port == port)
        .and_then(|d| d.process)
}

/// Specification of a container's network bandwidth limit.
/// `rate_bit` is the throughput in bits/second; `burst_bytes` is the (token) bucket
/// of the TBF/police, in bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetRate {
    pub rate_bit: u64,
    pub burst_bytes: u64,
}

/// Separates a value with a `k`/`m`/`g`/`t` suffix from its multiplier (base 1000
/// for network throughput, 1024 for buffer sizes). No suffix, mult. = 1.
fn split_unit(s: &str, base: u64) -> (&str, u64) {
    let mult = match s.chars().last().map(|c| c.to_ascii_lowercase()) {
        Some('k') => base,
        Some('m') => base * base,
        Some('g') => base * base * base,
        Some('t') => base * base * base * base,
        _ => return (s, 1),
    };
    (&s[..s.len() - 1], mult)
}

/// Human throughput (`10mbit`, `1g`, `512k`, `1000000`) → bits/second. The suffixes
/// are decimal (k=10³, m=10⁶, g=10⁹), as is the convention in networking; the trailing
/// `bit`/`bps` tokens are ignored.
fn parse_rate_bits(s: &str) -> Result<u64> {
    let lower = s.trim().to_lowercase();
    let body = lower
        .strip_suffix("bps")
        .or_else(|| lower.strip_suffix("bit"))
        .unwrap_or(lower.as_str());
    let (num, mult) = split_unit(body.trim(), 1000);
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| Error::InvalidNetRate(format!("invalid --net-bps: '{s}'")))?;
    if !n.is_finite() || n <= 0.0 {
        return Err(Error::InvalidNetRate(format!(
            "--net-bps must be positive: '{s}'"
        )));
    }
    scaled(n, mult)
        .ok_or_else(|| Error::InvalidNetRate(format!("--net-bps is out of range: '{s}'")))
}

/// `value * mult` as a `u64`, or `None` if it does not fit.
///
/// `as u64` on an `f64` is a SATURATING cast in Rust, so without this a
/// `--net-bps 99999999999g` became `u64::MAX` — not a refusal, and not the limit
/// asked for either. The same guard is in `delonix-volume::parse_size_bytes`,
/// written there for a quota that reported itself as SET and could never be
/// reached; it just was never carried over to its siblings here.
fn scaled(value: f64, mult: u64) -> Option<u64> {
    let scaled = value * mult as f64;
    if !scaled.is_finite() || scaled >= u64::MAX as f64 {
        return None;
    }
    Some(scaled as u64)
}

/// Human size in bytes (`256k`, `1m`, `4096`). Binary suffixes (k=1024, …);
/// a trailing `b`/`B` is accepted (`256kb`). Returns `None` if invalid.
fn parse_size_bytes(s: &str) -> Option<u64> {
    let lower = s.trim().to_lowercase();
    let body = lower.strip_suffix('b').unwrap_or(lower.as_str());
    let (num, mult) = split_unit(body.trim(), 1024);
    let n: f64 = num.trim().parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    scaled(n, mult)
}

/// Parses a bandwidth limit: a throughput (`--net-bps`) and an optional
/// burst in bytes (`--net-burst`). Without a burst, it uses ~100 ms of throughput, with a
/// floor of 16 KiB (enough that the token bucket doesn't throttle startup).
pub fn parse_net_rate(rate: &str, burst: Option<&str>) -> Result<NetRate> {
    let rate_bit = parse_rate_bits(rate)?;
    let burst_bytes = match burst {
        Some(b) => {
            let v = parse_size_bytes(b)
                .ok_or_else(|| Error::InvalidNetRate(format!("invalid --net-burst: '{b}'")))?;
            if v == 0 {
                return Err(Error::InvalidNetRate("--net-burst cannot be zero".into()));
            }
            v
        }
        None => (rate_bit / 8 / 10).max(16 * 1024),
    };
    Ok(NetRate {
        rate_bit,
        burst_bytes,
    })
}

/// IP of a container in `prefix`'s `/16`, to **recompute** the IP from the
/// id (cleanup: detach/publish/firewall/egress). Looks up the persisted lease
/// first (the REAL IP assigned at attach, which may have been probed on top of
/// a collision) and only falls back to the hash-derived IP if there is no lease (container
/// pre-registry or not yet attached). **Does not create** a lease — the allocator is
/// [`ipam::allocate`], called at the attach points.
pub fn alloc_ip_in(prefix: &str, id: &str) -> String {
    ipam::lookup(prefix, id).unwrap_or_else(|| derive_ip_in(prefix, id))
}

pub fn alloc_ip(id: &str) -> String {
    alloc_ip_in(&default_prefix(), id)
}

/// Converts an IPv4 `a.b.c.d` into a `u32`.
fn ipv4_to_u32(ip: &str) -> Option<u32> {
    let o: Vec<u8> = ip.split('.').filter_map(|p| p.parse().ok()).collect();
    if o.len() != 4 {
        return None;
    }
    Some(((o[0] as u32) << 24) | ((o[1] as u32) << 16) | ((o[2] as u32) << 8) | o[3] as u32)
}

fn u32_to_ipv4(n: u32) -> String {
    format!(
        "{}.{}.{}.{}",
        (n >> 24) & 0xff,
        (n >> 16) & 0xff,
        (n >> 8) & 0xff,
        n & 0xff
    )
}

/// Allocates a deterministic IP within a CIDR subnet (e.g.: `192.168.1.0/24`),
/// derived from the `id`. Avoids the network address, the broadcast and the `.1` (typical
/// gateway). Used by the `macvlan`/`ipvlan` drivers, whose subnet is the physical LAN.
/// Returns `None` if the subnet is invalid or there aren't enough hosts.
pub fn alloc_ip_cidr(subnet: &str, id: &str) -> Option<String> {
    let (base, plen) = subnet.split_once('/')?;
    let plen: u32 = plen.parse().ok()?;
    if plen >= 31 {
        return None;
    }
    let net = ipv4_to_u32(base)? & (u32::MAX << (32 - plen));
    let host_bits = 32 - plen;
    let size = 1u32 << host_bits; // total addresses
                                  // Usable hosts: [2 .. size-2] (skips network, .1=gateway and broadcast).
    let usable = size.saturating_sub(3);
    if usable == 0 {
        return None;
    }
    let hex = &id[..id.len().min(8)];
    let n = u32::from_str_radix(hex, 16).unwrap_or(2);
    let offset = 2 + (n % usable);
    Some(u32_to_ipv4(net + offset))
}

/// The name of the default network (the `delonix0` bridge, `docker0` style).
pub const DEFAULT_NET: &str = "bridge";

/// A Delonix network: the default bridge (`delonix0`/`10.88.0.0/16`) or a
/// **user-defined network** (its own bridge + subnet, isolated from the
/// others). Everything is deterministic from the name + base octet.
#[derive(Clone, Debug)]
pub struct Network {
    pub name: String,
    pub bridge: String,
    pub gateway: String,
    pub prefix: String, // e.g.: "10.88"
    pub subnet: String, // e.g.: "10.88.0.0/16"
    /// Driver: `"bridge"` (default), `"macvlan"` or `"ipvlan"`. The latter two
    /// put the container directly on the physical LAN (its own interface, no veth).
    pub driver: String,
    /// Host parent NIC (only `macvlan`/`ipvlan`): the physical interface on which
    /// the container's sub-interface is created (e.g.: `eno1`).
    pub parent: Option<String>,
    /// VXLAN Network Identifier (only `overlay`): the L2 segment shared between nodes.
    pub vni: Option<u32>,
    /// Peer node IPs (only `overlay`): each entry is `<node_ip>` (flat VXLAN)
    /// OR `<node_ip>=<wg_pubkey>=<wg_ip>` (ENCRYPTED overlay via a WireGuard tunnel).
    pub peers: Vec<String>,
    /// THIS node's WireGuard tunnel IP (only encrypted overlay, req #6). Present ⇒
    /// `ensure_overlay_wg` brings up the wg and the VXLAN FDB uses the peers' `wg_ip`,
    /// encrypting the transport.
    pub wg_ip: Option<String>,
    /// Free labels (k8s style) — short, identifying. The declarative reconciler
    /// stamps ownership here (`delonix.io/stack=<name>`), which is what makes
    /// `stack destroy`/`--prune` possible without a registry of stacks that would
    /// drift out of sync.
    ///
    /// Persisted as `label.<key>=<value>` lines in the record. A record written
    /// by an older binary simply has none, and an older binary reading a record
    /// with them ignores the unknown keys — this file format has always parsed
    /// `key=value` into a map and only read the keys it knows.
    pub labels: std::collections::BTreeMap<String, String>,
    /// Free annotations — same idea, for data that is NOT identifying and may be
    /// large (the reconciler's `delonix.io/last-applied` lives here, never in
    /// `labels`). Persisted as `annotation.<key>=<value>`.
    ///
    /// The value must not contain a literal newline (it would split the record
    /// into two lines); `set_metadata` rejects one rather than writing a record
    /// that reads back as something else. Compact JSON is safe — `serde_json`
    /// escapes newlines inside strings as `\n`, two characters.
    pub annotations: std::collections::BTreeMap<String, String>,
    /// The network's IPv6 `/64` (ADR-0112 step 2): allocated from the node's ULA
    /// `/48` ([`node_ula_prefix`]) when the network is created, or declared in
    /// `kind: Network` `subnet6`. Persisted as `subnet6=<prefix>`; `None` on a
    /// record from before (backfilled by `net netns up`) and on a LAN network,
    /// whose IPv6 is not the engine's.
    pub subnet6: Option<String>,
    /// The parts of the subnet THIS node hands out (ADR-0154 D3), on an overlay
    /// shared with other nodes. Empty: all of it. Persisted as `noderanges=`.
    pub node_ranges: Vec<String>,
}

/// `bridge` driver (the default case of a user network/`delonix0`).
pub const DRIVER_BRIDGE: &str = "bridge";
/// `macvlan` driver — each container gets its own MAC on the `parent`'s LAN.
pub const DRIVER_MACVLAN: &str = "macvlan";
/// `ipvlan` driver — like macvlan but shares the `parent`'s MAC (L2 mode).
pub const DRIVER_IPVLAN: &str = "ipvlan";
/// `overlay` driver — bridge with a VXLAN uplink: L2 shared across several nodes.
pub const DRIVER_OVERLAY: &str = "overlay";
/// VXLAN UDP port (the IANA-registered one, same as Docker/Linux).
pub const VXLAN_PORT: &str = "4789";

impl Network {
    /// `true` if the driver puts the container on the physical LAN (no bridge/veth).
    pub fn is_lan_driver(&self) -> bool {
        self.driver == DRIVER_MACVLAN || self.driver == DRIVER_IPVLAN
    }
    /// Name of this overlay network's VXLAN device (e.g.: `dlxvx0042`).
    pub fn vxlan_dev(&self) -> Option<String> {
        self.vni.map(|v| format!("dlxvx{v:04x}"))
    }
}

impl Network {
    /// The default network (`delonix0`), with its `/16` taken from the root the
    /// process environment names.
    pub fn default_bridge() -> Self {
        Self::default_bridge_in(&ambient_root())
    }

    /// [`Network::default_bridge`] for an EXPLICIT root — what a
    /// [`NetworkStore`] uses, because it knows the root it was opened with and
    /// must not read another one's octet (see [`default_base_in`]).
    ///
    /// Also the only place the octet is resolved ONCE instead of three times:
    /// the three `default_*` helpers each went to disk on their own.
    pub(crate) fn default_bridge_in(root: &std::path::Path) -> Self {
        let base = default_base_in(root);
        Network {
            name: DEFAULT_NET.to_string(),
            bridge: BRIDGE.to_string(),
            gateway: format!("10.{base}.0.1"),
            prefix: format!("10.{base}"),
            subnet: format!("10.{base}.0.0/16"),
            driver: DRIVER_BRIDGE.to_string(),
            parent: None,
            vni: None,
            peers: Vec::new(),
            wg_ip: None,
            labels: std::collections::BTreeMap::new(),
            annotations: std::collections::BTreeMap::new(),
            subnet6: None,
            node_ranges: Vec::new(),
        }
    }

    /// Builds a user network from an ARBITRARY prefix.
    ///
    /// The bridge name uses the hash of the NAME and not the octet — which is
    /// exactly the authoritative formula of the physical plane (`dlxn{:08x}` in the
    /// holder's registry). A network with a free CIDR has no octet to put in the
    /// name, and using the hash heads off the divergence this repo has already
    /// documented: the `NetworkStore` printing a device that does not exist on the
    /// host. LEGACY networks keep the old formula, so their name does not change
    /// out from under those who already have them.
    fn user_with_cidr(name: &str, cidr: Cidr) -> Self {
        Network {
            name: name.to_string(),
            bridge: format!("dlxn{:08x}", fnv32(name)),
            gateway: cidr.gateway().unwrap_or_else(|| cidr.to_string_cidr()),
            prefix: cidr.to_string_cidr(),
            subnet: cidr.to_string_cidr(),
            driver: DRIVER_BRIDGE.to_string(),
            parent: None,
            vni: None,
            peers: Vec::new(),
            wg_ip: None,
            labels: std::collections::BTreeMap::new(),
            annotations: std::collections::BTreeMap::new(),
            subnet6: None,
            node_ranges: Vec::new(),
        }
    }

    /// Builds a user network with a given base octet (`10.<base>.0.0/16`).
    /// The bridge name comes from [`bridge_name`] — the SAME formula the physical
    /// plane uses, so what `network ls`/`inspect` print is the device that really
    /// exists in the holder netns.
    fn user_with_base(name: &str, base: u8) -> Self {
        let bridge = bridge_name(name);
        Network {
            name: name.to_string(),
            bridge,
            gateway: format!("10.{base}.0.1"),
            prefix: format!("10.{base}"),
            subnet: format!("10.{base}.0.0/16"),
            driver: DRIVER_BRIDGE.to_string(),
            parent: None,
            vni: None,
            peers: Vec::new(),
            wg_ip: None,
            labels: std::collections::BTreeMap::new(),
            annotations: std::collections::BTreeMap::new(),
            subnet6: None,
            node_ranges: Vec::new(),
        }
    }

    /// Builds an `overlay` network: same as a user bridge (same
    /// `/16`/gateway/veth), but with a VXLAN uplink (`vni`) enslaved to the bridge
    /// and an FDB for the `peers` — the L2 segment extends to several nodes.
    fn overlay_with_base(
        name: &str,
        base: u8,
        vni: u32,
        peers: Vec<String>,
        wg_ip: Option<String>,
    ) -> Self {
        let mut n = Self::user_with_base(name, base);
        n.driver = DRIVER_OVERLAY.to_string();
        n.vni = Some(vni);
        n.peers = peers;
        n.wg_ip = wg_ip;
        n
    }

    /// Builds a `macvlan`/`ipvlan` network from a record: the container
    /// sits on the `parent`'s physical LAN, so subnet/gateway are from the LAN itself
    /// (given by the user, not derived). `prefix` holds the subnet in CIDR.
    fn lan(name: &str, driver: &str, parent: &str, subnet: &str, gateway: &str) -> Self {
        Network {
            name: name.to_string(),
            bridge: parent.to_string(), // for macvlan the "master" is the physical NIC
            gateway: gateway.to_string(),
            prefix: subnet.to_string(), // full CIDR (e.g.: "192.168.1.0/24")
            subnet: subnet.to_string(),
            driver: driver.to_string(),
            parent: Some(parent.to_string()),
            vni: None,
            peers: Vec::new(),
            wg_ip: None,
            labels: std::collections::BTreeMap::new(),
            annotations: std::collections::BTreeMap::new(),
            subnet6: None,
            node_ranges: Vec::new(),
        }
    }

    /// The candidate base octet from the name (range `[100, 239]`, outside of
    /// 88 = default and 90 = service VIPs).
    /// The network's 2nd octet, derived from the name. **It MUST fall within the
    /// ingress workload space** (`10.200.x`–`10.254.x`, see
    /// `delonix_compute::workload_net`): that's where the ingress's DNAT/firewall
    /// accepts publishing ports.
    ///
    /// It was `100 + (fnv32 % 140)` → `10.100.x`–`10.239.x`, and the ingress only
    /// accepts from 200 up: **71% of the network names generated a network where
    /// `-p` failed** with "IP ... outside the ingress space". It was a lottery —
    /// `dlx-delonix` landed on 10.207 (worked) and `dlx-delonix-01` on
    /// 10.173 (blew up). The limits come from the shared constant, not from
    /// numbers repeated by hand: that boundary also underpins the tunnel's
    /// "no-bypass" guard, and duplicating it here was what created the divergence.
    fn base_for(name: &str) -> u8 {
        let lo = delonix_compute::workload_net::WORKLOAD_IPV4_LO.octets()[1];
        let hi = delonix_compute::workload_net::WORKLOAD_IPV4_HI.octets()[1];
        let span = (hi - lo) as u32 + 1;
        lo + (fnv32(name) % span) as u8
    }
}

/// Address space this engine uses for itself, and that no user network may
/// overlap: the default ingress network every pod and `--net ingress` workload
/// sits on, and the network libslirp emulates behind every per-container slirp
/// (`SLIRP_GW`/`SLIRP_DNS`/`SLIRP_IP`).
///
/// `validate_subnet` accepted both: a `--subnet 10.200.0.0/16` network shared
/// its addresses with the ingress, and a `10.0.2.0/24` one made the slirp's
/// gateway and resolver ambiguous inside every container that has both.
const RESERVED_PREFIXES: &[(&str, &str)] = &[
    ("10.200.0.0/16", "the engine's default ingress network"),
    (
        "10.0.2.0/24",
        "the network libslirp emulates for published ports",
    ),
];

/// The reserved prefix `c` overlaps, with what it is — `None` if none.
fn reserved_overlap(c: &Cidr) -> Option<(&'static str, &'static str)> {
    RESERVED_PREFIXES
        .iter()
        .find(|(r, _)| Cidr::parse(r).is_some_and(|r| r.overlaps(c)))
        .copied()
}

/// The span of `/16` base octets a user network is drawn from: the workload
/// space (`delonix_compute::workload_net`) MINUS the default ingress network's
/// own octet. `NetworkStore::create` drew from 10.200 upward, and the day a name
/// hashed onto 200 the new network was the ingress (measured: the 53rd network
/// of a fresh root landed on `10.200`).
pub(crate) fn first_user_base() -> u8 {
    delonix_compute::workload_net::WORKLOAD_IPV4_LO.octets()[1] + 1
}

fn last_user_base() -> u8 {
    delonix_compute::workload_net::WORKLOAD_IPV4_HI.octets()[1]
}

/// Every `/16` base octet of the user span that something at `root` already
/// occupies — a `NetworkStore` record OR a `NetDef` (a network only the VM path
/// realized has no record), in either form (`10.X` or any CIDR that overlaps
/// `10.X.0.0/16`), plus the reserved prefixes.
///
/// The ONE view both allocators read. There were two, each blind to the other's
/// networks — and the octet parse (`rsplit('.')`) did not even see a CIDR
/// network of its own store (`10.220.0.0/16` parses to `0/16`).
pub(crate) fn used_bases(root: &std::path::Path) -> std::collections::HashSet<u8> {
    let mut taken: Vec<Cidr> = RESERVED_PREFIXES
        .iter()
        .filter_map(|(r, _)| Cidr::parse(r))
        .collect();
    if let Ok(rd) = std::fs::read_dir(root.join("networks")) {
        let store = NetworkStore {
            dir: root.join("networks"),
        };
        for e in rd.flatten() {
            if let Some(n) = e.file_name().to_str().and_then(|n| store.get(n).ok()) {
                taken.extend(Cidr::parse(&n.subnet));
            }
        }
    }
    taken.extend(
        infra::network_list_in(root)
            .iter()
            .filter_map(|d| Cidr::parse(&d.prefix)),
    );
    (first_user_base()..=last_user_base())
        .filter(|b| {
            let slash16 = Cidr {
                base: u32::from_be_bytes([10, *b, 0, 0]),
                len: 16,
            };
            taken.iter().any(|c| c.overlaps(&slash16))
        })
        .collect()
}

/// The first base octet of the user span not in `used`, walking ONE full circle
/// from `start` (clamped into the span). `None` when every one is taken — the
/// caller says so instead of writing a network onto another's `/16`.
/// The base octets of the user span whose `10.X.0.0/16` overlaps any of `avoid`.
fn bases_overlapping(avoid: &[Cidr]) -> std::collections::HashSet<u8> {
    (first_user_base()..=last_user_base())
        .filter(|b| {
            let slash16 = Cidr {
                base: u32::from_be_bytes([10, *b, 0, 0]),
                len: 16,
            };
            avoid.iter().any(|c| c.overlaps(&slash16))
        })
        .collect()
}

pub(crate) fn pick_user_base(start: u8, used: &std::collections::HashSet<u8>) -> Option<u8> {
    let (lo, hi) = (first_user_base(), last_user_base());
    let mut base = start.clamp(lo, hi);
    for _ in lo..=hi {
        if !used.contains(&base) {
            return Some(base);
        }
        base = if base >= hi { lo } else { base + 1 };
    }
    None
}

/// Persistent registry of user networks, at `<root>/networks/<name>`
/// (the file only holds the base octet; the rest is derived from the name). The
/// `bridge` network is implicit (has no file).
pub struct NetworkStore {
    dir: std::path::PathBuf,
}

impl NetworkStore {
    pub fn open(root: impl AsRef<std::path::Path>) -> Result<Self> {
        let dir = root.as_ref().join("networks");
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.join(name)
    }

    /// Resolves a network by name (`bridge`/empty → the default network).
    ///
    /// File format (backward-compatible): a **plain integer** = `bridge` network
    /// with that base octet (old format); or `key=value` lines
    /// (`driver`/`parent`/`subnet`/`gateway`/`base`) for the new drivers.
    pub fn get(&self, name: &str) -> Result<Network> {
        if name.is_empty() || name == DEFAULT_NET {
            return Ok(Network::default_bridge_in(&self.root()));
        }
        let body = std::fs::read_to_string(self.path(name)).map_err(|e| {
            Error::from(delonix_model::Error::not_found_or_io(e, || {
                format!("network {name}")
            }))
        })?;
        let trimmed = body.trim();
        // Old format: just the base octet → bridge network.
        if let Ok(base) = trimmed.parse::<u8>() {
            return Ok(Network::user_with_base(name, base));
        }
        // New format: key=value.
        let mut kv = std::collections::HashMap::new();
        // `cidr=` is the new form and wins over `base=`: a network written with a
        // free prefix has no octet to describe it.
        //
        // **Stored, and NOT returned here.** This branch used to `return` in the
        // middle of the loop, and what was left unrun was the pass that reads the
        // `label.`/`annotation.` keys — that is, a network with `cidr=` came back
        // WITHOUT OWNERSHIP. The effect is eternal drift in the most common case
        // there is: `stack apply` stamps `delonix.io/stack`, the next `get` throws
        // it away, the plan says «exists and belongs to no stack — will be taken
        // over», and `--detailed-exitcode` answers 2 on a manifest nobody touched.
        // A drift gate in CI goes red every single day, which is precisely what the
        // gate exists to warn about.
        let mut cidr = None;
        for line in trimmed.lines() {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "cidr" {
                    if let Some(c) = Cidr::parse(v.trim()) {
                        cidr = Some(c);
                    }
                }
                kv.insert(k.trim(), v.trim().to_string());
            }
        }
        // `label.<k>` / `annotation.<k>` — collected in their own pass because they
        // are the only PREFIXED keys in this format; everything else is a fixed
        // name. Unknown keys keep being ignored, which is what lets an older
        // binary read a record written by this one.
        let mut labels = std::collections::BTreeMap::new();
        let mut annotations = std::collections::BTreeMap::new();
        for (k, v) in &kv {
            if let Some(key) = k.strip_prefix("label.") {
                labels.insert(key.to_string(), v.clone());
            } else if let Some(key) = k.strip_prefix("annotation.") {
                annotations.insert(key.to_string(), v.clone());
            }
        }
        let driver = kv
            .get("driver")
            .map(String::as_str)
            .unwrap_or(DRIVER_BRIDGE);
        // The `cidr` wins over the driver-specific reconstruction, exactly as it
        // did when it returned from inside the loop — what changed is only that
        // the labels below now get applied to it too.
        let subnet6 = kv.get("subnet6").filter(|v| !v.is_empty()).cloned();
        if let Some(c) = cidr {
            let mut net = Network::user_with_cidr(name, c);
            net.labels = labels;
            net.annotations = annotations;
            net.subnet6 = subnet6;
            return Ok(net);
        }
        let mut net = match driver {
            DRIVER_MACVLAN | DRIVER_IPVLAN => {
                let parent = kv.get("parent").cloned().ok_or_else(|| {
                    Error::NetworkRecordCorrupted(format!(
                        "network '{name}' ({driver}) has no parent"
                    ))
                })?;
                let subnet = kv.get("subnet").cloned().ok_or_else(|| {
                    Error::NetworkRecordCorrupted(format!(
                        "network '{name}' ({driver}) has no subnet"
                    ))
                })?;
                let gateway = kv.get("gateway").cloned().unwrap_or_default();
                Network::lan(name, driver, &parent, &subnet, &gateway)
            }
            DRIVER_OVERLAY => {
                let base: u8 = kv.get("base").and_then(|b| b.parse().ok()).ok_or_else(|| {
                    Error::NetworkRecordCorrupted(format!("network '{name}' is corrupted"))
                })?;
                let vni: u32 = kv.get("vni").and_then(|v| v.parse().ok()).ok_or_else(|| {
                    Error::NetworkRecordCorrupted(format!("network '{name}' (overlay) has no vni"))
                })?;
                let peers: Vec<String> = kv
                    .get("peers")
                    .map(|p| {
                        p.split(',')
                            .filter(|s| !s.trim().is_empty())
                            .map(|s| s.trim().to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let wg_ip = kv
                    .get("wgip")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let mut n = Network::overlay_with_base(name, base, vni, peers, wg_ip);
                n.node_ranges = kv
                    .get("noderanges")
                    .map(|r| r.split(',').map(str::trim).filter(|r| !r.is_empty()))
                    .map(|r| r.map(String::from).collect())
                    .unwrap_or_default();
                n
            }
            _ => {
                let base: u8 = kv.get("base").and_then(|b| b.parse().ok()).ok_or_else(|| {
                    Error::NetworkRecordCorrupted(format!("network '{name}' is corrupted"))
                })?;
                Network::user_with_base(name, base)
            }
        };
        net.labels = labels;
        net.annotations = annotations;
        net.subnet6 = subnet6;
        Ok(net)
    }

    /// Gives the network `name` its IPv6 `/64` (ADR-0112 step 2) and records it:
    /// `requested` when the manifest declares one (validated, and refused when
    /// another network holds it), otherwise the lowest free subnet ID of the
    /// node's ULA `/48`. Idempotent: a network that already has a `/64` keeps it
    /// unless a DIFFERENT one is requested, which is refused — changing it moves
    /// every container's address, and that is a `--replace`.
    ///
    /// Under the registry's lock, so two creations never take the same ID.
    pub fn assign_subnet6(&self, name: &str, requested: Option<&str>) -> Result<String> {
        let lock_file = self.lock_path();
        let _lock = flock::ExclusiveLock::acquire(&lock_file).ok_or_else(|| {
            flock::ExclusiveLock::unavailable(
                &lock_file,
                "an unsynchronised allocation can give two networks the same IPv6 /64",
            )
        })?;
        let net = self.get(name)?;
        let others: Vec<String> = self
            .list()?
            .into_iter()
            .filter(|n| n.name != name)
            .filter_map(|n| n.subnet6)
            .collect();
        let wanted = match requested {
            Some(r) => Some(validate_subnet6(r)?),
            None => None,
        };
        if let Some(have) = &net.subnet6 {
            return match wanted {
                Some(w) if &w != have => Err(Error::Subnet6Taken(format!(
                    "network '{name}' already has the IPv6 prefix {have}; moving it to {w} renumbers \
                     every workload on it — recreate the network (`--replace Network/{name}`)"
                ))),
                _ => Ok(have.clone()),
            };
        }
        let chosen = match wanted {
            Some(w) => {
                if others.contains(&w) {
                    return Err(Error::Subnet6Taken(format!(
                        "the IPv6 prefix {w} is already another network's"
                    )));
                }
                w
            }
            None => {
                let node = node_ula_prefix(&self.root())?;
                next_free_subnet6(&node, &others).ok_or_else(|| {
                    Error::Subnet6Taken(format!(
                        "every /64 of this node's IPv6 prefix {node} is in use"
                    ))
                })?
            }
        };
        self.set_record_key(name, "subnet6", &chosen)?;
        Ok(chosen)
    }

    /// Gives every bridge or overlay network without a `/64` its own — for
    /// records written before ADR-0112 step 2. Returns how many got one.
    pub fn backfill_subnet6(&self) -> Result<usize> {
        let mut n = 0;
        for net in self.list()? {
            let ours = net.driver == DRIVER_BRIDGE || net.driver == DRIVER_OVERLAY;
            if ours && net.subnet6.is_none() {
                self.assign_subnet6(&net.name, None)?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// Rewrites one fixed `key=value` line of a record (legacy bare-octet
    /// records are promoted to `base=`, as [`Self::set_metadata`] does).
    fn set_record_key(&self, name: &str, key: &str, value: &str) -> Result<()> {
        let raw = std::fs::read_to_string(self.path(name)).map_err(|e| {
            Error::from(delonix_model::Error::not_found_or_io(e, || {
                format!("network {name}")
            }))
        })?;
        let mut out: Vec<String> = if let Ok(base) = raw.trim().parse::<u8>() {
            vec![format!("base={base}")]
        } else {
            raw.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.to_string())
                .collect()
        };
        let head = format!("{key}=");
        out.retain(|l| !l.starts_with(&head));
        out.push(format!("{head}{value}"));
        delonix_state::write_atomic(&self.path(name), (out.join("\n") + "\n").as_bytes())?;
        Ok(())
    }

    /// Lists the user networks (does not include the default `bridge`).
    pub fn list(&self) -> Result<Vec<Network>> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for entry in rd.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Ok(n) = self.get(name) {
                        out.push(n);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Whether `name` can be a user network: not the reserved default, and
    /// only letters, digits, `-` and `_` — it becomes a file name under the
    /// store, so nothing that could leave it.
    pub fn validate_name(name: &str) -> Result<()> {
        if name.is_empty() || name == DEFAULT_NET {
            return Err(Error::ReservedNetworkName(
                "'bridge' is the default network (reserved)".into(),
            ));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(Error::InvalidNetworkName(format!(
                "invalid network name: '{name}'"
            )));
        }
        Ok(())
    }

    /// Creates a user network (free subnet, no collision with existing ones).
    pub fn create(&self, name: &str) -> Result<Network> {
        self.create_avoiding(name, &[])
    }

    /// [`Self::create`], with `avoid` treated as occupied: no `/16` that
    /// overlaps any of them is picked.
    ///
    /// The caller that needs it is the network a Kubernetes cluster's NODES sit
    /// on. The allocator draws from `10.201`–`10.254`, and kubeadm's default
    /// pod CIDR is `10.244.0.0/16` — so about one cluster name in 55 hashed
    /// straight onto its own pod range. Inside the node that range is routed to
    /// the CNI, so replies to anything addressed on the node network went to
    /// the pods: the API answered from inside the node and hung from the host.
    /// The allocator could not refuse it, because nothing told it.
    pub fn create_avoiding(&self, name: &str, avoid: &[Cidr]) -> Result<Network> {
        if name.is_empty() || name == DEFAULT_NET {
            return Err(Error::ReservedNetworkName(
                "'bridge' is the default network (reserved)".into(),
            ));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(Error::InvalidNetworkName(format!(
                "invalid network name: '{name}'"
            )));
        }
        // Serialised: picking a free octet means reading the ENTIRE registry,
        // deciding, and writing. Without a lock, two concurrent creations whose
        // names fall on the same candidate both read the same `used` and both write
        // the same octet.
        //
        // Measured before this fix, with 8 names that collide on the same
        // candidate: in series they yield 8 distinct `/16`s; in parallel they yield
        // 3 to 5, with up to FIVE networks on `10.220.0.0/16`. The bridges differ
        // (the name derives from the network's), so the networks look separate in
        // `network ls` — and the workloads draw addresses from the same space.
        let lock_file = self.lock_path();
        let _lock = flock::ExclusiveLock::acquire(&lock_file).ok_or_else(|| {
            flock::ExclusiveLock::unavailable(
                &lock_file,
                "an unsynchronised allocation can put two networks on the same /16",
            )
        })?;
        // Re-checked UNDER the lock: between the test above and the lock, another
        // creation with this name may have gone through.
        if self.path(name).exists() {
            return Err(Error::NetworkAlreadyExists(format!(
                "network '{name}' already exists"
            )));
        }
        // ONE full circle of the space from the name's candidate, over what
        // THIS root occupies — records, `NetDef`s and the reserved prefixes (see
        // `used_bases`). With no free slot, refuse: network no. 55 used to land,
        // in silence, on another one's `/16`.
        let mut used = used_bases(&self.root());
        used.extend(bases_overlapping(avoid));
        let base = pick_user_base(Network::base_for(name), &used).ok_or_else(|| {
            if avoid.is_empty() {
                self.no_free_subnet(name)
            } else {
                let ranges: Vec<String> = avoid.iter().map(Cidr::to_string_cidr).collect();
                Error::NoFreeSubnet(format!(
                    "no free /16 left for network '{name}' outside {}: every free one in \
                     the workload space overlaps them — pick ranges that leave part of \
                     10.{}.0.0-10.{}.255.255 free, or remove a network",
                    ranges.join(", "),
                    first_user_base(),
                    last_user_base()
                ))
            }
        })?;
        delonix_state::write_atomic(&self.path(name), base.to_string().as_bytes())?;
        self.get(name)
    }

    /// The state root this store lives under (`<root>/networks`).
    fn root(&self) -> std::path::PathBuf {
        self.dir
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default()
    }

    fn no_free_subnet(&self, name: &str) -> Error {
        let (lo, hi) = (first_user_base(), last_user_base());
        Error::NoFreeSubnet(format!(
            "no free /16 left for network '{name}': the workload space \
             10.{lo}.0.0-10.{hi}.255.255 holds {} networks and all are taken \
             — remove one (`delonix network rm <name>`) to free a subnet",
            (hi - lo) as u16 + 1
        ))
    }

    /// The lock of the registry under `root` — the SAME file for this store and
    /// for `infra::network_create`, so there is one allocator of `/16`s.
    pub(crate) fn lock_path_in(root: &std::path::Path) -> std::path::PathBuf {
        root.join("networks.lock")
    }

    /// The registry's lock, a SIBLING of the folder and not inside it — `list()`
    /// scans the folder and should not have to skip files that are not networks.
    fn lock_path(&self) -> std::path::PathBuf {
        Self::lock_path_in(&self.root())
    }

    /// The base octet a requested `subnet` maps to — `10.<base>.0.0/16` is the
    /// only shape a bridge network has ever had here, because the on-disk
    /// record holds ONE OCTET and everything else (bridge name, gateway, IPAM
    /// range) is derived from it.
    ///
    /// Anything else is REFUSED, naming what is supported. Until this existed,
    /// `--subnet` and `spec.subnet` were accepted and silently dropped for the
    /// bridge driver: the caller asked for `10.50.0.0/16`, got whatever octet
    /// the store picked from the network's name hash, and was told nothing.
    pub fn base_from_subnet(subnet: &str) -> Result<u8> {
        let lo = delonix_compute::workload_net::WORKLOAD_IPV4_LO.octets()[1];
        let hi = delonix_compute::workload_net::WORKLOAD_IPV4_HI.octets()[1];
        let unsupported = |why: &str| {
            Error::SubnetNotSupported(format!(
                "subnet '{subnet}': {why}. A bridge network is always \
                 `10.<{lo}-{hi}>.0.0/16` (the record holds one octet, and the \
                 gateway/IPAM are derived from it) — pass one of those, or omit \
                 --subnet to let the engine pick a free one"
            ))
        };
        let (addr, prefix_len) = subnet
            .split_once('/')
            .ok_or_else(|| unsupported("no prefix length"))?;
        if prefix_len.trim() != "16" {
            return Err(unsupported("only /16 is supported"));
        }
        let octets: Vec<&str> = addr.split('.').collect();
        if octets.len() != 4 {
            return Err(unsupported("not an IPv4 network"));
        }
        let parsed: Vec<u8> = octets
            .iter()
            .map(|o| {
                o.parse::<u8>()
                    .map_err(|_| unsupported("not an IPv4 network"))
            })
            .collect::<Result<Vec<u8>>>()?;
        if parsed[0] != 10 {
            return Err(unsupported("outside the workload address space"));
        }
        // A /16 whose host part is not zero is a typo, not an intent — say so
        // rather than quietly rounding it down to the network address.
        if parsed[2] != 0 || parsed[3] != 0 {
            return Err(unsupported("a /16 must end in .0.0"));
        }
        if !(lo..=hi).contains(&parsed[1]) {
            return Err(unsupported("outside the workload address space"));
        }
        Ok(parsed[1])
    }

    /// Validates an ARBITRARY `--subnet` and returns it as a prefix.
    ///
    /// Three questions, and each one refuses for a different reason because the
    /// mistakes are different:
    ///
    /// 1. **is it a prefix?** — `Cidr::parse` answers;
    /// 2. **is it private?** — only 10/8, 172.16/12 and 192.168/16. A workload
    ///    network in public space would make this engine hand out someone else's
    ///    addresses to the containers, and the symptom would be traffic vanishing
    ///    toward a destination that really exists on the internet;
    /// 3. **does a network fit there?** — `usable_for_network` (/8–/28).
    ///
    /// Overlap with existing networks is checked by whoever holds the list, in
    /// `create` — there is no access to the store here, and fetching it would make
    /// this function impossible to test without one.
    pub fn validate_subnet(subnet: &str) -> Result<Cidr> {
        let reject = |why: &str| {
            Error::SubnetInvalid(format!(
                "subnet '{subnet}': {why}. Use a private range — `10.0.0.0/8`, \
                 `172.16.0.0/12` or `192.168.0.0/16` — with a prefix between /8 \
                 and /28, or omit --subnet to let the engine pick a free one"
            ))
        };
        let c = Cidr::parse(subnet).ok_or_else(|| reject("not an IPv4 prefix"))?;
        if subnet.split_once('/').is_none() {
            return Err(reject("no prefix length"));
        }
        let is_private = [("10.0.0.0/8"), ("172.16.0.0/12"), ("192.168.0.0/16")]
            .iter()
            .filter_map(|r| Cidr::parse(r))
            .any(|r| r.len <= c.len && r.contains(c.base));
        if !is_private {
            return Err(reject("outside the private address space (RFC 1918)"));
        }
        c.usable_for_network().map_err(|e| reject(&e))?;
        if let Some((r, what)) = reserved_overlap(&c) {
            return Err(reject(&format!("overlaps {r}, {what}")));
        }
        Ok(c)
    }

    /// Validates a DECLARED gateway against the network's prefix.
    ///
    /// «External gateway» in a rootless SDN means something concrete and worth
    /// spelling out: the holder still owns the bridge and does the routing; what
    /// changes is the DEFAULT ROUTE the containers receive, which now points to the
    /// declared address — typically a border appliance ON THAT network. It is not
    /// «the network now belongs to someone else».
    ///
    /// So it has to be INSIDE the prefix (an address outside is not reachable over
    /// the link, and the route does not even install), and it cannot be the network
    /// or the broadcast address.
    pub fn validate_gateway(cidr: &Cidr, gw: &str) -> Result<()> {
        let reject = |why: &str| {
            Error::InvalidGateway(format!(
                "gateway '{gw}': {why}. It must be an address INSIDE {} that a workload on that \
                 network actually answers on (a firewall/appliance) — the holder keeps owning the \
                 bridge and routing; what changes is the default route the containers get",
                cidr.to_string_cidr()
            ))
        };
        let a = Cidr::parse_addr(gw).ok_or_else(|| reject("not an IPv4 address"))?;
        if !cidr.contains(a) {
            return Err(reject("outside the network's prefix"));
        }
        if a == cidr.base || a == cidr.last() {
            return Err(reject("is the network or broadcast address"));
        }
        Ok(())
    }

    /// Creates a network with an ARBITRARY prefix, refusing overlaps.
    ///
    /// The overlap is checked HERE and not in `validate_subnet` because it is the
    /// only question that needs to know what else exists — and handing out two
    /// networks that share addresses is the failure that raises no error at all: it
    /// gives two containers with the same IP and a network that works for one of
    /// them.
    pub fn create_with_cidr(&self, name: &str, cidr: Cidr) -> Result<Network> {
        // The name is a file name under the store. `create` checked its
        // alphabet and this did not: measured on v4.4.0, `network create
        // '../evil' --subnet 10.231.0.0/24` wrote the record OUTSIDE
        // `networks/` and answered 0.
        Self::validate_name(name)?;
        if let Ok(existing) = self.get(name) {
            return Ok(existing);
        }
        // Same lock as `create`, for the same reason: checking overlap against the
        // registry and only then writing is read-then-write. Two concurrent
        // creations of overlapping CIDRs both used to pass the check — and the
        // conflict this function exists to refuse ended up written.
        let lock_file = self.lock_path();
        let _lock = flock::ExclusiveLock::acquire(&lock_file).ok_or_else(|| {
            flock::ExclusiveLock::unavailable(
                &lock_file,
                "two overlapping subnets can both pass the overlap check",
            )
        })?;
        if let Ok(existing) = self.get(name) {
            return Ok(existing);
        }
        if let Some((r, what)) = reserved_overlap(&cidr) {
            return Err(Error::SubnetOverlap(format!(
                "subnet {} overlaps {r}, {what}",
                cidr.to_string_cidr()
            )));
        }
        // The records AND the realized `NetDef`s: a network only the VM path
        // created has no record here, and its addresses are just as taken.
        let records = self
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|n| (n.name, n.subnet));
        let realized = infra::network_list_in(&self.root())
            .into_iter()
            .map(|d| (d.name, d.prefix));
        for (other, subnet) in records.chain(realized) {
            if other == name {
                continue;
            }
            if let Some(c) = Cidr::parse(&subnet) {
                if c.overlaps(&cidr) {
                    return Err(Error::SubnetOverlap(format!(
                        "subnet {} overlaps network '{other}' ({})",
                        cidr.to_string_cidr(),
                        c.to_string_cidr()
                    )));
                }
            }
        }
        std::fs::create_dir_all(&self.dir)?;
        delonix_state::write_atomic(
            &self.path(name),
            format!("cidr={}\n", cidr.to_string_cidr()).as_bytes(),
        )?;
        self.get(name)
    }

    /// Creates a user network with an **explicit base octet** (`10.{base}.0.0/16`).
    /// Used to honor a `kind: Network`'s `spec.subnet` and to ALIGN the VMs' (infra)
    /// network plan to this — the `NetworkStore` is the source of truth for the
    /// prefix. Idempotent: if the network already exists, returns it as-is.
    pub fn create_with_base(&self, name: &str, base: u8) -> Result<Network> {
        if name.is_empty() || name == DEFAULT_NET {
            return Err(Error::ReservedNetworkName(
                "'bridge' is the default network (reserved)".into(),
            ));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(Error::InvalidNetworkName(format!(
                "invalid network name: '{name}'"
            )));
        }
        if self.path(name).exists() {
            let existing = self.get(name)?;
            // Idempotent for the SAME subnet (a re-`apply` of an unchanged
            // manifest must be a no-op), but a different one is a change this
            // cannot make: the base octet is the network's identity here, and
            // renumbering a live network would strand every workload already
            // addressed on it. Say so instead of returning the old one as if
            // the request had been honoured.
            if existing.prefix != format!("10.{base}") {
                return Err(Error::NetworkSubnetImmutable(format!(
                    "network '{name}' already exists as {} — a subnet cannot be \
                     changed in place (workloads are addressed on it); remove it \
                     and create it again if that is what you want",
                    existing.subnet
                )));
            }
            return Ok(existing);
        }
        let (lo, hi) = (first_user_base(), last_user_base());
        if !(lo..=hi).contains(&base) {
            return Err(Error::InvalidBaseOctet(format!(
                "invalid /16 base octet: {base} (workload space is 10.{lo}..10.{hi}; \
                 10.{} is the engine's default ingress network)",
                lo - 1
            )));
        }
        // Under the allocator's lock: a check-then-write of an octet races
        // another creation of the same octet exactly like `create` did.
        let lock_path = self.lock_path();
        let _lock = flock::ExclusiveLock::acquire(&lock_path).ok_or_else(|| {
            flock::ExclusiveLock::unavailable(
                &lock_path,
                "an unsynchronised allocation can put two networks on the same /16",
            )
        })?;
        // Two networks on the same /16 would share an IPAM range without either
        // knowing — the second one's allocations would collide with the first's.
        // Every occupant counts: a record in either form, and a `NetDef`.
        if used_bases(&self.root()).contains(&base) {
            let who = self
                .list()?
                .into_iter()
                .map(|n| (n.name, n.subnet))
                .chain(
                    infra::network_list_in(&self.root())
                        .into_iter()
                        .map(|d| (d.name, d.prefix)),
                )
                .find(|(_, sub)| {
                    Cidr::parse(sub).is_some_and(|c| {
                        c.overlaps(&Cidr {
                            base: u32::from_be_bytes([10, base, 0, 0]),
                            len: 16,
                        })
                    })
                })
                .map(|(n, _)| n)
                .unwrap_or_else(|| "?".into());
            return Err(Error::BaseOctetTaken(format!(
                "10.{base}.0.0/16 is already used by network '{who}'"
            )));
        }
        delonix_state::write_atomic(&self.path(name), base.to_string().as_bytes())?;
        self.get(name)
    }

    /// Merges `labels`/`annotations` into an existing network's record. A key
    /// mapped to `None` is REMOVED — the only way to unstamp a network that left
    /// a stack, so it has to be expressible.
    ///
    /// Rewrites the record LINE BY LINE, preserving every line it does not own —
    /// the same idiom as [`NetworkStore::add_overlay_peer`], and for the same
    /// reason: this format has several independent writers (`create`,
    /// `create_overlay`, `create_lan`) and a full re-serialization here would have
    /// to reproduce all of them correctly forever.
    ///
    /// Upgrades a legacy plain-integer record (`create` still writes that form) to
    /// `base=<n>` on the way, because a bare integer has nowhere to put a key.
    /// `get()` reads both, so the upgrade is invisible.
    pub fn set_metadata(
        &self,
        name: &str,
        labels: &[(String, Option<String>)],
        annotations: &[(String, Option<String>)],
    ) -> Result<Network> {
        if name.is_empty() || name == DEFAULT_NET {
            // The default bridge has no record on disk — there is nothing to stamp,
            // and silently succeeding would make a stack believe it owns it.
            return Err(Error::NoRecordToAnnotate(
                "the default 'bridge' network has no record to annotate".into(),
            ));
        }
        for (k, v) in labels.iter().chain(annotations.iter()) {
            if k.is_empty() || k.contains('=') || k.contains('\n') {
                return Err(Error::InvalidMetadataKey(format!(
                    "invalid metadata key: {k:?}"
                )));
            }
            // A literal newline would split the record into two lines and the
            // second one would read back as a key of its own. Refuse instead of
            // writing a record that means something else than what was asked.
            if v.as_deref().is_some_and(|v| v.contains('\n')) {
                return Err(Error::InvalidMetadataKey(format!(
                    "metadata value for {k:?} contains a newline"
                )));
            }
        }
        let raw = std::fs::read_to_string(self.path(name)).map_err(|e| {
            Error::from(delonix_model::Error::not_found_or_io(e, || {
                format!("network {name}")
            }))
        })?;
        // Legacy form: the whole record is the base octet.
        let mut out: Vec<String> = if let Ok(base) = raw.trim().parse::<u8>() {
            vec![format!("base={base}")]
        } else {
            raw.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.to_string())
                .collect()
        };
        let mut upsert = |prefix: &str, pairs: &[(String, Option<String>)]| {
            for (k, v) in pairs {
                let head = format!("{prefix}{k}=");
                out.retain(|l| !l.starts_with(&head));
                if let Some(v) = v {
                    out.push(format!("{head}{v}"));
                }
            }
        };
        upsert("label.", labels);
        upsert("annotation.", annotations);
        delonix_state::write_atomic(&self.path(name), (out.join("\n") + "\n").as_bytes())?;
        self.get(name)
    }

    /// Free `/16` base octet for the given name — the same allocator as
    /// [`Self::create`]. It was a third one, walking `100..239` (mostly OUTSIDE
    /// the workload space, where `-p` is refused) and falling through to the
    /// last candidate tried when everything was taken. The caller holds the lock.
    fn free_base(&self, name: &str) -> Result<u8> {
        pick_user_base(Network::base_for(name), &used_bases(&self.root()))
            .ok_or_else(|| self.no_free_subnet(name))
    }

    /// Creates an `overlay` network (bridge + VXLAN uplink): same as a user
    /// network (its own `/16`), but extends to several nodes via the `vni` and the
    /// list of `peers` (IPs of the other Delonix nodes). Without peers, it's local but already
    /// ready to join nodes (just recreate it with the same `vni`/`peers` there).
    pub fn create_overlay(
        &self,
        name: &str,
        vni: u32,
        peers: &[String],
        wg_ip: Option<&str>,
        subnet: Option<&str>,
    ) -> Result<Network> {
        if name.is_empty() || name == DEFAULT_NET {
            return Err(Error::ReservedNetworkName(
                "'bridge' is the default network (reserved)".into(),
            ));
        }
        if name == "host" || name == "none" {
            return Err(Error::ReservedNetworkName(format!(
                "'{name}' is a reserved driver"
            )));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(Error::InvalidNetworkName(format!(
                "invalid network name: '{name}'"
            )));
        }
        if self.path(name).exists() {
            return Err(Error::NetworkAlreadyExists(format!(
                "network '{name}' already exists"
            )));
        }
        if vni == 0 || vni > 0x00ff_ffff {
            return Err(Error::InvalidVni("invalid VNI (1..16777215)".into()));
        }
        let lock_path = self.lock_path();
        let _lock = flock::ExclusiveLock::acquire(&lock_path).ok_or_else(|| {
            flock::ExclusiveLock::unavailable(
                &lock_path,
                "an unsynchronised allocation can put two networks on the same /16",
            )
        })?;
        // An explicit `--subnet` is HONOURED (the same silent-drop the bridge
        // driver had until v0.47.0 — see `create_bridge`). For an overlay it is
        // not a nicety but a CORRECTNESS requirement: the `/16` is a shared L2
        // across nodes, so every node of the same overlay MUST land on the same
        // `base` (hence the same gateway `10.<base>.0.1`) — the operator passes
        // the same `--subnet` on each `network create`. Measured without this:
        // two nodes auto-picked DIFFERENT (coincidentally equal, but uncoordinated)
        // `/16`s, both bridges on `10.234.0.1`, and container-to-container ARP
        // never resolved across the overlay. Omitting `--subnet` keeps the old
        // auto-pick (fine for a single-node overlay or a throwaway).
        let base = match subnet {
            Some(s) => Self::base_from_subnet(s)?,
            None => self.free_base(name)?,
        };
        let wgip_line = wg_ip.map(|w| format!("wgip={w}\n")).unwrap_or_default();
        let body = format!(
            "driver=overlay\nbase={base}\nvni={vni}\npeers={}\n{wgip_line}",
            peers.join(",")
        );
        delonix_state::write_atomic(&self.path(name), body.as_bytes())?;
        self.get(name)
    }

    /// Adds/updates a peer of an existing overlay (idempotent) and returns the
    /// updated network. `peer` = `<node_ip>` or `<node_ip>=<pubkey>=<wg_ip>`. It's the
    /// building block of the gossip/reconciler (#6 phase 4): applying learned peers. Dedup
    /// by `node_ip` (key/wg_ip may have rotated → replaces).
    pub fn add_overlay_peer(&self, name: &str, peer: &str) -> Result<Network> {
        let net = self.get(name)?;
        if net.driver != DRIVER_OVERLAY {
            return Err(Error::NotAnOverlay(format!("'{name}' is not an overlay")));
        }
        let (new_ip, _) = parse_overlay_peer(peer);
        if new_ip.is_empty() {
            return Err(Error::InvalidOverlayPeer(
                "invalid peer (missing node_ip)".into(),
            ));
        }
        let mut peers: Vec<String> = net
            .peers
            .iter()
            .filter(|p| parse_overlay_peer(p).0 != new_ip)
            .cloned()
            .collect();
        peers.push(peer.to_string());
        self.rewrite_peers_line(name, &peers)
    }

    /// **Removes an overlay peer** — the inverse of [`Self::add_overlay_peer`],
    /// and its absence was a real gap: a peer taken out of the manifest stayed
    /// in the registry, and `network::converge` could only print a warning
    /// saying so.
    ///
    /// Matches on the `node_ip` alone, like the add does, so `10.0.0.7` removes
    /// `10.0.0.7=<key>=<wg_ip>` — the caller has the address, not necessarily
    /// the whole triple.
    ///
    /// **Idempotent**: removing a peer that is not there is `Ok`, symmetric with
    /// an add that replaces rather than duplicates. A converge that failed
    /// because the peer was already gone would turn a no-op into an error.
    pub fn remove_overlay_peer(&self, name: &str, peer: &str) -> Result<Network> {
        let net = self.get(name)?;
        if net.driver != DRIVER_OVERLAY {
            return Err(Error::NotAnOverlay(format!("'{name}' is not an overlay")));
        }
        let (gone, _) = parse_overlay_peer(peer);
        if gone.is_empty() {
            return Err(Error::InvalidOverlayPeer(
                "invalid peer (missing node_ip)".into(),
            ));
        }
        let peers: Vec<String> = net
            .peers
            .iter()
            .filter(|p| parse_overlay_peer(p).0 != gone)
            .cloned()
            .collect();
        self.rewrite_peers_line(name, &peers)
    }

    /// Re-persists replacing ONLY the `peers=` line (preserves base/vni/wgip).
    fn rewrite_peers_line(&self, name: &str, peers: &[String]) -> Result<Network> {
        self.rewrite_line(name, "peers", &peers.join(","))
    }

    /// Records the parts of the subnet this node hands out. The caller has
    /// checked them ([`crate::overlay::check_ranges`]).
    pub(crate) fn set_node_ranges(&self, name: &str, ranges: &[String]) -> Result<Network> {
        self.rewrite_line(name, "noderanges", &ranges.join(","))
    }

    /// Replaces the one line `key=`, or adds it. One writer for every such line,
    /// the same line-by-line discipline as `set_metadata`.
    fn rewrite_line(&self, name: &str, key: &str, value: &str) -> Result<Network> {
        let raw = std::fs::read_to_string(self.path(name)).map_err(|e| Error::Command {
            context: "read overlay",
            message: e.to_string(),
        })?;
        let head = format!("{key}=");
        let mut out: Vec<&str> = raw.lines().filter(|l| !l.starts_with(&head)).collect();
        let line = format!("{head}{value}");
        out.push(&line);
        delonix_state::write_atomic(&self.path(name), (out.join("\n") + "\n").as_bytes())?;
        self.get(name)
    }

    /// Creates a `macvlan`/`ipvlan` network: the container sits directly on the
    /// `parent`'s physical LAN (e.g.: `eno1`), with that LAN's `subnet`/`gateway`. Validates
    /// the name, the driver, the parent NIC's existence and the subnet format (CIDR).
    ///
    /// Create RECORDS the network; it does not touch the host — the same as
    /// Docker, where a macvlan network creates no link until a container
    /// attaches. The link is REALIZED at attach ([`crate::lan::realize_attach`]):
    /// a sub-interface enslaved to `parent`, addressed from `subnet`, and moved
    /// into the container's netns. That enslave needs `CAP_NET_ADMIN` in the
    /// host's initial netns, so it succeeds only on a rootful node and is
    /// refused — clearly — when rootless (see the [`crate::lan`] module).
    pub fn create_lan(
        &self,
        name: &str,
        driver: &str,
        parent: &str,
        subnet: &str,
        gateway: &str,
    ) -> Result<Network> {
        if name.is_empty() || name == DEFAULT_NET {
            return Err(Error::ReservedNetworkName(
                "'bridge' is the default network (reserved)".into(),
            ));
        }
        if name == "host" || name == "none" {
            return Err(Error::ReservedNetworkName(format!(
                "'{name}' is a reserved driver"
            )));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(Error::InvalidNetworkName(format!(
                "invalid network name: '{name}'"
            )));
        }
        if driver != DRIVER_MACVLAN && driver != DRIVER_IPVLAN {
            return Err(Error::UnknownDriver(format!("unknown driver: '{driver}'")));
        }
        if self.path(name).exists() {
            return Err(Error::NetworkAlreadyExists(format!(
                "network '{name}' already exists"
            )));
        }
        if !link_exists(parent) {
            return Err(Error::ParentNicMissing(format!(
                "parent NIC '{parent}' does not exist on the host"
            )));
        }
        if alloc_ip_cidr(subnet, "deadbeef").is_none() {
            return Err(Error::InvalidLanSubnet(format!(
                "invalid subnet: '{subnet}' (e.g. 192.168.1.0/24)"
            )));
        }
        // SECURITY WARNING (informed consent): macvlan/ipvlan put the container
        // DIRECTLY on the `parent`'s physical LAN, with its own IP/MAC. Traffic egresses
        // through the physical NIC BELOW the host's forward chain → it is NOT filterable by
        // Delonix's nft: NO per-container firewall, NO anti-spoof, NO inter-network isolation.
        // It's the nature of macvlan, not a bug — but the operator has to know it. For
        // FILTERED isolation, use a `bridge` network (default). See `is_lan_driver`.
        tracing::warn!(
            network = %name,
            driver = %driver,
            parent = %parent,
            "SECURITY WARNING — this network is UNFILTERED: containers sit directly on the \
             physical LAN of '{parent}', OUTSIDE Delonix's firewall, anti-spoof and isolation. \
             Use a `bridge` network if you need filtering."
        );
        let body =
            format!("driver={driver}\nparent={parent}\nsubnet={subnet}\ngateway={gateway}\n");
        delonix_state::write_atomic(&self.path(name), body.as_bytes())?;
        self.get(name)
    }

    /// Removes a network's record (does not touch the nft/bridge infrastructure).
    pub fn remove(&self, name: &str) -> Result<Network> {
        let net = self.get(name)?;
        // `get` one line above already proved the record is there, so a
        // failure here is almost certainly NOT absence — saying "no such
        // network" would send the operator to look for what they just read.
        std::fs::remove_file(self.path(name)).map_err(|e| {
            Error::from(delonix_model::Error::not_found_or_io(e, || {
                format!("network {name}")
            }))
        })?;
        Ok(net)
    }
}

/// CANONICAL types of the per-container L4 firewall, defined in
/// `delonix-model` (and persisted in the `Container` record of `delonix-compute`).
/// Re-exported here so that `apply_container_firewall` and the management API keep
/// using `delonix_sdn::ContainerFw`.
pub use delonix_model::records::{ContainerFw, FwRule};

/// Default slirp4netns IP/gateway/DNS (rootless network).
pub const SLIRP_IP: &str = "10.0.2.100";
pub const SLIRP_DNS: &str = "10.0.2.3";
/// The slirp's own gateway address — and the source address a published port sees for
/// clients coming from the host's own **loopback**, and only those.
///
/// Measured, not assumed (three clients, one container, nginx access log): a client on
/// `127.0.0.1` arrives as this address, while a client on the host's LAN address or on
/// a libvirt gateway arrives as ITSELF. libslirp cannot use a loopback address as a
/// source inside the emulated network — there is no route back to it — so it
/// substitutes the gateway; every routable source is carried through unchanged.
///
/// So source-based filtering DOES work on published ports (`ingress allow <c> <port>
/// --from <cidr>`, validated end to end: the allowed source gets 200, another source
/// gets nothing), and the per-source rate limit (`infra::do_l4guard`, keyed on
/// `ip saddr`) buckets real clients apart. The single exception is the loopback client,
/// which no source rule written for a real address will match — worth knowing when
/// testing a rule with `curl localhost`, since it fails for a reason that has nothing
/// to do with the rule.
pub const SLIRP_GW: &str = "10.0.2.2";

/// Attaches a **rootless** network to the container via `slirp4netns`: creates a `tap0` in the
/// container's netns (by PID) with NAT in *userspace* — **without root**. Waits for the
/// ready signal (`--ready-fd`) before returning; the slirp process follows the
/// container's life (exits when the netns disappears). (A13.)
/// Path of a container's OWN slirp api-socket (slirp-per-container
/// path, no custom network), by its init's PID.
///
/// **The naming convention lives only here.** `container update` needs this
/// path to publish/unpublish ports hot, and duplicating the `format!`
/// on the CLI side would make the two halves silently diverge the day
/// this changed.
pub fn slirp_container_sock(pid: i32) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("delonix-slirp-{pid}.sock"))
}

/// A unix socket's name is at most 107 bytes (`sun_path`), and
/// [`slirp_container_sock`] is built on `TMPDIR`, which a caller controls.
const SUN_PATH_MAX: usize = 107;

/// The argv of a per-container slirp, minus the trailing `<target> tap0`. PURE,
/// so the ONE thing that decides ownership can be asserted without spawning.
fn slirp_attach_args(api_sock: Option<&std::path::Path>, ready_fd: i32) -> Vec<String> {
    let mut args = vec![
        "--configure".to_string(),
        "--mtu=65520".to_string(),
        "--disable-host-loopback".to_string(),
        format!("--ready-fd={ready_fd}"),
    ];
    if let Some(sock) = api_sock {
        args.push(format!("--api-socket={}", sock.display()));
    }
    args
}

/// What to do with a per-container slirp's api-socket when the path does not
/// fit a unix socket's name. PURE, and the whole decision: `slirp_api_sock`
/// only maps it onto a `Result`, so reverting the rule fails a test instead of
/// only a release validation.
#[derive(Debug, PartialEq, Eq)]
enum ApiSockFit {
    /// It fits: the slirp gets the socket, and with it ownership and publishing.
    Use,
    /// Too long, and nothing to publish: start anyway, without the ownership
    /// token. A pathological `TMPDIR` is not a reason to break a `run` that
    /// worked yesterday; what is lost is the claim, and the caller says so.
    Degrade,
    /// Too long, and there ARE ports: refuse. Without the socket there is no
    /// way to publish, and starting would mean a record that names the port
    /// with nothing listening on the host — see [`api_sock_fit`].
    Refuse,
}

/// `len` is the socket path's length, `has_ports` whether anything is to be
/// published.
///
/// The asymmetry is the point, and it is a defect of mine from the same day as
/// the fix above. The publishing loop in [`slirp_attach`] sits inside
/// `if let Some(sock) = &api_sock`, and that guard was safe BY CONSTRUCTION
/// while `None` meant `publish.is_empty()`. Making the socket unconditional
/// (#1035) broke that invariant and turned the guard into a silent skip:
/// measured 2026-11-23 with a 134-byte `TMPDIR`, `container run -d -p 43225:80`
/// answered **rc=0**, `container port` printed `80/tcp -> 127.0.0.1:43225`, and
/// `ss` showed nothing listening on 43225 — a published port that is not, with
/// the listing agreeing with the record instead of with the host.
///
/// So `publish` IS consulted — not to decide whether a socket is wanted (it
/// always is), but whether losing it is fatal. That restores the invariant the
/// guard rests on: `None` ⇒ nothing to publish.
fn api_sock_fit(len: usize, has_ports: bool) -> ApiSockFit {
    if len <= SUN_PATH_MAX {
        ApiSockFit::Use
    } else if has_ports {
        ApiSockFit::Refuse
    } else {
        ApiSockFit::Degrade
    }
}

/// Whether a per-container slirp gets an api-socket, and which.
///
/// The socket is wanted ALWAYS, even with no port to publish. It used to be
/// conditional — no ports, no socket — and that is the defect: the api-socket is
/// not only how ports are published, it is the only ownership token the process
/// carries (see [`Slirp::is_ours`]). Without it a slirp of ours whose supervisor
/// died and whose netns outlived it could never be claimed by
/// `reap_orphan_slirp`, and that refusal is right — `slirp4netns` is not our
/// binary and rootless Podman spawns it with the same argv. So it leaked, one
/// process per container, forever. Measured 2026-11-23: the chaos harness left
/// 19 on a clean host and the engine's own `net netns down` answered «torn
/// down» with all 19 alive (#1035).
///
/// `Ok(None)` means, and is relied upon to mean, that there is nothing to
/// publish — see [`api_sock_fit`].
fn slirp_api_sock(pid: i32, publish: &[String]) -> Result<Option<std::path::PathBuf>> {
    let sock = slirp_container_sock(pid);
    let len = sock.as_os_str().len();
    match api_sock_fit(len, !publish.is_empty()) {
        ApiSockFit::Use => Ok(Some(sock)),
        ApiSockFit::Degrade => {
            // `tracing`, not `eprintln!`: a library does not write to the
            // terminal — the interface does. The `library_prints` ratchet
            // caught this one.
            tracing::warn!(
                bytes = len,
                max = SUN_PATH_MAX,
                "slirp api-socket path is too long — this container's slirp will carry \
                 no ownership token and can leak if its supervisor dies (see TMPDIR)"
            );
            Ok(None)
        }
        // `InvalidPublishSpec` and not `Command`: the latter renders as «system
        // call `X` failed», and nothing failed — we refused before spawning.
        ApiSockFit::Refuse => Err(Error::InvalidPublishSpec(format!(
            "cannot publish a port: the slirp api-socket would be {len} bytes ({}) and a \
             unix socket's name takes at most {SUN_PATH_MAX}. Shorten TMPDIR, or run \
             without -p.",
            sock.display()
        ))),
    }
}

pub fn slirp_attach(pid: i32, publish: &[String]) -> Result<()> {
    // ALWAYS, even with no port to publish. The api-socket is what the slirp
    // publishes host-forwards through (rootless Podman's model), and it is ALSO
    // the only ownership token the process carries — see `Slirp::is_ours`.
    // Without it, a slirp of ours whose supervisor died and whose netns outlived
    // it could never be claimed by `reap_orphan_slirp`, and the refusal is right
    // (`slirp4netns` is not our binary; Podman spawns it with the same argv). So
    // it leaked, one process per container, forever: measured 2026-11-23, the
    // chaos harness left 19 of them on a clean host and the engine's own
    // `net netns down` answered «torn down» with all 19 still alive (#1035).
    // `?`: with ports to publish and no socket to publish them through, this
    // refuses before spawning anything. `None` therefore still means «nothing
    // to publish», which is the invariant the `if let Some(sock)` below rests
    // on — see `api_sock_fit`.
    let api_sock = slirp_api_sock(pid, publish)?;
    let mut fds = [0i32; 2];
    // SAFETY: pipe() fills 2 fds.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(Error::Command {
            context: "pipe",
            message: "slirp ready-fd".into(),
        });
    }
    let (rd, wr) = (fds[0], fds[1]);
    if let Some(sock) = &api_sock {
        let _ = std::fs::remove_file(sock);
    }
    let mut args = slirp_attach_args(api_sock.as_deref(), wr);
    // Defence-in-depth (podman rootless default), the SAME hardening as the holder
    // slirp in `infra::start_slirp` (R5): own mount namespace with caps dropped
    // (`--enable-sandbox`) and a seccomp filter (`--enable-seccomp`), gated on the
    // binary advertising each flag so an older slirp4netns still brings the network
    // up. This is the per-container `-p` path, which must be hardened too.
    if crate::infra::slirp_supports("--enable-sandbox") {
        args.push("--enable-sandbox".to_string());
    }
    if crate::infra::slirp_supports("--enable-seccomp") {
        args.push("--enable-seccomp".to_string());
    }
    args.push(pid.to_string());
    args.push("tap0".to_string());
    let spawned = spawn_holding_only(&mut slirp_command(&args), wr);
    // SAFETY: the parent closes its write copy; only the slirp keeps it.
    unsafe { libc::close(wr) };
    match spawned {
        Ok(mut child) => {
            // BUG FOUND: this used to be a BARE blocking `read` with no poll
            // guard at all — if slirp4netns never signals AND never closes
            // the write end (a grandchild inheriting it, created WITHOUT
            // O_CLOEXEC, is enough), the read hangs the calling `run`
            // forever with no log and no exit. Same class of deadlock the
            // sibling `start_slirp` (infra.rs) already guards against with
            // `wait_readable` — applying the identical capped-wait pattern
            // here closes the gap in the per-container attach path too.
            if crate::infra::wait_readable(rd, 10_000) {
                let mut b = [0u8; 1];
                // SAFETY: reads 1 byte from a read-end already confirmed readable.
                unsafe {
                    libc::read(rd, b.as_mut_ptr() as *mut libc::c_void, 1);
                }
            } else {
                tracing::warn!(
                    "slirp4netns did not signal ready within 10s; the container network may not be operational"
                );
            }
            // SAFETY: rd is a valid fd owned by this function either way.
            unsafe {
                libc::close(rd);
            }
            // Publishes the ports via the api-socket (host → container, in userspace).
            // `None` only ever reaches here with `publish` empty (`api_sock_fit`),
            // so this guard skips nothing anyone asked for.
            if let Some(sock) = &api_sock {
                for spec in publish {
                    if let Ok((addr, hp, cp, proto)) = parse_publish_addr(spec) {
                        let forward = || slirp_add_hostfwd(sock, &hp, &cp, &proto, addr.as_deref());
                        if let Err(e) = forward_reaping_orphans(forward) {
                            // The slirp just spawned goes with the start it was
                            // for. It used to be left running (`mem::forget`):
                            // its target is killed by the caller a moment later,
                            // and a slirp4netns does not exit when its target
                            // does — one more orphan per failed start.
                            let _ = child.kill();
                            let _ = child.wait();
                            let _ = std::fs::remove_file(sock);
                            return Err(e);
                        }
                    }
                }
            }
            // The slirp runs for the container's lifetime — we don't wait for it.
            std::mem::forget(child);
            Ok(())
        }
        Err(e) => {
            // SAFETY: closes the read-end on error.
            unsafe { libc::close(rd) };
            Err(Error::Command {
                context: "slirp4netns",
                message: e.to_string(),
            })
        }
    }
}

/// One host-forward, and when it is refused, a second try once the slirps of
/// DEAD containers are out of the way.
///
/// The usual reason a publish is refused on this path is the port still being
/// held by the slirp of this container's previous incarnation: a slirp4netns
/// does not exit when its target does (measured 2026-10-01: two of them alive,
/// and listening, an hour after their targets), and a container that exits on
/// its own has nobody left who knows which slirp was its. The ingress path has
/// had this retry since [`run_network::publish_with_retry`]; the per-container
/// path had none, so a `container start` after such an exit failed for as long
/// as the orphan lived.
///
/// The retry is spent only when the sweep reaped something: a port held by an
/// unrelated process fails at once, with the error of the first attempt.
fn forward_reaping_orphans(forward: impl Fn() -> Result<()>) -> Result<()> {
    retry_after(
        forward,
        reap_orphan_slirp,
        40,
        std::time::Duration::from_millis(50),
    )
}

/// `attempt`, and when it fails and `clear` removed something, `attempt` again
/// up to `tries` times, `pause` apart — what `clear` removed is a process that
/// was only signalled, and it takes a moment to let go. The error returned is
/// the FIRST one: it names what was in the way.
fn retry_after<T>(
    attempt: impl Fn() -> Result<T>,
    clear: impl FnOnce() -> usize,
    tries: u32,
    pause: std::time::Duration,
) -> Result<T> {
    let first = match attempt() {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    if clear() == 0 {
        return Err(first);
    }
    for _ in 0..tries {
        std::thread::sleep(pause);
        if let Ok(v) = attempt() {
            return Ok(v);
        }
    }
    Err(first)
}

/// Spawns `cmd` detached from its caller's descriptors: stdio on `/dev/null`,
/// and of everything else the caller has open, only `keep` survives the `exec`.
///
/// **A helper that outlives its caller must not inherit what the caller holds.**
/// `Command` passes on every descriptor that is not close-on-exec, and the
/// callers here are in the middle of a container start, holding plain `pipe()`
/// ends: the container's log pipe, and the pipe a detached start reports
/// through. `slirp4netns` got them all (measured 2026-10-01, `readlink
/// /proc/<slirp>/fd/*`: both ends of the log pipe and the write end of the
/// supervisor's handshake), and a slirp lives as long as the container, or
/// longer:
///
/// * the log shim reads the log pipe until EOF, and never saw one — it stayed
///   behind for as long as the slirp did, after the container was removed;
/// * a `container start` whose supervisor had already reported a failure and
///   exited kept reading the handshake pipe for an EOF only the slirp could
///   give. It hung with no timeout and no message.
///
/// Same class as the log shim keeping its caller's sockets and the netns pin
/// keeping its caller's stderr: «detached» is not «done with the caller's fds».
///
/// The descriptors are marked close-on-exec rather than closed: `Command`
/// reports a failed `exec` through a pipe of its own, and closing that one
/// would turn «slirp4netns is not installed» into a silent success.
pub(crate) fn spawn_holding_only(
    cmd: &mut Command,
    keep: i32,
) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: the closure runs in the forked child before `exec` and makes only
    // async-signal-safe calls (`close_range`, `getrlimit`, `fcntl`); it touches
    // no memory the parent shares and allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            cloexec_all_but(keep);
            Ok(())
        });
    }
    in_own_session(cmd).spawn()
}

/// Starts `cmd` in a session, and so a process group, of its own.
///
/// For every process that outlives the invocation that starts it. A terminal
/// sends Ctrl-C to the whole foreground group, and `timeout` does the same with
/// its signal. The netns pin and the slirps were in the group of whichever
/// command started them, so interrupting that one command killed the pin, and
/// every container on the node lost its network (#1780).
pub(crate) fn in_own_session(cmd: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure runs in the forked child before `exec` and makes one
    // async-signal-safe call. `setsid` only fails for a group leader, which a
    // process that was just forked is not.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    }
}

/// Makes `cmd` leave ALL of its caller's descriptors behind at the `exec`,
/// stdio aside — for a long-lived process that sets its own stdio and is handed
/// nothing else, or is handed it by a later `pre_exec` (they run in the order
/// they were registered, so one that clears close-on-exec on the descriptors
/// the child needs still wins).
///
/// The netns pin and the control plane live for as long as the infra does, and
/// were spawned with whatever the invocation that happened to start them had
/// open. Their stderr was fixed on 2026-08-15, after it hung a caller reading a
/// pipe; every other descriptor the caller held went the same way and stayed.
pub(crate) fn leave_callers_descriptors(cmd: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: as in `spawn_holding_only` — the closure runs in the forked child
    // before `exec`, makes only async-signal-safe calls and allocates nothing.
    unsafe {
        cmd.pre_exec(|| {
            cloexec_all_but(2);
            Ok(())
        })
    }
}

/// The `slirp4netns` command, safe to run as the host's real root.
///
/// Its `--enable-sandbox` mounts a tmpfs on `/tmp`, after making only `/` private
/// and not the mounts below it. Rootless that is harmless: it runs behind a user
/// namespace, whose mounts are slaves. As real root, on a host where `/tmp` is a
/// mount of its own (Debian 13 and Fedora by default), it lands on the HOST's
/// `/tmp`: everything there disappears behind it, the holder's `control.sock`
/// included, with the real `/etc` bound at `/tmp/etc`, and slirp itself dies.
/// Measured with slirp4netns 1.2.1, without this engine involved (#1598).
///
/// Where `/tmp` is a plain directory (Ubuntu 24.04) the sandbox gets further and
/// does worse: it pivots and detaches the old root, whose mounts below `/` are
/// still shared, so the HOST loses `/sys/fs/cgroup`, `/dev/pts` and more. One
/// `run --net <network>` as root took a guest from 28 mounts to 14, with exit 0
/// (#1601, read at the time as a fault of the VM image).
fn slirp_command(args: &[String]) -> Command {
    let mut cmd = Command::new("slirp4netns");
    cmd.args(args);
    // SAFETY: geteuid() has no preconditions.
    if unsafe { libc::geteuid() } == 0 && delonix_node::in_initial_userns() {
        own_mount_namespace(&mut cmd);
    }
    cmd
}

/// Runs `cmd` in a mount namespace whose mounts never reach the host. Refuses to
/// start it when that cannot be arranged: the mounts would land on the host.
fn own_mount_namespace(cmd: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: the closure runs in the forked child before `exec`, over static C
    // strings, and only makes the `unshare` and `mount` syscalls.
    unsafe {
        cmd.pre_exec(|| {
            if libc::unshare(libc::CLONE_NEWNS) != 0
                || libc::mount(
                    std::ptr::null(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_REC | libc::MS_SLAVE,
                    std::ptr::null(),
                ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    }
}

/// Marks every descriptor from 3 up close-on-exec, except `keep` (a `keep` of
/// 2 or less excepts nothing).
///
/// # Safety
///
/// Async-signal-safe: meant for the child side of a `fork`, before its `exec`.
unsafe fn cloexec_all_but(keep: i32) {
    let keep = keep.max(2) as libc::c_uint;
    // `close_range(CLOSE_RANGE_CLOEXEC)` is Linux 5.11; an older kernel answers
    // EINVAL (5.9, 5.10) or ENOSYS, and gets the walk below.
    let range = |first: libc::c_uint, last: libc::c_uint| -> bool {
        first > last
            || libc::syscall(
                libc::SYS_close_range,
                first,
                last,
                libc::CLOSE_RANGE_CLOEXEC as libc::c_uint,
            ) == 0
    };
    if range(3, keep.saturating_sub(1)) && range(keep.saturating_add(1), libc::c_uint::MAX) {
        return;
    }
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let top = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
        lim.rlim_cur.min(1 << 20) as i32
    } else {
        1024
    };
    for fd in 3..top {
        if fd != keep as i32 {
            // EBADF for the numbers that are not open, which is most of them.
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

/// **Reaper of orphan slirp4netns** (#1 port-leak): when a container's process
/// exits ON ITS OWN (crash/exit, without `delonix stop`), the `slirp4netns` that
/// served its network may keep running — holding the published host port, which
/// blocks the restart ("add_hostfwd failed"). Scans `/proc` once, identifies
/// the slirp4netns whose **target pid** (last numeric arg of the cmdline) no longer exists and
/// kills them; also removes the obsolete `delonix-slirp-<pid>.sock` api-sockets.
/// Cheap (one pass over /proc) and safe: it only touches slirp4netns that are
/// OURS **and** have a dead target.
///
/// **The ownership half is not paranoia — without it this reaps other tools'
/// processes.** `slirp4netns` is not ours; rootless Podman spawns it with the same
/// argv shape (`… <target-pid> tap0`), so identifying by `argv[0]` alone made every
/// orphan slirp on the host a target. And this runs from
/// `publish_with_retry`, i.e. whenever one of OUR port publishes fails — so a port
/// conflict here would go and SIGTERM the networking of an unrelated engine on the
/// same machine. Reproduced live 2026-08-15 with a hand-started, podman-shaped slirp:
/// it was flagged for reaping while every real delonix slirp was correctly spared.
///
/// Same family as the shared-runtime-dir bug (see `infra::runtime_dir`) and as
/// `reap_orphan_hostfwds`'s `AuthoritativeLivePorts`: a destructive sweep over a
/// SHARED resource must ask the resource who owns it, never assume that everything
/// it can see is its own.
///
/// Returns how many it reaped.
pub fn reap_orphan_slirp() -> usize {
    reap_slirp_where(|s| {
        // Dead target = orphan. `kill(pid, 0)` == 0 ⇒ exists; ESRCH ⇒ dead.
        // SAFETY: kill with signal 0 sends no signal — only tests the pid's existence.
        let target_alive = unsafe { libc::kill(s.target, 0) } == 0;
        should_reap_orphan(s, target_alive)
    })
}

/// The whole decision of [`reap_orphan_slirp`], as a PURE function of the two
/// facts it rests on. Split out so the ownership half is covered by a test that
/// fails if someone drops it — a test on `is_ours` alone would keep passing.
fn should_reap_orphan(s: &Slirp, target_alive: bool) -> bool {
    s.is_ours() && !target_alive
}

/// **Kills ONE container's slirp4netns** (the one serving `target_pid`) and waits
/// for it to actually release the host port. Returns `true` if it killed any.
///
/// It exists because of a 100%-reproducible race: `slirp4netns` only exits
/// when it NOTICES the target's netns disappeared, and until then it keeps holding the
/// port published on the host. A `delonix container stop && delonix container
/// start` — the most natural restart idiom there is — always failed with
/// `add_hostfwd: slirp_add_hostfwd failed`, and started working a few seconds
/// later, on its own. `stop` has to release the resources `run` took,
/// synchronously, instead of leaving it to chance.
///
/// Surgical by design: only touches the slirp whose target is EXACTLY this pid.
/// Unlike [`reap_orphan_slirp`], it doesn't depend on the target already being dead
/// — the caller is the one who killed it.
pub fn reap_slirp_for(target_pid: i32) -> bool {
    // Deliberately NOT gated on `is_ours()`: the caller just killed `target_pid`
    // itself, so the slirp serving that exact pid is ours by construction — and a
    // container run without `-p` has no api-socket to be identified by.
    let n = reap_slirp_where(|s| s.target == target_pid);
    if n == 0 {
        return false;
    }
    // Short wait until the process actually exits: SIGTERM is asynchronous and without
    // this the next `start` would catch the port still occupied again — which is
    // exactly the bug this code exists to close.
    for _ in 0..50 {
        if !slirp_exists_for(target_pid) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    true
}

/// Scans `/proc` for `slirp4netns` processes and kills (SIGTERM) those
/// whose target pid satisfies `should_reap`. Returns how many it killed.
///
/// The scan was embedded in `reap_orphan_slirp`; it was extracted so the
/// surgical reaper ([`reap_slirp_for`]) shares exactly the same identification
/// logic — two copies would diverge the day the slirp's argv changed.
fn reap_slirp_where(should_reap: impl Fn(&Slirp) -> bool) -> usize {
    let mut reaped = 0;
    for s in list_slirps() {
        if !should_reap(&s) {
            continue;
        }
        // SAFETY: SIGTERM to a slirp4netns identified by its argv.
        unsafe {
            libc::kill(s.pid, libc::SIGTERM);
        }
        // Only the PER-CONTAINER socket. The ingress slirp's socket is shared by
        // every root on this uid, and unlinking it here would be the very bug
        // this function was just taught not to commit.
        let _ = std::fs::remove_file(slirp_container_sock(s.target));
        reaped += 1;
    }
    reaped
}

fn slirp_exists_for(target_pid: i32) -> bool {
    list_slirps().into_iter().any(|s| s.target == target_pid)
}

/// One running `slirp4netns`, as read from `/proc` in a single pass.
struct Slirp {
    /// The slirp4netns process itself.
    pid: i32,
    /// The pid whose netns it serves (`… <target> tap0`).
    target: i32,
    /// Its `--api-socket`, when it was started with one.
    api_sock: Option<PathBuf>,
}

impl Slirp {
    /// Whether THIS engine started it.
    ///
    /// The api-socket path is the only ownership token a slirp4netns carries: we
    /// choose that path, and it is either the ingress's shared socket or the
    /// per-container one derived from the target pid. Everything else in the argv
    /// (`--configure`, `--mtu`, the trailing `<pid> tap0`) is what ANY caller of
    /// slirp4netns writes, Podman included.
    ///
    /// Every per-container slirp of ours carries one SINCE #1035, ports or not:
    /// the old «no ports, no socket, so not ours» was the honest answer to a
    /// question nobody could answer, and it meant a slirp whose supervisor died
    /// and whose netns outlived it could never be claimed — one leaked process
    /// per container, measured at 19 after a single chaos run on a clean host.
    /// A slirp started by an OLDER binary still carries none and still answers
    /// `false`; that is the same honest answer, and `reap_slirp_for` (which
    /// knows its target by pid) remains the way to free a held host port.
    fn is_ours(&self) -> bool {
        let Some(sock) = &self.api_sock else {
            return false;
        };
        *sock == infra::slirp_sock_path() || *sock == slirp_container_sock(self.target)
    }
}

/// Builds a [`Slirp`] from one process's argv. PURE — the whole identification
/// lives here so it can be tested without a real `/proc` and without spawning
/// anything. Returns `None` for a process that is not a slirp4netns.
fn slirp_from_argv(pid: i32, argv: &[&[u8]]) -> Option<Slirp> {
    if !argv.first()?.ends_with(b"slirp4netns") {
        return None;
    }
    // The target pid is the second-to-last arg (… <pid> tap0): the last numeric one.
    // Scanned from the right so an `--mtu=65520` earlier in the argv can't win.
    let target = argv.iter().rev().find_map(|a| {
        std::str::from_utf8(a)
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
    })?;
    // Both spellings: we emit `--api-socket=<path>`, but a separate-argument
    // `--api-socket <path>` is equally valid and is what other callers write.
    let mut api_sock = None;
    for (i, a) in argv.iter().enumerate() {
        let s = std::str::from_utf8(a).unwrap_or("");
        if let Some(p) = s.strip_prefix("--api-socket=") {
            api_sock = Some(PathBuf::from(p));
        } else if s == "--api-socket" {
            api_sock = argv
                .get(i + 1)
                .and_then(|v| std::str::from_utf8(v).ok())
                .map(PathBuf::from);
        }
    }
    Some(Slirp {
        pid,
        target,
        api_sock,
    })
}

/// Every running slirp4netns on the host — OURS AND NOT. Callers that destroy
/// must filter with [`Slirp::is_ours`]; see [`reap_orphan_slirp`].
fn list_slirps() -> Vec<Slirp> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<i32>() else {
            continue; // not a process directory
        };
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        // cmdline = NUL-separated args.
        let argv: Vec<&[u8]> = cmdline
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(s) = slirp_from_argv(pid, &argv) {
            out.push(s);
        }
    }
    out
}

/// Asks slirp4netns (via the JSON api-socket) for a *host-forward* `host_port` →
/// `guest_port` on the container's IP ([`SLIRP_IP`]). It's how Podman publishes ports
/// in rootless. Retries briefly until the socket exists (the slirp creates it on startup).
pub fn slirp_add_hostfwd(
    sock: &std::path::Path,
    host_port: &str,
    guest_port: &str,
    proto: &str,
    spec_addr: Option<&str>,
) -> Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    // SAFE BY DEFAULT: binds the published port only to the loopback (127.0.0.1), not to
    // all interfaces. Two explicit opt-ins widen it, in this order of precedence: the
    // spec's own `hostIp` (`-p 0.0.0.0:8080:80`, Docker syntax) and the
    // DELONIX_PUBLISH_ADDR env var. Both validated as IPv4 so as not to inject into the
    // slirp api-socket's JSON — see `publish_bind_addr`.
    let host_addr = publish_bind_addr(spec_addr);
    let cmd = format!(
        r#"{{"execute":"add_hostfwd","arguments":{{"proto":"{proto}","host_addr":"{host_addr}","host_port":{host_port},"guest_addr":"{SLIRP_IP}","guest_port":{guest_port}}}}}"#
    );
    let mut last = String::new();
    for _ in 0..50 {
        match UnixStream::connect(sock) {
            Ok(mut s) => {
                // 500ms was too tight for the SINGLE slirp the whole ingress
                // shares, and the discarded read error made the consequence
                // silent AND wrong: a timeout left `resp` empty, an empty string
                // does not contain `"error"`, and the function fell through to
                // `Ok(())` — reporting a publish that may never have happened.
                // Same class as the control socket's 5s ceiling, one step worse:
                // there the symptom was an error with no subject, here it is a
                // false success.
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                s.write_all(cmd.as_bytes()).map_err(|e| reg_io(&e))?;
                let mut resp = String::new();
                if let Err(e) = s.read_to_string(&mut resp) {
                    return Err(Error::Command {
                        context: "slirp hostfwd",
                        message: format!(
                            "port {host_port}: no reply from the slirp api-socket ({e}) - \
                             the publish may or may not have been applied; check with \
                             `delonix net ingress ls`"
                        ),
                    });
                }
                if resp.contains("\"error\"") {
                    // The slirp answers with an opaque `add_hostfwd failed` for every
                    // cause. The overwhelmingly common one in rootless is a port below
                    // 1024, so name it here instead of leaving raw JSON as the only
                    // clue — the callers that don't preflight (ingress, compose,
                    // `container update --publish-add`, the docker API) all land here.
                    // An unparseable proto cannot reach here (the specs are validated
                    // upstream), and if it ever did the probes are skipped rather than
                    // guessed at — the hint would just be absent, never wrong.
                    let probe = Proto::parse(proto).ok();
                    let hint = match host_port.parse::<u16>() {
                        Ok(p)
                            if probe
                                .map(|pr| !can_bind_host_port(&host_addr, p, pr))
                                .unwrap_or(false) =>
                        {
                            format!(
                                " — binding port {p} on the host needs privilege \
                             (rootless cannot publish below \
                             net.ipv4.ip_unprivileged_port_start); publish on a higher \
                             port instead, e.g. -p 8080:{guest_port}"
                            )
                        }
                        // The callers that land here WITHOUT the `container run`
                        // preflight (ingress hot-publish, `container update
                        // --publish-add`) never ruled out a host process delonix
                        // doesn't track holding the port — name it if we can,
                        // same as the preflight does.
                        Ok(p)
                            if probe
                                .map(|pr| host_port_busy(&host_addr, p, pr))
                                .unwrap_or(false) =>
                        {
                            format!(
                                " — port {p}/{proto} is already in use on the host by {} \
                                 (not a delonix container); publish on another port instead",
                                host_port_owner_process(p)
                                    .unwrap_or_else(|| "another process".to_string())
                            )
                        }
                        _ => String::new(),
                    };
                    return Err(Error::Command {
                        context: "slirp hostfwd",
                        message: format!("port {host_port}: {}{hint}", resp.trim()),
                    });
                }
                // {"return":{}} = success
                if proto == "tcp" {
                    raise_accept_queue(&s, &host_addr, host_port);
                }
                return Ok(());
            }
            Err(e) => {
                last = e.to_string();
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
        }
    }
    Err(Error::Command {
        context: "slirp api-socket",
        message: last,
    })
}

/// Gives the port just opened over `api` an accept queue that takes a burst (see
/// [`listen_queue`]). Best effort: the port is published and serves without it,
/// so a refusal is said and never undoes the publish.
fn raise_accept_queue(api: &std::os::unix::net::UnixStream, host_addr: &str, host_port: &str) {
    let raised = (|| {
        let invalid = |e: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, e);
        let addr = std::net::SocketAddrV4::new(
            host_addr.parse().map_err(|_| invalid(host_addr.into()))?,
            host_port.parse().map_err(|_| invalid(host_port.into()))?,
        );
        // The process at the other end of the api-socket IS the slirp that
        // holds the port: no search, and no other slirp to confuse it with.
        let pid = delonix_host::peer_cred::peer_pid(api)
            .ok_or_else(|| std::io::Error::other("the slirp4netns process is not visible"))?;
        listen_queue::raise(pid, addr)
    })();
    if let Err(e) = raised {
        tracing::warn!(
            "port {host_port} is published, but its accept queue could not be raised ({e}): \
             it holds one waiting connection, so a burst of connections may stall for a \
             second or more"
        );
    }
}

fn reg_io(e: &std::io::Error) -> Error {
    Error::Command {
        context: "slirp hostfwd",
        message: e.to_string(),
    }
}

/// An active network connection relevant to a container, from `conntrack`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Connection {
    /// `external_in` (someone outside → container), `egress` (container → outside),
    /// `internal` (container ↔ container).
    pub kind: String,
    /// Name of the container involved (the destination in `external_in`/`internal`-from;
    /// the source in `egress`).
    pub container: String,
    /// The other end: external IP (`external_in`/`egress`) or container (`internal`).
    pub peer: String,
    pub port: String,
    pub proto: String,
}

/// Reads the ACTIVE connections via `conntrack -L` (netlink) and classifies those
/// that involve containers (`ip2name`: container IP → name). It's the basis of the
/// **engine**'s security monitor — only the host (global netns, root) sees this; each
/// container, in its own netns and without `CAP_NET_ADMIN`, sees only its
/// own connections, never another's. Returns `None` when the count is
/// UNMEASURED — `conntrack` absent, or `conntrack -L` refused (EPERM in
/// rootless, where it runs in the host netns the user cannot read) — so a
/// caller never shows an unreadable count as a real `0`.
pub fn list_connections(
    ip2name: &std::collections::HashMap<String, String>,
) -> Option<Vec<Connection>> {
    if ip2name.is_empty() {
        return Some(vec![]); // genuinely zero: no containers to match against
    }
    // `Ok` alone is NOT success: in rootless `conntrack -L` exits non-zero with
    // an empty stdout, which used to read as "0 connections". Distinguish an
    // unmeasured count from a true zero — the module's "unreadable is not zero"
    // rule (`Usage { bytes, unreadable }`): `None` = unmeasured.
    //
    // Read where the engine's traffic is TRACKED (#809): the containers' flows
    // live in the holder's network namespace, never in the host's. Measured
    // rootless: the host `conntrack -L` is refused (EPERM) while the same command
    // inside the holder — whose userns owns that netns, so CAP_NET_ADMIN holds —
    // lists the containers' flows (21 of a looping `wget`, none on the host).
    // The host table is the fallback for a node whose holder is down.
    let in_holder = infra::infra_join_argv().and_then(|argv| {
        let (cmd, args) = argv.split_first()?;
        Command::new(cmd)
            .args(args)
            .args(["conntrack", "-L"])
            .output()
            .ok()
    });
    let output = match in_holder {
        Some(o) if o.status.success() => o,
        _ => {
            let o = Command::new("conntrack").arg("-L").output().ok()?;
            if !o.status.success() {
                return None;
            }
            o
        }
    };
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    Some(classify_conntrack(&text, ip2name))
}

/// Classifies `conntrack -L` text into container connections. Split out of
/// `list_connections` (which does the I/O) so the parsing is testable without a
/// kernel. PURE.
fn classify_conntrack(
    text: &str,
    ip2name: &std::collections::HashMap<String, String>,
) -> Vec<Connection> {
    let is_cont = |ip: &str| ip2name.contains_key(ip);
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        let proto = line.split_whitespace().next().unwrap_or("tcp").to_string();
        let mut src = vec![];
        let mut dst = vec![];
        let mut dport = vec![];
        for tok in line.split_whitespace() {
            if let Some(v) = tok.strip_prefix("src=") {
                src.push(v);
            } else if let Some(v) = tok.strip_prefix("dst=") {
                dst.push(v);
            } else if let Some(v) = tok.strip_prefix("dport=") {
                dport.push(v);
            }
        }
        if src.len() < 2 || dst.is_empty() {
            continue;
        }
        let (o_src, o_dst, r_src) = (src[0], dst[0], src[1]);
        let port = dport.first().copied().unwrap_or("").to_string();
        if is_cont(r_src) && !is_cont(o_src) && o_src != "127.0.0.1" {
            let c = ip2name[r_src].clone();
            if seen.insert(format!("in:{o_src}:{c}:{port}")) {
                out.push(Connection {
                    kind: "external_in".into(),
                    container: c,
                    peer: o_src.into(),
                    port,
                    proto,
                });
            }
        } else if is_cont(o_src) && !is_cont(o_dst) && o_dst != "127.0.0.1" {
            let c = ip2name[o_src].clone();
            if seen.insert(format!("out:{c}:{o_dst}")) {
                out.push(Connection {
                    kind: "egress".into(),
                    container: c,
                    peer: o_dst.into(),
                    port,
                    proto,
                });
            }
        } else if is_cont(o_src) && is_cont(o_dst) {
            let (a, b) = (ip2name[o_src].clone(), ip2name[o_dst].clone());
            if seen.insert(format!("int:{a}:{b}")) {
                out.push(Connection {
                    kind: "internal".into(),
                    container: a,
                    peer: b,
                    port,
                    proto,
                });
            }
        }
    }
    out.truncate(200);
    out
}

/// The file holding the node's IPv6 ULA `/48` (ADR-0112 step 2). At the state
/// root, not under `ingress/` (the holder's runtime, which `system snapshot`
/// leaves out): losing it would renumber every network, so it travels.
pub const ULA_PREFIX_FILE: &str = "ula-prefix";

/// The node's ULA `/48`, `fdXX:XXXX:XXXX::/48`, generated ONCE and kept.
///
/// RFC 4193 §3.2: a 40-bit pseudo-random Global ID after `fd`. Taken from the
/// kernel's CSPRNG — the RFC's SHA-1 recipe exists for hosts without one. The
/// file is created exclusively, so two processes asking at once agree on the
/// first one written. A file that does not hold a valid `/48` is an error, never
/// silently replaced: replacing it would renumber the node.
pub fn node_ula_prefix(root: &std::path::Path) -> Result<String> {
    use std::io::{Read, Write};
    let path = root.join(ULA_PREFIX_FILE);
    let read = |raw: &str| -> Result<String> {
        parse_ula48(raw.trim()).ok_or_else(|| {
            Error::InvalidSubnet6(format!(
                "{} does not hold an IPv6 ULA /48 ({:?}) — fix or restore it; replacing it would renumber every network",
                path.display(),
                raw.trim()
            ))
        })
    };
    if let Ok(raw) = std::fs::read_to_string(&path) {
        return read(&raw);
    }
    let mut id = [0u8; 5];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut id))
        .map_err(Error::from)?;
    let prefix = format_ula48(&id);
    let _ = std::fs::create_dir_all(root);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => {
            f.write_all(format!("{prefix}\n").as_bytes())
                .and_then(|()| f.sync_all())
                .map_err(Error::from)?;
            Ok(prefix)
        }
        // Somebody else wrote it first: theirs is the node's.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read(&std::fs::read_to_string(&path).map_err(Error::from)?)
        }
        Err(e) => Err(Error::from(e)),
    }
}

/// `fd` + the 40-bit Global ID, as `fdXX:XXXX:XXXX::/48`. PURE.
fn format_ula48(id: &[u8; 5]) -> String {
    let a = std::net::Ipv6Addr::new(
        0xfd00 | u16::from(id[0]),
        u16::from_be_bytes([id[1], id[2]]),
        u16::from_be_bytes([id[3], id[4]]),
        0,
        0,
        0,
        0,
        0,
    );
    format!("{a}/48")
}

/// A canonical `fdXX:XXXX:XXXX::/48`. PURE.
fn parse_ula48(s: &str) -> Option<String> {
    let (addr, len) = s.split_once('/')?;
    let a: std::net::Ipv6Addr = addr.parse().ok()?;
    let seg = a.segments();
    let ok = len == "48" && seg[0] >> 8 == 0xfd && seg[3..].iter().all(|x| *x == 0);
    ok.then(|| format!("{a}/48"))
}

/// A `subnet6` a manifest may declare: an IPv6 `/64` inside `fc00::/7` with the
/// host bits clear, and not the slirp's own `fd00::/64`. Returned canonical, so
/// two spellings of one prefix compare equal. PURE.
pub fn validate_subnet6(s: &str) -> Result<String> {
    let bad = |why: &str| Error::InvalidSubnet6(format!("subnet6 {s:?}: {why}"));
    let (addr, len) = s
        .trim()
        .split_once('/')
        .ok_or_else(|| bad("not a prefix (`fdXX:…::/64`)"))?;
    if len != "64" {
        return Err(bad("a network's IPv6 prefix is a /64"));
    }
    let a: std::net::Ipv6Addr = addr.parse().map_err(|_| bad("not an IPv6 address"))?;
    let seg = a.segments();
    if seg[0] & 0xfe00 != 0xfc00 {
        return Err(bad("not a unique local address (fc00::/7)"));
    }
    if seg[4..].iter().any(|x| *x != 0) {
        return Err(bad("host bits set"));
    }
    if seg[..4] == [0xfd00, 0, 0, 0] {
        return Err(bad("fd00::/64 is the slirp uplink's own IPv6 network"));
    }
    Ok(format!("{a}/64"))
}

/// The lowest free `/64` of the node's `/48` (subnet ID 1 upwards; ID 0 is the
/// infra network's). PURE.
fn next_free_subnet6(node48: &str, taken: &[String]) -> Option<String> {
    let base: std::net::Ipv6Addr = node48.split_once('/')?.0.parse().ok()?;
    let seg = base.segments();
    (1..=u16::MAX).find_map(|id| {
        let a = std::net::Ipv6Addr::new(seg[0], seg[1], seg[2], id, 0, 0, 0, 0);
        let p = format!("{a}/64");
        (!taken.contains(&p)).then_some(p)
    })
}

/// ADR-0112 step 2: the node's `/48` and the per-network `/64`.
#[cfg(test)]
mod subnet6_tests {
    use super::*;

    #[test]
    fn the_node_prefix_is_an_rfc_4193_48_made_once_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let a = node_ula_prefix(tmp.path()).unwrap();
        assert!(parse_ula48(&a).is_some(), "{a}");
        assert!(a.starts_with("fd") && a.ends_with("::/48"), "{a}");
        assert_eq!(node_ula_prefix(tmp.path()).unwrap(), a, "regenerated");
        // A damaged file is an error, never silently replaced (it would renumber).
        std::fs::write(tmp.path().join(ULA_PREFIX_FILE), "garbage\n").unwrap();
        assert_eq!(node_ula_prefix(tmp.path()).unwrap_err().number(), 1362);
        // Two random IDs differ (40 bits).
        let other = tempfile::tempdir().unwrap();
        assert_ne!(node_ula_prefix(other.path()).unwrap(), a);
    }

    #[test]
    fn a_declared_subnet6_is_a_canonical_ula_64() {
        assert_eq!(
            validate_subnet6("fd12:3456:789a:0001::/64").unwrap(),
            "fd12:3456:789a:1::/64"
        );
        for bad in [
            "fd12:3456:789a:1::/48",
            "2001:db8::/64",
            "fd12:3456:789a:1::5/64",
            "fd00::/64",
            "fd12::",
            "nonsense/64",
        ] {
            assert_eq!(validate_subnet6(bad).unwrap_err().number(), 1362, "{bad}");
        }
    }

    #[test]
    fn networks_get_distinct_64s_and_keep_them() {
        let tmp = tempfile::tempdir().unwrap();
        let st = NetworkStore::open(tmp.path()).unwrap();
        st.create_with_cidr("a", Cidr::parse("172.20.0.0/24").unwrap())
            .unwrap();
        st.create_with_cidr("b", Cidr::parse("10.20.5.0/24").unwrap())
            .unwrap();
        let a = st.assign_subnet6("a", None).unwrap();
        let b = st.assign_subnet6("b", None).unwrap();
        assert_ne!(a, b, "the two networks that shared fd00:20::/64 now differ");
        let node = node_ula_prefix(tmp.path()).unwrap();
        let node_head = node.trim_end_matches("::/48");
        assert!(
            a.starts_with(node_head) && b.starts_with(node_head),
            "{a} {b} {node}"
        );
        assert!(
            a.ends_with(":1::/64"),
            "the first allocation is subnet ID 1: {a}"
        );
        // Recorded, and idempotent.
        assert_eq!(st.get("a").unwrap().subnet6.as_deref(), Some(a.as_str()));
        assert_eq!(st.assign_subnet6("a", None).unwrap(), a);
        // Moving it, or taking another network's, is refused.
        assert_eq!(
            st.assign_subnet6("a", Some("fd99::/64"))
                .unwrap_err()
                .number(),
            5309
        );
        st.create_with_cidr("c", Cidr::parse("10.30.0.0/24").unwrap())
            .unwrap();
        assert_eq!(st.assign_subnet6("c", Some(&b)).unwrap_err().number(), 5309);
        // A declared one is honoured.
        assert_eq!(
            st.assign_subnet6("c", Some("fd99:1:2:3::/64")).unwrap(),
            "fd99:1:2:3::/64"
        );
    }

    #[test]
    fn records_from_before_are_backfilled_once() {
        let tmp = tempfile::tempdir().unwrap();
        let st = NetworkStore::open(tmp.path()).unwrap();
        st.create_with_cidr("old", Cidr::parse("10.40.0.0/24").unwrap())
            .unwrap();
        assert!(st.get("old").unwrap().subnet6.is_none());
        assert_eq!(st.backfill_subnet6().unwrap(), 1);
        assert!(st.get("old").unwrap().subnet6.is_some());
        assert_eq!(st.backfill_subnet6().unwrap(), 0, "only once");
    }
}

#[cfg(test)]
mod tests {

    /// #809: a genuine zero (no containers) is `Some([])`, never `None` — and
    /// `None` is reserved for an UNMEASURED count (conntrack absent / EPERM in
    /// rootless), so the monitor never shows an unreadable count as `0`. Also
    /// pins the conntrack classification (external_in / egress / internal).
    #[test]
    fn connections_tell_zero_from_unmeasured_and_classify() {
        use std::collections::HashMap;
        // No containers → a genuine zero, `Some([])`, not `None`/unmeasured.
        assert!(matches!(
            super::list_connections(&HashMap::new()),
            Some(v) if v.is_empty()
        ));
        let mut m = HashMap::new();
        m.insert("10.0.0.5".to_string(), "web".to_string());
        m.insert("10.0.0.6".to_string(), "db".to_string());
        // original tuple then reply tuple, as `conntrack -L` prints them.
        let text = "\
tcp 6 100 ESTABLISHED src=1.2.3.4 dst=10.0.0.5 sport=5000 dport=80 src=10.0.0.5 dst=1.2.3.4 sport=80 dport=5000
tcp 6 100 ESTABLISHED src=10.0.0.5 dst=9.9.9.9 sport=4000 dport=443 src=9.9.9.9 dst=10.0.0.5 sport=443 dport=4000
tcp 6 100 ESTABLISHED src=10.0.0.5 dst=10.0.0.6 sport=3000 dport=5432 src=10.0.0.6 dst=10.0.0.5 sport=5432 dport=3000";
        let out = super::classify_conntrack(text, &m);
        assert!(
            out.iter().any(|c| c.kind == "external_in"
                && c.container == "web"
                && c.peer == "1.2.3.4"
                && c.port == "80"),
            "{out:?}"
        );
        assert!(
            out.iter()
                .any(|c| c.kind == "egress" && c.container == "web" && c.peer == "9.9.9.9"),
            "{out:?}"
        );
        assert!(out.iter().any(|c| c.kind == "internal"), "{out:?}");
    }

    /// **The installed base must not move.** Every network that exists today has
    /// leases derived from the /16 formula, and the generalisation has nothing to
    /// gain by changing it. This test pins the OLD formula, value by value, so that
    /// a future generalisation does not "tidy it away" without noticing.
    #[test]
    fn the_16_stays_byte_for_byte_as_it_was() {
        // ids chosen to touch the three branches of the clamp: b<2, b normal, b=255.
        for (id, expected) in [
            ("00000000", "10.210.0.2"),   // b=0 -> 2
            ("00000001", "10.210.0.2"),   // b=1 -> 2
            ("0000010f", "10.210.1.15"),  // normal
            ("000000ff", "10.210.0.254"), // b=255 -> 254
            ("abcdef12", "10.210.239.18"),
        ] {
            assert_eq!(derive_ip_in("10.210", id), expected, "id={id}");
        }
    }

    /// And prefixes that are not /16 now work too — with the SAME exclusions
    /// (network, gateway, broadcast), which is what makes the general rule the same
    /// rule and not a different one.
    #[test]
    fn an_arbitrary_prefix_allocates_within_itself_and_respects_the_exclusions() {
        for cidr in ["172.20.4.0/22", "192.168.1.0/28", "10.0.0.0/8"] {
            let net = Cidr::parse(cidr).unwrap();
            for id in ["00000000", "deadbeef", "0000000a", "ffffffff"] {
                let ip = derive_ip_in(cidr, id);
                let a = Cidr::parse_addr(&ip).unwrap_or_else(|| panic!("{ip} does not parse"));
                assert!(net.contains(a), "{cidr}: {ip} outside the prefix");
                assert_ne!(a, net.base, "{cidr}: {ip} is the network address");
                assert_ne!(a, net.base + 1, "{cidr}: {ip} is the gateway");
                assert_ne!(a, net.last(), "{cidr}: {ip} is the broadcast");
                assert!(valid_ip_in_subnet(cidr, &ip), "{cidr}: {ip} rejected");
            }
        }
    }

    /// The exclusions remain the three, and not one more — a test that only checked
    /// «is inside» would let the gateway be handed to a container, a collision that
    /// only shows up when the network stops working for everyone.
    #[test]
    fn the_network_gateway_and_broadcast_are_the_only_ones_excluded() {
        let cidr = "192.168.1.0/28"; // 16 addresses: easy to enumerate in full
        let net = Cidr::parse(cidr).unwrap();
        let mut accepted = 0;
        for a in net.base..=net.last() {
            let ip = Cidr::fmt_u32(a);
            let ok = valid_ip_in_subnet(cidr, &ip);
            let should = a != net.base && a != net.base + 1 && a != net.last();
            assert_eq!(ok, should, "{ip}");
            accepted += ok as u32;
        }
        assert_eq!(accepted, 13, "a /28 has 16 addresses minus the 3 reserved");
        // And an address from OUTSIDE is never accepted, however similar it looks.
        assert!(!valid_ip_in_subnet(cidr, "192.168.2.5"));
        assert!(!valid_ip_in_subnet(cidr, "192.168.1.16"));
    }

    /// **Exhaustive over ALL prefixes**, which is the only way to guarantee the
    /// mask arithmetic has no hole somewhere in the middle: a shift bug does not
    /// show up in the /16 everyone tests, it shows up in the /31.
    ///
    /// Five invariants a prefix must ALWAYS respect:
    #[test]
    fn invariants_of_every_prefix_from_0_to_32() {
        for len in 0u8..=32 {
            for base_s in [
                "0.0.0.0",
                "10.0.0.0",
                "172.16.0.0",
                "192.168.1.0",
                "255.255.255.255",
            ] {
                let c = Cidr::parse(&format!("{base_s}/{len}")).expect("valid prefix");

                // 1. contains its own base and its own last address.
                assert!(c.contains(c.base), "{c:?} does not contain the base");
                assert!(c.contains(c.last()), "{c:?} does not contain the last");

                // 2. the last is never smaller than the base.
                assert!(c.last() >= c.base, "{c:?} last < base");

                // 3. overlaps with itself, always (reflexive).
                assert!(c.overlaps(&c), "{c:?} does not overlap itself");

                // 4. the gateway, when it exists, is INSIDE the prefix — this is
                //    exactly what failed on /31 and /32.
                if let Some(gw) = c.gateway() {
                    let g = Cidr::parse_addr(&gw).expect("parseable gateway");
                    assert!(c.contains(g), "{c:?} gateway {gw} outside the prefix");
                    assert!(c.len <= 30, "{c:?} should not have a gateway");
                }

                // 5. round-trip: the text it prints parses back to the same prefix.
                let roundtrip = Cidr::parse(&c.to_string_cidr()).expect("round-trip");
                assert_eq!(roundtrip, c, "round-trip changed {c:?}");
            }
        }
    }

    /// The case that broke the previous implementation, isolated so it does not
    /// come back: at the top of the address space, `base + 1` overflows. In debug it
    /// was a panic; in RELEASE it was a silent wrap to `0.0.0.0` — a network with
    /// the null address as its gateway, configured without a word.
    #[test]
    fn the_top_of_the_address_space_does_not_overflow() {
        let top = Cidr::parse("255.255.255.255/32").unwrap();
        assert_eq!(top.gateway(), None, "a /32 has no gateway");
        assert_eq!(top.last(), u32::MAX);
        // And a /30 right at the top, where there is still a gateway but the +1 is
        // close to the end.
        let almost = Cidr::parse("255.255.255.252/30").unwrap();
        assert_eq!(almost.gateway().as_deref(), Some("255.255.255.253"));
    }

    /// `/31` (RFC 3021, point-to-point) and `/32` are VALID prefixes — `parse` has
    /// to accept them, because they serve to read a peer's address or a route — but
    /// they are not workload networks. The two questions are separated on purpose,
    /// and merging them would make the type useless for everything else.
    #[test]
    fn parse_accepts_what_cannot_serve_as_a_network_and_validation_is_what_refuses() {
        for s in ["10.0.0.1/32", "10.0.0.0/31", "10.0.0.0/30", "10.0.0.0/0"] {
            assert!(Cidr::parse(s).is_some(), "parse refused {s}");
            assert!(
                Cidr::parse(s).unwrap().usable_for_network().is_err(),
                "{s} should not serve as a workload network"
            );
        }
        for s in [
            "10.0.0.0/8",
            "10.210.0.0/16",
            "172.20.4.0/22",
            "192.168.1.0/28",
        ] {
            assert!(
                Cidr::parse(s).unwrap().usable_for_network().is_ok(),
                "{s} should serve"
            );
        }
    }

    /// Overlap, exhaustive over a small space: a /24 split into two /25 does not
    /// overlap between the halves, but each overlaps the parent — and the relation
    /// is symmetric in ALL cases. It is the fencepost bug across every combination,
    /// not just the one that happened to get written.
    #[test]
    fn overlap_is_symmetric_and_hierarchical_across_the_whole_space() {
        let parent = Cidr::parse("192.168.0.0/24").unwrap();
        let mut children = Vec::new();
        for i in (0..256).step_by(16) {
            children.push(Cidr::parse(&format!("192.168.0.{i}/28")).unwrap());
        }
        for (i, a) in children.iter().enumerate() {
            assert!(parent.overlaps(a) && a.overlaps(&parent), "{a:?} vs parent");
            for (j, b) in children.iter().enumerate() {
                let expected = i == j;
                assert_eq!(a.overlaps(b), expected, "{a:?} vs {b:?}");
                assert_eq!(a.overlaps(b), b.overlaps(a), "asymmetric: {a:?} {b:?}");
            }
        }
        // And a neighbour from another space never overlaps.
        let other = Cidr::parse("192.168.1.0/24").unwrap();
        assert!(!parent.overlaps(&other) && !other.overlaps(&parent));
    }

    /// The LEGACY form still means what it always meant.
    ///
    /// Every record written before this stores one octet (`210`) or two (`10.210`),
    /// and it meant `10.210.0.0/16`. If this reading changed, each existing network
    /// would start pointing to a different address space — the worst migration
    /// possible, and a silent one.
    #[test]
    fn the_legacy_two_octet_form_is_a_slash_16() {
        let legacy = Cidr::parse("10.210").expect("two octets");
        assert_eq!(legacy.len, 16);
        assert_eq!(legacy.to_string_cidr(), "10.210.0.0/16");
        assert_eq!(legacy, Cidr::parse("10.210.0.0/16").unwrap());
        // And the gateway is still the `.0.1` it always was.
        assert_eq!(legacy.gateway().as_deref(), Some("10.210.0.1"));
    }

    /// Host bits are CLEARED, not refused: `10.210.5.7/16` is how you write «the
    /// /16 this address sits in», and refusing it would be pedantry.
    #[test]
    fn host_bits_are_cleared_instead_of_refused() {
        assert_eq!(
            Cidr::parse("10.210.5.7/16").unwrap().to_string_cidr(),
            "10.210.0.0/16"
        );
        assert_eq!(
            Cidr::parse("192.168.1.130/25").unwrap().to_string_cidr(),
            "192.168.1.128/25"
        );
    }

    /// The question `network create` has to answer before handing out a second
    /// network: do they share any address?
    ///
    /// The tricky case is prefixes of DIFFERENT size — a `/24` inside a `/16` does
    /// not have the same base and overlaps all the same. Comparing the bases only
    /// works after masking them by the SHORTER prefix.
    #[test]
    fn overlap_catches_a_prefix_inside_another() {
        let sixteen = Cidr::parse("10.210.0.0/16").unwrap();
        let inside = Cidr::parse("10.210.7.0/24").unwrap();
        assert!(sixteen.overlaps(&inside), "a /24 inside a /16");
        assert!(inside.overlaps(&sixteen), "and it is symmetric");

        let outside = Cidr::parse("10.211.0.0/16").unwrap();
        assert!(!sixteen.overlaps(&outside));
        // Adjacent ones do not overlap, which is the classic fencepost bug.
        let a = Cidr::parse("192.168.0.0/25").unwrap();
        let b = Cidr::parse("192.168.0.128/25").unwrap();
        assert!(!a.overlaps(&b), "adjacent ones do not overlap");
    }

    #[test]
    fn size_and_membership() {
        let c = Cidr::parse("172.20.4.0/22").unwrap();
        assert_eq!(c.size(), 1024);
        assert_eq!(c.gateway().as_deref(), Some("172.20.4.1"));
        assert!(c.contains(Cidr::parse_addr("172.20.5.9").unwrap()));
        assert!(!c.contains(Cidr::parse_addr("172.20.8.1").unwrap()));
        // A /32 is a single address, and must not blow up on the shift.
        assert_eq!(Cidr::parse("10.0.0.1/32").unwrap().size(), 1);
    }

    #[test]
    fn refuses_what_is_not_a_prefix() {
        for bad in [
            "",
            "10.210.0.0/33",
            "10.300.0.0/16",
            "abc",
            "10.1.1.1.1/8",
            "/16",
        ] {
            assert!(Cidr::parse(bad).is_none(), "accepted {bad:?}");
        }
    }

    /// **A network with `cidr=` lost its ownership on every read.** The `cidr`
    /// branch returned from inside the line loop, before the pass that collects the
    /// `label.`/`annotation.` keys — so `stack apply` stamped `delonix.io/stack`,
    /// the next `get` threw it away, and the plan proposed adopting again what it
    /// had just owned. ETERNAL drift, in the most common case there is: a
    /// `kind: Network` with `subnet:`.
    ///
    /// Measured before the fix with the E2E battery: `stack plan
    /// --detailed-exitcode` answered **2** on an unchanged manifest — a drift gate
    /// in CI red every single day.
    #[test]
    fn a_network_with_cidr_does_not_lose_its_ownership() {
        use super::NetworkStore;
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        let store = NetworkStore::open(tmp).unwrap();
        let c = super::Cidr::parse("10.251.0.0/16").expect("valid cidr");
        store.create_with_cidr("comcidr", c).unwrap();
        // Precondition: the record is EXACTLY the form that lost the labels.
        let raw = std::fs::read_to_string(tmp.join("networks/comcidr")).unwrap();
        assert!(raw.contains("cidr="), "raw={raw:?}");

        store
            .set_metadata(
                "comcidr",
                &[("delonix.io/stack".into(), Some("loja".into()))],
                &[("delonix.io/last-applied".into(), Some("{\"a\":1}".into()))],
            )
            .unwrap();

        let n = store.get("comcidr").unwrap();
        assert_eq!(
            n.labels.get("delonix.io/stack").map(String::as_str),
            Some("loja"),
            "ownership has to survive the read, otherwise the plan re-adopts forever"
        );
        assert_eq!(
            n.annotations
                .get("delonix.io/last-applied")
                .map(String::as_str),
            Some("{\"a\":1}")
        );
        // And `cidr` still wins: the network is the one that was requested, not one
        // rebuilt from a `base=` this record does not even have.
        assert_eq!(n.subnet, "10.251.0.0/16");
        // `list` is what the reconciler uses, and it goes through the SAME `get`.
        let listed = store.list().unwrap();
        let found = listed.iter().find(|x| x.name == "comcidr").expect("listed");
        assert_eq!(
            found.labels.get("delonix.io/stack").map(String::as_str),
            Some("loja")
        );
    }

    /// `create` still writes the LEGACY form (the bare base octet), which has
    /// nowhere to put a key. Stamping ownership has to upgrade it to `base=<n>`
    /// on the way — and the upgrade must be invisible, i.e. the network keeps the
    /// exact same bridge/prefix/subnet it had, because containers are already
    /// attached to them.
    #[test]
    fn set_metadata_updates_a_legacy_record_without_changing_the_network() {
        use super::NetworkStore;
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        let store = NetworkStore::open(tmp).unwrap();
        let before = store.create("interna").unwrap();
        // Precondition: the record really is the legacy bare-integer form.
        let raw = std::fs::read_to_string(tmp.join("networks/interna")).unwrap();
        assert!(raw.trim().parse::<u8>().is_ok(), "raw={raw:?}");

        let after = store
            .set_metadata(
                "interna",
                &[("delonix.io/stack".into(), Some("web".into()))],
                &[(
                    "delonix.io/last-applied".into(),
                    Some("{\"subnet\":1}".into()),
                )],
            )
            .unwrap();
        assert_eq!(after.bridge, before.bridge);
        assert_eq!(after.subnet, before.subnet);
        assert_eq!(after.gateway, before.gateway);
        assert_eq!(after.labels.get("delonix.io/stack").unwrap(), "web");
        assert_eq!(
            after.annotations.get("delonix.io/last-applied").unwrap(),
            "{\"subnet\":1}"
        );
        // Re-reading from disk gives the same thing (the upgrade was persisted).
        let reread = store.get("interna").unwrap();
        assert_eq!(reread.labels, after.labels);
        assert_eq!(reread.subnet, before.subnet);
    }

    /// The record has several independent writers, so `set_metadata` rewrites it
    /// line by line and must not eat the lines it does not own — an overlay that
    /// lost its `vni`/`peers` to an ownership stamp would silently stop reaching
    /// the other nodes.
    /// REGRESSION: a reader must NEVER observe a partially-written network record.
    ///
    /// Every record here was written with a bare `fs::write`, which TRUNCATES the target
    /// and only then fills it — while `ipam.rs`, in this same crate, had been using
    /// `write_atomic` all along. Two failure modes, and the second is the nasty one:
    ///
    /// * a torn multi-line body loses lines, and `get()` ignores missing keys on purpose
    ///   (that is what lets an older binary read a newer record), so the network comes back
    ///   DEGRADED rather than failing;
    /// * a torn base-octet write is worse — `get()` parses a bare number as the old format,
    ///   so `"142"` truncated to `"14"` is still a perfectly valid octet. The network
    ///   silently moves to another /16 and every container on the old prefix goes dark.
    ///
    /// `create_overlay` HONOURS an explicit `--subnet` — the correctness fix of
    /// ADR-0084 blocker #2: for an overlay the `/16` is a shared L2 across nodes,
    /// so passing the same subnet on each node is what lands them on the same
    /// `base`/gateway. Two overlays with the same subnet get the same prefix; an
    /// unsupported subnet is refused (not silently auto-picked); omitting it keeps
    /// the auto-pick.
    #[test]
    fn create_overlay_honours_the_explicit_subnet() {
        let tmp = tempfile::tempdir().unwrap();
        let st = NetworkStore::open(tmp.path()).unwrap();

        let a = st
            .create_overlay("a", 42, &[], None, Some("10.244.0.0/16"))
            .unwrap();
        assert_eq!(a.subnet, "10.244.0.0/16");
        assert_eq!(a.gateway, "10.244.0.1");

        // A second overlay with the SAME subnet lands on the SAME prefix (the
        // cross-node coordination this exists for) — distinct name, same /16.
        let b = st
            .create_overlay("b", 43, &[], None, Some("10.244.0.0/16"))
            .unwrap();
        assert_eq!(b.subnet, "10.244.0.0/16");

        // Unsupported subnet is refused, never auto-picked behind the operator's back.
        assert!(st
            .create_overlay("c", 44, &[], None, Some("192.168.1.0/24"))
            .is_err());

        // No subnet → the auto-pick still works (single-node / throwaway overlay).
        let d = st.create_overlay("d", 45, &[], None, None).unwrap();
        assert!(d.subnet.starts_with("10.") && d.subnet.ends_with(".0.0/16"));
    }

    /// Same technique as `store.rs`'s concurrent-save-never-publishes-corrupted-JSON
    /// test: writers of DIFFERENT sizes so the interleaving is observable. Reverting
    /// `write_atomic` to `fs::write` makes this fail.
    #[test]
    fn a_network_write_never_lets_a_reader_see_a_partial_record() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        let st = NetworkStore::open(tmp).unwrap();
        st.create_overlay("ov", 42, &[], None, None).unwrap();

        std::thread::scope(|sc| {
            for i in 0..16 {
                sc.spawn(move || {
                    let st = NetworkStore::open(tmp).unwrap();
                    // Peers of growing length: the body changes size on every write.
                    let peer = format!("10.0.0.{}={}", i + 1, "k".repeat(i * 9));
                    let _ = st.add_overlay_peer("ov", &peer);
                    // Whatever the interleaving, a reader sees a COMPLETE record.
                    let n = st.get("ov").expect("partial record published by the write");
                    assert_eq!(n.driver, "overlay", "driver lost in a truncated body");
                    assert_eq!(n.vni, Some(42), "vni lost in a truncated body");
                });
            }
        });

        let n = st.get("ov").expect("the final state must be readable");
        assert_eq!(n.driver, "overlay");
        assert_eq!(n.vni, Some(42));
    }

    #[test]
    fn set_metadata_preserves_an_overlays_vni_and_peers() {
        use super::NetworkStore;
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        let store = NetworkStore::open(tmp).unwrap();
        store
            .create_overlay(
                "malha",
                42,
                &["10.0.0.7".to_string()],
                Some("10.9.0.1"),
                None,
            )
            .unwrap();
        let after = store
            .set_metadata(
                "malha",
                &[("delonix.io/stack".into(), Some("infra".into()))],
                &[],
            )
            .unwrap();
        assert_eq!(after.vni, Some(42));
        assert_eq!(after.peers, vec!["10.0.0.7".to_string()]);
        assert_eq!(after.wg_ip.as_deref(), Some("10.9.0.1"));
        assert_eq!(after.driver, super::DRIVER_OVERLAY);
        assert_eq!(after.labels.get("delonix.io/stack").unwrap(), "infra");
    }

    /// The inverse of `add_overlay_peer`, which for a long time did not exist: a
    /// peer removed from the manifest stayed in the registry and `converge` could
    /// only warn about it.
    ///
    /// Requires the three things the LINE-BY-LINE rewrite exists to guarantee — the
    /// `vni`, the `wgIp` and the labels survive the removal. Rewriting the whole
    /// file would lose them, and the symptom would be an overlay that stops knowing
    /// its own VNI after losing a peer.
    #[test]
    fn remove_overlay_peer_removes_the_peer_and_preserves_vni_wgip_and_labels() {
        use super::NetworkStore;
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        let store = NetworkStore::open(tmp).unwrap();
        store
            .create_overlay(
                "malha",
                42,
                &[
                    "10.0.0.7=chave=10.9.0.7".to_string(),
                    "10.0.0.8".to_string(),
                ],
                Some("10.9.0.1"),
                None,
            )
            .unwrap();
        store
            .set_metadata(
                "malha",
                &[("delonix.io/stack".into(), Some("infra".into()))],
                &[],
            )
            .unwrap();

        // Matches on `node_ip` ALONE — whoever removes has the address, not
        // necessarily the whole triple that was written.
        let after = store.remove_overlay_peer("malha", "10.0.0.7").unwrap();
        assert_eq!(
            after.peers,
            vec!["10.0.0.8".to_string()],
            "{:?}",
            after.peers
        );
        assert_eq!(after.vni, Some(42), "the vni must not disappear");
        assert_eq!(after.wg_ip.as_deref(), Some("10.9.0.1"));
        assert_eq!(after.driver, super::DRIVER_OVERLAY);
        assert_eq!(after.labels.get("delonix.io/stack").unwrap(), "infra");

        // Idempotent: removing what is no longer there is `Ok`, symmetric with an
        // add that replaces instead of duplicating. An error here would turn a no-op
        // into a failed apply.
        let again = store.remove_overlay_peer("malha", "10.0.0.7").unwrap();
        assert_eq!(again.peers, vec!["10.0.0.8".to_string()]);

        // And the last peer leaves the line present and empty, not absent.
        let empty = store.remove_overlay_peer("malha", "10.0.0.8").unwrap();
        assert!(empty.peers.is_empty(), "{:?}", empty.peers);
        assert_eq!(empty.vni, Some(42));

        // Not an overlay → refuse, like the add.
        store.create("simples").unwrap();
        assert!(store.remove_overlay_peer("simples", "10.0.0.7").is_err());
    }

    /// A literal newline in a value would split the record in two and the second
    /// half would read back as a key of its own. Refuse, rather than write a
    /// record that means something different from what was asked. (Compact JSON
    /// is safe — `serde_json` escapes newlines as two characters.)
    #[test]
    fn set_metadata_refuses_a_value_with_a_newline() {
        use super::NetworkStore;
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        let store = NetworkStore::open(tmp).unwrap();
        store.create("interna").unwrap();
        assert!(store
            .set_metadata(
                "interna",
                &[("k".into(), Some("linha1\nbase=7".into()))],
                &[]
            )
            .is_err());
        // The refusal is total: nothing was written.
        assert!(store.get("interna").unwrap().labels.is_empty());
        // The default bridge has no record on disk — stamping it would make a
        // stack believe it owns something it cannot own.
        assert!(store.set_metadata("bridge", &[], &[]).is_err());
    }

    /// The Docker `[hostIp:]hostPort:contPort` form: the address is what lets a
    /// published port answer anything other than the host's own loopback. Before this,
    /// the ONLY way to widen the bind was the undocumented `DELONIX_PUBLISH_ADDR`, and a
    /// spec carrying an address was rejected outright as an "invalid port".
    #[test]
    fn parse_publish_addr_reads_the_docker_host_ip_form() {
        use super::parse_publish_addr;
        assert_eq!(
            parse_publish_addr("0.0.0.0:8080:80").unwrap(),
            (
                Some("0.0.0.0".into()),
                "8080".into(),
                "80".into(),
                "tcp".into()
            )
        );
        assert_eq!(
            parse_publish_addr("192.168.1.10:8080:80/udp").unwrap(),
            (
                Some("192.168.1.10".into()),
                "8080".into(),
                "80".into(),
                "udp".into()
            )
        );
        // No address = None (the caller falls back to DELONIX_PUBLISH_ADDR/127.0.0.1),
        // and the pre-existing forms keep parsing exactly as they did.
        assert_eq!(
            parse_publish_addr("8080:80").unwrap(),
            (None, "8080".into(), "80".into(), "tcp".into())
        );
        assert_eq!(
            parse_publish_addr("80").unwrap(),
            (None, "80".into(), "80".into(), "tcp".into())
        );
        assert_eq!(
            super::parse_publish("8080:80/udp").unwrap(),
            ("8080".into(), "80".into(), "udp".into())
        );
        // A non-IPv4 head is REJECTED, never silently dropped — the compose bug of
        // discarding `127.0.0.1:9000:80` and publishing on every interface instead was
        // exactly this failure mode.
        assert!(parse_publish_addr("localhost:8080:80").is_err());
        assert!(parse_publish_addr("999.0.0.1:8080:80").is_err());
        assert!(parse_publish_addr("::1:8080:80").is_err());
    }

    /// Ranges expand at the boundary into one spec per port, so nothing downstream has
    /// to learn about ranges. The mismatched-width case is the one that matters: it
    /// must be REFUSED, never silently truncated to the shorter side (which would
    /// publish some ports and quietly skip others).
    #[test]
    fn expand_publish_range_expands_and_refuses_different_widths() {
        use super::expand_publish_range;
        assert_eq!(
            expand_publish_range("8000-8002:9000-9002").unwrap(),
            vec!["8000:9000", "8001:9001", "8002:9002"]
        );
        // Protocol and host address survive the expansion.
        assert_eq!(
            expand_publish_range("0.0.0.0:8000-8001:80-81/udp").unwrap(),
            vec!["0.0.0.0:8000:80/udp", "0.0.0.0:8001:81/udp"]
        );
        // No range = untouched, so callers can pipe every spec through this.
        assert_eq!(expand_publish_range("8080:80").unwrap(), vec!["8080:80"]);
        // Different widths, a one-sided range, and an inverted range are all refused.
        for bad in ["8000-8010:9000-9002", "8000-8002:80", "8002-8000:9002-9000"] {
            assert!(
                expand_publish_range(bad).is_err(),
                "{bad} should be refused"
            );
        }
        // Out of range must not wrap around into a valid-looking port.
        assert!(expand_publish_range("65534-65536:1-3").is_err());
    }

    /// A range that reaches `parse_publish_addr` unexpanded has to say so — the generic
    /// "invalid port" left the user unable to tell a typo from an unsupported shape.
    #[test]
    fn parse_publish_addr_names_the_range_instead_of_invalid_port() {
        let err = super::parse_publish_addr("8000-8010:80")
            .unwrap_err()
            .to_string();
        assert!(err.to_lowercase().contains("range"), "{err}");
        // Port 0 is not a port, and used to pass the digits-only check.
        assert!(super::parse_publish_addr("0:80").is_err());
        assert!(super::parse_publish_addr("70000:80").is_err());
    }

    /// The bind address is decided in ONE place, with the spec winning over the env var
    /// and `127.0.0.1` as the floor — the two publish datapaths (per-container slirp and
    /// the single ingress slirp) must never diverge on it.
    #[test]
    fn publish_bind_addr_precedence() {
        use super::publish_bind_addr;
        assert_eq!(publish_bind_addr(Some("0.0.0.0")), "0.0.0.0");
        // Without a spec address and without the env var set, the safe default holds.
        if std::env::var_os("DELONIX_PUBLISH_ADDR").is_none() {
            assert_eq!(publish_bind_addr(None), "127.0.0.1");
        }
    }

    /// The permission probe answers about PERMISSION only: an unprivileged port is
    /// always bindable, and a port already TAKEN must still come back `true` — a busy
    /// port has its own diagnosis (which names the owner) and this check must not
    /// shadow it with a "needs privilege" that would be plain wrong.
    #[test]
    fn can_bind_host_port_separates_privilege_from_a_busy_port() {
        use super::{can_bind_host_port, Proto};
        use std::net::TcpListener;
        let held = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let busy = held.local_addr().unwrap().port();
        assert!(can_bind_host_port("127.0.0.1", busy, Proto::Tcp));
        // Unprivileged and free.
        drop(held);
        assert!(can_bind_host_port("127.0.0.1", busy, Proto::Tcp));
        // A privileged port is only refused when we really lack the privilege — as
        // root (or with the sysctl lowered) the answer legitimately flips, so the
        // assertion is conditioned on what the kernel actually allows here.
        // SAFETY: `geteuid` takes no arguments and has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        let low = std::fs::read_to_string("/proc/sys/net/ipv4/ip_unprivileged_port_start")
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok())
            .unwrap_or(1024);
        if !root && low > 80 {
            assert!(!can_bind_host_port("127.0.0.1", 80, Proto::Tcp));
            assert!(!can_bind_host_port("127.0.0.1", 80, Proto::Udp));
        }
    }

    /// REGRESSION: this is the diagnosis the comment above promises exists —
    /// `can_bind_host_port` answers `true` for a busy port ON PURPOSE, and
    /// `host_port_busy` is the check that has to catch it instead. Before this
    /// function existed, a host port held by a process the engine doesn't track
    /// (not in `port_owner`'s store) passed every preflight silently and only
    /// blew up deep inside the slirp handshake.
    #[test]
    fn host_port_busy_flags_eaddrinuse_only() {
        use super::{host_port_busy, Proto};
        use std::net::TcpListener;
        let held = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let busy = held.local_addr().unwrap().port();
        assert!(host_port_busy("127.0.0.1", busy, Proto::Tcp));
        drop(held);
        // Once released, an EPHEMERAL port can be taken by any other test running in
        // parallel before this line reads it — measured, 1 run in 12 of the
        // workspace battery. «Freed means not busy» is what this checks, so it is
        // asked of a few released ports: a busy answer on all of them would be the
        // function, not a neighbour.
        let freed_reads_free = (0..5).any(|_| {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
            let port = l.local_addr().unwrap().port();
            drop(l);
            !host_port_busy("127.0.0.1", port, Proto::Tcp)
        });
        assert!(freed_reads_free, "a released port kept reading busy");
    }

    /// A UDP publish has to be probed against UDP. Both checks used to open a
    /// `TcpListener` whatever the spec said, so a host port whose UDP side was
    /// taken read as FREE and the conflict only surfaced inside the slirp, as
    /// opaque `add_hostfwd` JSON. The two transports are independent bindings:
    /// the same number is busy on one and free on the other at the same time,
    /// and that is what this asserts.
    #[test]
    fn the_busy_probe_answers_per_transport() {
        use super::{host_port_busy, Proto};
        use std::net::UdpSocket;
        let held = UdpSocket::bind("127.0.0.1:0").expect("bind an ephemeral udp port");
        let busy = held.local_addr().unwrap().port();
        // The UDP side is held by us, so UDP is busy...
        assert!(
            host_port_busy("127.0.0.1", busy, Proto::Udp),
            "a held udp port must read busy"
        );
        // ...and asking about TCP on the SAME number answers about TCP. It is
        // free unless a neighbour happens to hold it, so a busy answer here is
        // not the function's fault — asked of a few numbers, as the sibling
        // test does, so the assertion is about the function and not a race.
        let tcp_side_is_independent = (0..5).any(|_| {
            let u = UdpSocket::bind("127.0.0.1:0").expect("bind an ephemeral udp port");
            let port = u.local_addr().unwrap().port();
            host_port_busy("127.0.0.1", port, Proto::Udp)
                && !host_port_busy("127.0.0.1", port, Proto::Tcp)
        });
        assert!(
            tcp_side_is_independent,
            "udp busy never coincided with tcp free"
        );
    }

    /// `sctp` (which the CRI can emit) and a typo are REFUSED here, never probed
    /// as TCP — the whole point of the enum. See [`super::Proto`].
    #[test]
    fn an_unknown_transport_is_refused_not_assumed_tcp() {
        use super::Proto;
        assert_eq!(Proto::parse("tcp").unwrap(), Proto::Tcp);
        assert_eq!(Proto::parse("udp").unwrap(), Proto::Udp);
        for bad in ["sctp", "TCP", "", "tcp6"] {
            assert!(Proto::parse(bad).is_err(), "{bad} should be refused");
        }
    }

    /// The bind address becomes part of the stored spec, so it survives a
    /// `start`. Before this the record kept the spec as typed and the address was
    /// re-resolved from the environment on every publish — see
    /// [`super::normalize_publish_spec`] for the two measured directions.
    #[test]
    fn the_normalized_spec_carries_the_resolved_bind_address() {
        use super::normalize_publish_spec as norm;
        // An address in the spec always wins, and is kept verbatim.
        assert_eq!(norm("0.0.0.0:8080:80").unwrap(), "0.0.0.0:8080:80/tcp");
        assert_eq!(
            norm("192.168.1.10:5070:5070/udp").unwrap(),
            "192.168.1.10:5070:5070/udp"
        );
        // Idempotent: the `--net <network>` re-exec normalizes a second time, and
        // so does any record written by an earlier call.
        let once = norm("0.0.0.0:8080:80/tcp").unwrap();
        assert_eq!(norm(&once).unwrap(), once);
        // Without an address, and without the env var, the safe default is what
        // gets WRITTEN DOWN — which is the whole fix: `8080:80` no longer means
        // "whatever the environment says at start time".
        if std::env::var_os("DELONIX_PUBLISH_ADDR").is_none() {
            assert_eq!(norm("8080:80").unwrap(), "127.0.0.1:8080:80/tcp");
            // A bare port is host and container alike (the `publish web 8443`
            // form the help documents), and it, too, gets its address written.
            assert_eq!(norm("8443").unwrap(), "127.0.0.1:8443:8443/tcp");
        }
        // A spec the parser refuses is still refused — normalizing is not a
        // place to become lenient.
        assert!(norm("localhost:8080:80").is_err());
        assert!(norm("0:80").is_err());
        assert!(norm("8000-8010:80").is_err());
    }

    /// Best-effort resolution: while WE hold the port ourselves (this test
    /// process), the owner lookup has to find something — it reads the CALLER's
    /// own netns, and the listener above lives right here.
    #[test]
    fn host_port_owner_process_resolves_the_holder() {
        use super::host_port_owner_process;
        use std::net::TcpListener;
        let held = TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let busy = held.local_addr().unwrap().port();
        let who = host_port_owner_process(busy);
        assert!(
            who.as_deref().is_some_and(|s| !s.is_empty()),
            "expected a process name for a port this very test process holds, got {who:?}"
        );
    }

    /// REGRESSION: the prefix of ANY network name has to fall within the ingress
    /// workload space. It was `100 + (fnv32 % 140)` and the ingress only accepts
    /// from 200 up — 71% of the names generated a network where publishing ports
    /// failed ("IP ... outside the ingress space"). A test over real and random
    /// names catches the divergence as soon as it comes back.
    #[test]
    fn a_networks_prefix_always_lands_in_the_ingress_space() {
        use delonix_compute::workload_net::is_workload_ipv4;
        let mut names: Vec<String> = vec![
            "kind".into(),
            "dlx-delonix".into(),
            "dlx-delonix-01".into(),
            "backend".into(),
            "lab-net".into(),
            "a".into(),
            "".into(),
            "a-really-very-long-network-name-indeed".into(),
        ];
        // Serious coverage: 500 generated names, not just the ones I remembered.
        names.extend((0..500).map(|i| format!("net-{i}")));
        for n in &names {
            let base = Network::base_for(n);
            let ip: std::net::Ipv4Addr = format!("10.{base}.1.2").parse().unwrap();
            assert!(
                is_workload_ipv4(ip),
                "network '{n}' landed on 10.{base}.x — outside the ingress space; `-p` would fail there"
            );
        }
    }

    use super::*;

    #[test]
    fn overlay_peer_parse() {
        // flat VXLAN (only node_ip)
        assert_eq!(parse_overlay_peer("10.0.0.2"), ("10.0.0.2".into(), None));
        // encrypted: node_ip=pubkey=wg_ip
        let (ip, wg) = parse_overlay_peer("10.0.0.2=AbCdEf0123/+key=10.250.0.2");
        assert_eq!(ip, "10.0.0.2");
        assert_eq!(wg, Some(("AbCdEf0123/+key".into(), "10.250.0.2".into())));
        // REGRESSION: a REAL WireGuard pubkey (base64 44c) ENDS in `=` (padding) —
        // the delimiter collides. The parser has to preserve the padding and a clean wg_ip.
        let real = "VpKM6MYFVDIvcMBxnkBkf7/clXq+itJlPaW71o2iK24=";
        let (ip2, wg2) = parse_overlay_peer(&format!("127.0.0.1={real}=10.250.0.1"));
        assert_eq!(ip2, "127.0.0.1");
        assert_eq!(wg2, Some((real.to_string(), "10.250.0.1".into())));
        // malformed → treats as flat (no wg)
        assert_eq!(parse_overlay_peer("10.0.0.2=").0, "10.0.0.2");
        assert!(parse_overlay_peer("10.0.0.2=").1.is_none());
    }

    #[test]
    fn overlay_add_peer_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let store = NetworkStore::open(dir).unwrap();
        store
            .create_overlay("ov", 7, &[], Some("10.250.0.1"), None)
            .unwrap();
        // learns a peer
        let n = store
            .add_overlay_peer("ov", "10.0.0.2=PUB2=10.250.0.2")
            .unwrap();
        assert_eq!(n.peers, vec!["10.0.0.2=PUB2=10.250.0.2"]);
        assert_eq!(n.wg_ip.as_deref(), Some("10.250.0.1")); // preserves wgip
                                                            // rotation: same node_ip, new key → REPLACES (doesn't duplicate)
        let n2 = store
            .add_overlay_peer("ov", "10.0.0.2=PUBNEW=10.250.0.2")
            .unwrap();
        assert_eq!(n2.peers, vec!["10.0.0.2=PUBNEW=10.250.0.2"]);
        // 2nd distinct peer → adds
        let n3 = store
            .add_overlay_peer("ov", "10.0.0.3=PUB3=10.250.0.3")
            .unwrap();
        assert_eq!(n3.peers.len(), 2);
    }

    #[test]
    fn overlay_wgip_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let store = NetworkStore::open(dir).unwrap();
        let peers = vec!["10.0.0.2=PUB2=10.250.0.2".to_string()];
        let n = store
            .create_overlay("ov", 42, &peers, Some("10.250.0.1"), None)
            .unwrap();
        assert_eq!(n.wg_ip.as_deref(), Some("10.250.0.1"));
        // reloads from disk → wg_ip persists
        let n2 = store.get("ov").unwrap();
        assert_eq!(n2.wg_ip.as_deref(), Some("10.250.0.1"));
        assert_eq!(n2.peers, peers);
    }

    #[test]
    fn ip_is_deterministic_and_avoids_reserved() {
        // fixed prefix (the default is auto-detected/persisted at runtime). The
        // DERIVED IP (pure hash) is stable and avoids reserved ones — it's just the
        // starting point; real uniqueness comes from the lease + probing (see `ipam`).
        let ip = derive_ip_in("10.88", "0000000a00000000");
        assert!(ip.starts_with("10.88."));
        // ids that share the first 8 hex DERIVE the same IP — this was the root of the
        // collision. It's `ipam::allocate` that separates them (tested in `ipam::tests`).
        assert_eq!(
            derive_ip_in("10.88", "deadbeef1234"),
            derive_ip_in("10.88", "deadbeef9999")
        );
        // the last octet is never 0/1/255
        for id in ["00000000", "00000001", "000000ff"] {
            let last: u8 = derive_ip_in("10.88", id)
                .rsplit('.')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(last >= 2 && last != 255, "id {id} -> {last}");
        }
    }

    #[test]
    fn valid_ip_in_subnet_accepts_and_rejects() {
        // within the subnet, usable unicast
        assert!(valid_ip_in_subnet("10.88", "10.88.0.77"));
        assert!(valid_ip_in_subnet("10.88", "10.88.255.254"));
        assert!(valid_ip_in_subnet("10.204", "10.204.19.189"));
        // outside the subnet (wrong prefix)
        assert!(!valid_ip_in_subnet("10.88", "10.9.0.5"));
        assert!(!valid_ip_in_subnet("10.88", "192.168.0.5"));
        // reserved: network, gateway, broadcast
        assert!(!valid_ip_in_subnet("10.88", "10.88.0.0"));
        assert!(!valid_ip_in_subnet("10.88", "10.88.0.1"));
        assert!(!valid_ip_in_subnet("10.88", "10.88.255.255"));
        // malformed
        assert!(!valid_ip_in_subnet("10.88", "10.88.0"));
        assert!(!valid_ip_in_subnet("10.88", "10.88.0.300"));
        assert!(!valid_ip_in_subnet("10.88", "10.88.0.x"));
    }

    #[test]
    fn default_base_avoids_docker_and_podman() {
        // the default base can never be 88 (Podman) nor land in 172/16 (Docker
        // is not 10.x). pick_free_base always picks outside the used octets.
        let used = used_10_octets();
        assert!(
            used.contains(&88),
            "Podman (10.88) has to be marked as used"
        );
        assert!(used.contains(&90), "VIPs (10.90) reserved");
        let base = pick_free_base();
        assert!(
            !used.contains(&base),
            "the chosen base ({base}) collides with something already in use"
        );
        assert!(base != 88 && base != 90);
    }

    /// The two stores that name the same bridge MUST agree, in both directions.
    ///
    /// Regression for a measured bug: `network ls`/`inspect` printed
    /// `dlxne9623e` for `lab-net` while the device the holder had actually
    /// created — and that the `NetDef`, `resolve_net`, `vm bridge` and the
    /// egress view all use — was `dlxn0536623e`. Two independent formulas for
    /// the same thing, so the column an operator reads to go and debug the
    /// device sent them to a device that is not there.
    ///
    /// The literal is the ground truth captured on a live host (kaeso-sys-01,
    /// network `lab-net`, `ip -br link show` inside the holder netns), NOT a
    /// value computed from the code under test. Without it this test would be
    /// tautological the moment both sides call the same helper: it is what
    /// makes a change to the shared formula itself fail here, rather than
    /// silently renaming every bridge in the fleet.
    #[test]
    fn the_bridge_name_is_the_same_in_both_stores() {
        // The measured device name, byte for byte.
        assert_eq!(bridge_name("lab-net"), "dlxn0536623e");

        for name in [
            "lab-net",
            "frontend",
            "a",
            "kaeso-net",
            "with-hyphen_and_under",
        ] {
            let expected = bridge_name(name);
            // Physical-plane direction: the `NetDef` that gets serialized to
            // disk and whose `bridge` the holder creates the link with. Asserted
            // through the real constructor, not through `bridge_name` again —
            // otherwise this side of the comparison proves nothing.
            assert_eq!(
                infra::NetDef::new(name, "10.201").bridge,
                expected,
                "network '{name}': the physical plane disagrees with the store"
            );
            // `NetworkStore` direction: the declarative record REPORTS the name.
            // Swept across the whole base space because the old formula folded
            // the base into the name — a single base would have hidden it.
            for base in 100..=239u8 {
                assert_eq!(
                    Network::user_with_base(name, base).bridge,
                    expected,
                    "network '{name}' (base {base}): the store disagrees with the physical plane"
                );
            }
            // An overlay is realized physically too, and inherits the same name.
            assert_eq!(
                Network::overlay_with_base(name, 201, 42, vec![], None).bridge,
                expected
            );
            // IFNAMSIZ, the reason the name is a hash and not the network's own.
            assert!(expected.starts_with("dlxn") && expected.len() <= 15);
        }

        // The default network is not hashed — the two stores name it with their
        // own constant, and those must not drift apart either.
        //
        // Under a root of its own: `default_bridge` resolves the octet from
        // `DELONIX_ROOT`, and reading another test's root is how this suite came
        // to re-create a temp dir its owner had already removed
        // (`crate::testenv::TempRoot`).
        let root = crate::testenv::TempRoot::new();
        assert_eq!(Network::default_bridge().bridge, infra::INFRA_BRIDGE);
        root.close();
    }

    #[test]
    fn user_network_is_isolated_subnet() {
        // `alloc_ip_in` consults the IPAM registry under the ambient root.
        let root = crate::testenv::TempRoot::new();
        let base = Network::base_for("frontend");
        assert!((100..=239).contains(&base), "base {base} fora do intervalo");
        let n = Network::user_with_base("frontend", base);
        assert_eq!(n.subnet, format!("10.{base}.0.0/16"));
        assert_eq!(n.gateway, format!("10.{base}.0.1"));
        assert!(n.bridge.starts_with("dlxn") && n.bridge.len() <= 15);
        // outside the default subnet (88) and the VIPs (90).
        assert_ne!(base, 88);
        assert_ne!(base, 90);
        // a container IP lands in the network's subnet.
        assert!(alloc_ip_in(&n.prefix, "deadbeef").starts_with(&format!("10.{base}.")));
        root.close();
    }

    #[test]
    fn net_rate_spec_parsing() {
        // throughputs: decimal suffixes (k/m/g), with or without `bit`/`bps`.
        assert_eq!(parse_rate_bits("1000000").unwrap(), 1_000_000);
        assert_eq!(parse_rate_bits("10mbit").unwrap(), 10_000_000);
        assert_eq!(parse_rate_bits("512k").unwrap(), 512_000);
        assert_eq!(parse_rate_bits("1G").unwrap(), 1_000_000_000);
        assert_eq!(parse_rate_bits("100mbps").unwrap(), 100_000_000);
        // invalid / non-positive.
        assert!(parse_rate_bits("").is_err());
        assert!(parse_rate_bits("abc").is_err());
        assert!(parse_rate_bits("0").is_err());
        assert!(parse_rate_bits("-5m").is_err());

        // burst: binary suffixes (k=1024), optional trailing `b`.
        assert_eq!(parse_size_bytes("4096"), Some(4096));
        assert_eq!(parse_size_bytes("256k"), Some(256 * 1024));
        assert_eq!(parse_size_bytes("1mb"), Some(1024 * 1024));
        assert_eq!(parse_size_bytes("xyz"), None);

        // default burst = ~100 ms of throughput, with a floor of 16 KiB.
        let r = parse_net_rate("10mbit", None).unwrap();
        assert_eq!(r.rate_bit, 10_000_000);
        assert_eq!(r.burst_bytes, 10_000_000 / 8 / 10); // 125_000 bytes
        let small = parse_net_rate("100k", None).unwrap();
        assert_eq!(small.burst_bytes, 16 * 1024); // floor applied

        // an explicit burst is respected; the `tc` format is as expected.
        let r = parse_net_rate("1mbit", Some("32k")).unwrap();
        assert_eq!(
            r,
            NetRate {
                rate_bit: 1_000_000,
                burst_bytes: 32 * 1024
            }
        );
        // The `tc` rendering used to be asserted here, on `NetRate::tc_rate`/
        // `tc_burst`. Those went with `Net`: this crate hands the holder the raw
        // numbers (`netrate <vh> <rate_bit> <burst_bytes>`) and the `tc` argv is
        // built THERE, in `infra::do_netrate`. Keeping an assertion here would
        // have been testing a formatter no caller reaches.
        assert!(parse_net_rate("1mbit", Some("0")).is_err());
        assert!(parse_net_rate("1mbit", Some("bad")).is_err());
    }

    /// `as u64` on an `f64` SATURATES in Rust, so a value that does not fit
    /// silently became `u64::MAX` — shaping the operator never asked for,
    /// reported as applied. The same guard exists in
    /// `delonix-volume::parse_size_bytes`; it was written there and never
    /// carried over here. A value out of range is an input error, never a clamp.
    #[test]
    fn a_value_out_of_range_is_refused_instead_of_saturating() {
        assert!(parse_rate_bits("99999999999g").is_err());
        assert!(parse_rate_bits("1e400").is_err());
        // The largest sane values still parse — no over-eager rejection.
        assert_eq!(parse_rate_bits("100g").unwrap(), 100_000_000_000);

        assert_eq!(parse_size_bytes("99999999999t"), None);
        assert_eq!(parse_size_bytes("1024t"), Some(1024 * 1024u64.pow(4)));
    }

    #[test]
    fn network_store_create_get_list_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path();
        let s = NetworkStore::open(tmp).unwrap();
        assert!(s.get("bridge").unwrap().name == DEFAULT_NET);
        assert!(s.get("nope").is_err());
        let a = s.create("alpha").unwrap();
        let b = s.create("beta").unwrap();
        assert_ne!(
            a.subnet, b.subnet,
            "distinct networks have distinct subnets"
        );
        assert_eq!(s.list().unwrap().len(), 2);
        assert!(s.create("alpha").is_err(), "a duplicate must fail");
        assert!(s.create("bridge").is_err(), "a reserved name must fail");
        s.remove("alpha").unwrap();
        assert_eq!(s.list().unwrap().len(), 1);
    }

    /// REGRESSION: a store opened at a root persists the default network's
    /// octet INSIDE that root — never in the one the environment names.
    ///
    /// `get("bridge")` used to resolve that cache from `DELONIX_ROOT` while the
    /// store itself lived at the root it was opened with. The two are the same
    /// path on a node, which is why nothing showed. In this suite they are not:
    /// the store wrote into ANOTHER test's temp dir and its `create_dir_all`
    /// RE-CREATED that directory after its owner had removed it, leaving a stray
    /// `.tmpXXXXXX` in `TMPDIR` (`scripts/tmp_roots_gate.py`; measured
    /// 2026-10-07 as 3, 0 and 1 entries over three runs of
    /// `cargo test -p delonix-sdn`).
    #[test]
    fn the_store_persists_its_octet_inside_its_own_root() {
        let mut ambient = crate::testenv::TempRoot::new();
        // Otherwise the octet comes from the variable and nothing is written.
        ambient.env().unset("DELONIX_SUBNET_BASE");
        let own = tempfile::tempdir().unwrap();

        let def = NetworkStore::open(own.path())
            .unwrap()
            .get("bridge")
            .unwrap();

        let cache = own.path().join("net").join("default-base");
        let octet = std::fs::read_to_string(&cache)
            .unwrap_or_else(|e| panic!("{} not written: {e}", cache.display()));
        assert_eq!(def.prefix, format!("10.{}", octet.trim()));
        assert!(
            !ambient.path().join("net").exists(),
            "the store wrote into the root the environment names, not its own"
        );

        own.close().expect("own root removed");
        ambient.close();
    }

    #[test]
    fn base_from_subnet_accepts_the_supported_form() {
        assert_eq!(
            NetworkStore::base_from_subnet("10.200.0.0/16").unwrap(),
            200
        );
        assert_eq!(
            NetworkStore::base_from_subnet("10.254.0.0/16").unwrap(),
            254
        );
    }

    #[test]
    fn base_from_subnet_refuses_and_says_what_is_supported() {
        // Each of these used to be ACCEPTED and silently dropped, which is the
        // whole reason this function exists. The message has to name the shape
        // that works, or the refusal is just a different way of being useless.
        for bad in [
            "172.20.0.0/16", // outside the workload space
            "10.50.0.0/16",  // right shape, wrong range
            "10.200.0.0/24", // only /16
            "10.200.0.0",    // no prefix length
            "10.200.1.0/16", // /16 that does not end in .0.0
            "banana",
        ] {
            let e = NetworkStore::base_from_subnet(bad)
                .expect_err("should refuse {bad}")
                .to_string();
            assert!(
                e.contains("10.<200-254>.0.0/16"),
                "the refusal of {bad} has to say what is supported: {e}"
            );
        }
    }

    #[test]
    fn create_with_base_is_idempotent_but_does_not_renumber() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let store = NetworkStore::open(dir).unwrap();

        let a = store.create_with_base("vpc", 210).unwrap();
        assert_eq!(a.subnet, "10.210.0.0/16");
        // Same subnet again: a no-op, so re-applying an unchanged manifest works.
        assert_eq!(store.create_with_base("vpc", 210).unwrap().subnet, a.subnet);
        // A DIFFERENT one must fail loudly: returning the old network as if the
        // request had been honoured is exactly the silence being removed here.
        let e = store.create_with_base("vpc", 211).unwrap_err().to_string();
        assert!(e.contains("cannot be changed in place"), "{e}");

        // And two networks may not share a /16 — their IPAM ranges would collide.
        let e = store
            .create_with_base("other", 210)
            .unwrap_err()
            .to_string();
        assert!(e.contains("already used by network 'vpc'"), "{e}");
    }

    #[test]
    fn create_with_base_refuses_outside_the_workload_space() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let store = NetworkStore::open(dir).unwrap();
        // 50 is a valid octet but not a valid WORKLOAD one; the old guard was
        // `1..=254`, which let a network be created where nothing else looks.
        assert!(store.create_with_base("x", 50).is_err());
        // 200 is inside the workload space but it IS the default ingress
        // network: this line used to assert `is_ok()` here, which is the defect
        // (a user network sharing the ingress's addresses) written as a test.
        assert!(store.create_with_base("x", 200).is_err());
        assert!(store.create_with_base("x", 201).is_ok());
    }
}

/// What a detached helper inherits, and what a refused publish does next.
#[cfg(test)]
mod tests_detached_helper {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;

    fn plain_pipe() -> (i32, i32) {
        let mut fds = [0i32; 2];
        // SAFETY: pipe() fills 2 fds. Deliberately NOT close-on-exec: this is
        // the kind of pipe a container start holds.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    /// **The helper holds none of its caller's descriptors.** The caller's pipe
    /// reaches EOF the moment the caller closes its own end, with the helper
    /// still running — which is what the log shim and the handshake of a
    /// detached start wait for. `sleep` stands in for `slirp4netns`: what is
    /// inherited is decided before the `exec`, whatever the program.
    #[test]
    fn a_detached_helper_does_not_hold_its_callers_pipe() {
        let (rd, wr) = plain_pipe();
        let (keep_rd, keep_wr) = plain_pipe();
        let mut child =
            spawn_holding_only(Command::new("sleep").arg("30"), keep_wr).expect("spawn sleep");
        // SAFETY: our own ends, closed once.
        unsafe {
            libc::close(wr);
            libc::close(keep_wr);
        }
        // EOF on a pipe is «readable»: with a writer left it would time out.
        let caller_pipe_closed = infra::wait_readable(rd, 3000);
        // The ONE descriptor it was told to keep is still held by it.
        let kept_is_held = !infra::wait_readable(keep_rd, 300);
        let fds: Vec<String> = std::fs::read_dir(format!("/proc/{}/fd", child.id()))
            .map(|d| {
                d.flatten()
                    .filter_map(|e| std::fs::read_link(e.path()).ok())
                    .map(|l| l.to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        let _ = child.kill();
        let _ = child.wait();
        // SAFETY: our own ends, closed once.
        unsafe {
            libc::close(rd);
            libc::close(keep_rd);
        }
        assert!(
            caller_pipe_closed,
            "the helper kept the caller's pipe open; its descriptors: {fds:?}"
        );
        assert!(kept_is_held, "the descriptor it was given must survive");
        assert_eq!(
            fds.iter().filter(|l| l.starts_with("pipe:")).count(),
            1,
            "exactly the kept pipe: {fds:?}"
        );
    }

    /// **A long-lived child with nothing to keep gets nothing**, and a later
    /// `pre_exec` can still hand it a descriptor — the order the netns pin
    /// depends on for its sync pipes.
    #[test]
    fn a_long_lived_child_leaves_its_callers_descriptors_behind() {
        use std::os::unix::process::CommandExt;
        let (rd, wr) = plain_pipe();
        let (given_rd, given_wr) = plain_pipe();
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdin(Stdio::null()).stdout(Stdio::null());
        leave_callers_descriptors(&mut cmd);
        // SAFETY: runs in the forked child before `exec`; one `fcntl`.
        unsafe {
            cmd.pre_exec(move || {
                libc::fcntl(given_wr, libc::F_SETFD, 0);
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("spawn sleep");
        // SAFETY: our own ends, closed once.
        unsafe {
            libc::close(wr);
            libc::close(given_wr);
        }
        let callers_pipe_closed = infra::wait_readable(rd, 3000);
        let given_is_held = !infra::wait_readable(given_rd, 300);
        let _ = child.kill();
        let _ = child.wait();
        // SAFETY: our own ends, closed once.
        unsafe {
            libc::close(rd);
            libc::close(given_rd);
        }
        assert!(callers_pipe_closed, "the child kept its caller's pipe open");
        assert!(
            given_is_held,
            "a later pre_exec must still hand a descriptor over"
        );
    }

    /// **A signal to the caller's process group does not reach it** (#1780):
    /// Ctrl-C on the command that started the network used to kill the pin.
    #[test]
    fn a_process_that_outlives_its_caller_is_not_in_the_callers_group() {
        let (rd, wr) = plain_pipe();
        let mut slirp = spawn_holding_only(Command::new("sleep").arg("30"), wr).expect("spawn");
        let mut pin = in_own_session(Command::new("sleep").arg("30").stdin(Stdio::null()))
            .spawn()
            .expect("spawn");
        // SAFETY: `getpgid` on our own live children, and our own pipe ends.
        let groups = unsafe {
            libc::close(rd);
            libc::close(wr);
            [slirp.id(), pin.id()].map(|p| (p as i32, libc::getpgid(p as i32)))
        };
        for c in [&mut slirp, &mut pin] {
            let _ = c.kill();
            let _ = c.wait();
        }
        for (pid, group) in groups {
            assert_eq!(group, pid, "the child must lead a group of its own");
        }
    }

    /// A program that cannot be executed is still an error — the descriptors
    /// are marked, not closed, so `Command`'s own error pipe keeps working.
    #[test]
    fn a_helper_that_cannot_be_executed_is_an_error() {
        let (rd, wr) = plain_pipe();
        let r = spawn_holding_only(&mut Command::new("/nonexistent/slirp4netns"), wr);
        // SAFETY: our own ends, closed once.
        unsafe {
            libc::close(rd);
            libc::close(wr);
        }
        assert!(r.is_err(), "a missing binary must not look like a start");
    }

    fn refused() -> Error {
        Error::Command {
            context: "add_hostfwd",
            message: "slirp_add_hostfwd failed".into(),
        }
    }

    /// A refused publish is retried once the orphans are gone, and only then.
    #[test]
    fn a_refused_publish_is_retried_only_after_something_was_cleared() {
        let pause = Duration::from_millis(1);
        // Nothing in the way was ours: one attempt, the first error.
        let calls = Cell::new(0);
        let r: Result<()> = retry_after(
            || {
                calls.set(calls.get() + 1);
                Err(refused())
            },
            || 0,
            5,
            pause,
        );
        assert!(r.is_err());
        assert_eq!(calls.get(), 1, "no orphan reaped, no retry");

        // An orphan was reaped and lets go on the third look.
        let calls = Cell::new(0);
        let r = retry_after(
            || {
                calls.set(calls.get() + 1);
                if calls.get() < 3 {
                    Err(refused())
                } else {
                    Ok(calls.get())
                }
            },
            || 1,
            5,
            pause,
        );
        assert_eq!(r.ok(), Some(3));

        // Reaped, and the port is still refused: bounded, with the first error.
        let calls = Cell::new(0);
        let r: Result<()> = retry_after(
            || {
                calls.set(calls.get() + 1);
                Err(Error::Command {
                    context: "add_hostfwd",
                    message: format!("attempt {}", calls.get()),
                })
            },
            || 1,
            5,
            pause,
        );
        assert_eq!(calls.get(), 6, "the first attempt and 5 retries");
        assert!(r.unwrap_err().to_string().contains("attempt 1"));

        // A publish that works is not touched.
        let cleared = Cell::new(false);
        let r = retry_after(
            || Ok(7),
            || {
                cleared.set(true);
                1
            },
            5,
            pause,
        );
        assert_eq!(r.ok(), Some(7));
        assert!(!cleared.get(), "nothing is swept when nothing failed");
    }
}

#[cfg(test)]
mod tests_publish_queue {
    use super::listen_queue::tests::{queue_len, short_listener, v4};
    use std::io::{Read, Write};

    /// The publish itself raises the queue: a stand-in api-socket that opens the
    /// port as `libslirp` does, with a queue of one.
    #[test]
    fn a_published_tcp_port_does_not_keep_slirps_queue_of_one() {
        let dir = tempfile::tempdir_in("/tmp").expect("tempdir");
        let sock = dir.path().join("api.sock");
        let api = std::os::unix::net::UnixListener::bind(&sock).expect("bind");
        let port = short_listener(std::net::SocketAddrV4::new([127, 0, 0, 1].into(), 0));
        let slirp = std::thread::spawn(move || {
            let (mut c, _) = api.accept().expect("accept");
            let mut request = [0u8; 1024];
            let _ = c.read(&mut request).expect("request");
            c.write_all(br#"{"return":{"id":1}}"#).expect("reply");
        });
        let number = v4(&port).port().to_string();
        super::slirp_add_hostfwd(&sock, &number, "80", "tcp", Some("127.0.0.1")).expect("publish");
        slirp.join().expect("the stand-in slirp");
        assert!(queue_len(&port) > 1, "still {}", queue_len(&port));
    }
}

/// Regression of the `/16` allocation in `NetworkStore` — the path that
/// `delonix network create` actually walks.
///
/// The colliding names are DERIVED here from `Network::base_for`, and not written
/// by hand: a fixed list would stop exercising any collision the day the hashing
/// function changed, and the test would stay green while testing nothing.
#[cfg(test)]
mod tests_network_name {
    use super::*;

    /// The name is a file name under the store: with an explicit subnet it
    /// was written unchecked, and `../evil` landed outside `networks/`.
    #[test]
    fn a_name_that_leaves_the_store_is_refused_with_a_subnet_too() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        let store = NetworkStore::open(&root).unwrap();
        let cidr = NetworkStore::validate_subnet("10.231.0.0/24").unwrap();
        for bad in ["../evil", "a/b", "..", "a b", ""] {
            assert!(store.create_with_cidr(bad, cidr).is_err(), "{bad}");
        }
        assert!(!root.join("evil").exists());
        assert!(store.list().unwrap().is_empty());
        assert!(store.create_with_cidr("good-1", cidr).is_ok());
    }
}

#[cfg(test)]
mod tests_16_allocation {
    use super::*;
    use std::collections::HashSet;

    /// A name whose first candidate is `10.244` — kubeadm's default pod CIDR.
    fn name_on_244() -> String {
        (0..20_000)
            .map(|i| format!("dlx-c{i}"))
            .find(|n| Network::base_for(n) == 244)
            .expect("some name hashes to 244")
    }

    #[test]
    fn a_network_created_avoiding_a_range_is_never_placed_on_it() {
        let name = name_on_244();
        let pods = Cidr::parse("10.244.0.0/16").unwrap();

        // Control: without being told, the allocator lands exactly there —
        // which is how a kind cluster's nodes ended up on their own pod CIDR.
        let root = tempfile::tempdir().unwrap();
        let blind = NetworkStore::open(root.path())
            .unwrap()
            .create(&name)
            .unwrap();
        assert_eq!(blind.subnet, "10.244.0.0/16");

        let root = tempfile::tempdir().unwrap();
        let store = NetworkStore::open(root.path()).unwrap();
        let net = store.create_avoiding(&name, &[pods]).unwrap();
        assert!(
            !Cidr::parse(&net.subnet).unwrap().overlaps(&pods),
            "{} overlaps the range it was told to avoid",
            net.subnet
        );
        // A wider range (a /12 service CIDR) is avoided whole, not just its base.
        let wide = Cidr::parse("10.240.0.0/12").unwrap();
        let other = store.create_avoiding("dlx-other", &[wide]).unwrap();
        assert!(
            !Cidr::parse(&other.subnet).unwrap().overlaps(&wide),
            "{}",
            other.subnet
        );
    }

    #[test]
    fn avoiding_the_whole_space_is_refused_naming_the_range() {
        let root = tempfile::tempdir().unwrap();
        let store = NetworkStore::open(root.path()).unwrap();
        let all = Cidr::parse("10.0.0.0/8").unwrap();
        let e = store.create_avoiding("dlx-x", &[all]).unwrap_err();
        assert!(matches!(e, Error::NoFreeSubnet(_)), "{e:?}");
        assert!(e.to_string().contains("10.0.0.0/8"), "{e}");
        assert!(
            store.list().unwrap().is_empty(),
            "a refused create wrote a record"
        );
    }

    /// `n` names that ALL fall on the same initial candidate.
    fn colliding_names(n: usize) -> Vec<String> {
        let mut by_base: std::collections::HashMap<u8, Vec<String>> = Default::default();
        for i in 0..20_000 {
            let name = format!("corp{i}");
            let e = by_base.entry(Network::base_for(&name)).or_default();
            e.push(name);
            if e.len() == n {
                return e.clone();
            }
        }
        panic!("could not find {n} colliding names");
    }

    #[test]
    fn concurrent_creations_with_colliding_names_do_not_share_the_same_16() {
        let names = colliding_names(8);
        // Removed when the test ends, also when an assert fails.
        let root = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(NetworkStore::open(root.path()).unwrap());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(names.len()));

        let hs: Vec<_> = names
            .iter()
            .map(|n| {
                let (s, b, n) = (store.clone(), barrier.clone(), n.clone());
                std::thread::spawn(move || {
                    // They all start at the same time — starting in line hides
                    // exactly the race this test exists to catch.
                    b.wait();
                    s.create(&n).expect("create failed")
                })
            })
            .collect();
        let networks: Vec<Network> = hs.into_iter().map(|h| h.join().unwrap()).collect();

        let prefixes: HashSet<&str> = networks.iter().map(|r| r.prefix.as_str()).collect();
        assert_eq!(
            prefixes.len(),
            networks.len(),
            "two networks landed on the same /16: {:?}",
            networks
                .iter()
                .map(|r| (&r.name, &r.prefix))
                .collect::<Vec<_>>()
        );

        // And the disk has to agree with what was returned: one write stepping on
        // another gives unique prefixes in memory and duplicates in the registry.
        let on_disk: HashSet<String> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.prefix)
            .collect();
        assert_eq!(
            on_disk.len(),
            networks.len(),
            "duplicate prefixes in the registry"
        );
    }

    #[test]
    fn no_free_16_refuses_instead_of_handing_out_a_duplicate() {
        // The USER space: the workload space minus the ingress `/16` (10.200),
        // which this test used to count as a free slot — 55 instead of 54.
        let capacity = usize::from(last_user_base() - first_user_base()) + 1;

        let root = tempfile::tempdir().unwrap();
        let store = NetworkStore::open(root.path()).unwrap();
        for i in 0..capacity {
            store
                .create(&format!("r{i}"))
                .unwrap_or_else(|e| panic!("network {i} should fit ({capacity} slots): {e}"));
        }
        assert_eq!(
            store.list().unwrap().len(),
            capacity,
            "the workload space has {capacity} /16"
        );

        // The one past the ceiling: until now the loop ran out, left with the last
        // candidate tried and wrote it anyway — the network silently landed on
        // another one's /16.
        let err = store.create("one-too-many").expect_err("should refuse");
        let t = err.to_string();
        assert!(t.contains("no free /16"), "unclear error: {t}");
        assert!(
            t.contains("one-too-many"),
            "the error should name the network: {t}"
        );
        assert!(
            !store.dir.join("one-too-many").exists(),
            "refused but wrote the record anyway"
        );

        // And no /16 ended up shared.
        let prefixes: HashSet<String> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|r| r.prefix)
            .collect();
        assert_eq!(prefixes.len(), capacity);
    }
}

/// Ownership of a `slirp4netns` — the reaper's fail-closed half.
///
/// Reproduced live 2026-08-15 on a host that also runs Podman: a hand-started,
/// podman-shaped slirp with a dead target was flagged for SIGTERM by the old
/// `argv[0]`-only identification, while four real delonix slirps were spared.
#[cfg(test)]
mod tests_slirp_ownership {
    use super::*;

    /// argv exactly as `slirp_attach` writes it (`--api-socket=<path>`).
    fn our_container_slirp(target: i32) -> Vec<String> {
        vec![
            "slirp4netns".into(),
            "--configure".into(),
            "--mtu=65520".into(),
            "--disable-host-loopback".into(),
            "--ready-fd=7".into(),
            format!("--api-socket={}", slirp_container_sock(target).display()),
            target.to_string(),
            "tap0".into(),
        ]
    }

    fn parse(argv: &[String]) -> Option<Slirp> {
        let raw: Vec<&[u8]> = argv.iter().map(|s| s.as_bytes()).collect();
        slirp_from_argv(4242, &raw)
    }

    #[test]
    fn the_slirp_of_one_of_our_containers_is_recognised() {
        // `is_ours` compares against the runtime dir, resolved from the env.
        let _env = crate::testenv::lock();
        let s = parse(&our_container_slirp(1234)).expect("it is a slirp4netns");
        assert_eq!(s.pid, 4242);
        assert_eq!(s.target, 1234);
        assert!(s.is_ours(), "the socket is on the path WE chose");
    }

    #[test]
    fn the_ingress_slirp_is_ours() {
        // The ingress socket's path comes from `DELONIX_NET_RUNTIME_DIR`, read
        // twice here (the argv, then `is_ours`). A test that writes that variable
        // in between turned this into a 1-in-12 failure under the workspace
        // battery (measured); holding the environment lock keeps both reads equal.
        let _env = crate::testenv::lock();
        let argv = vec![
            "slirp4netns".to_string(),
            "--configure".into(),
            format!("--api-socket={}", infra::slirp_sock_path().display()),
            "999".into(),
            "tap0".into(),
        ];
        assert!(parse(&argv).unwrap().is_ours());
    }

    /// #1035: a container with NO published ports still gets an api-socket, so
    /// the reaper can claim its slirp. Without it the process is indistinguishable
    /// from another engine's and is deliberately left alone — which is why it
    /// The rule of `api_sock_fit`, as a table. The boundary is INCLUSIVE: a
    /// path of exactly `SUN_PATH_MAX` bytes fits.
    #[test]
    fn a_path_that_does_not_fit_refuses_only_when_there_is_something_to_publish() {
        use ApiSockFit::*;
        let cases = [
            (10, true, Use),
            (10, false, Use),
            (SUN_PATH_MAX, true, Use),
            (SUN_PATH_MAX, false, Use),
            // Too long WITH ports: there is no way to publish through a socket
            // that cannot be bound, and starting anyway is the silent lie.
            (SUN_PATH_MAX + 1, true, Refuse),
            // Too long with NOTHING to publish: only the ownership token is
            // lost, and the caller warns.
            (SUN_PATH_MAX + 1, false, Degrade),
        ];
        for (len, has_ports, want) in cases {
            assert_eq!(
                api_sock_fit(len, has_ports),
                want,
                "len={len} has_ports={has_ports}"
            );
        }
    }

    /// The defect this closes, through the real function and not only the rule:
    /// a `TMPDIR` long enough to overflow `sun_path` made `container run -d -p`
    /// answer rc=0 with the port in the record and nothing listening on the
    /// host, because the publishing loop sits inside `if let Some(sock)`.
    /// Measured 2026-11-23 with a 134-byte path.
    #[test]
    fn a_long_tmpdir_refuses_a_publish_instead_of_losing_it_in_silence() {
        let mut env = crate::testenv::lock();
        env.set("TMPDIR", "/tmp/".to_string() + &"x".repeat(120));
        let target = 4242;
        assert!(
            slirp_container_sock(target).as_os_str().len() > SUN_PATH_MAX,
            "the fixture has to actually overflow sun_path, or this proves nothing"
        );
        let err = slirp_api_sock(target, &["8080:80".to_string()])
            .expect_err("a publish with no socket to publish through has to refuse");
        let shown = err.to_string();
        assert!(
            shown.contains("cannot publish") && shown.contains("TMPDIR"),
            "the refusal has to name what cannot be done and where to fix it: {shown}"
        );
        // With nothing to publish, the same path degrades instead of refusing:
        // what is lost is the claim, not a port the caller asked for.
        assert_eq!(
            slirp_api_sock(target, &[]).expect("nothing to publish, nothing to refuse"),
            None
        );
    }

    /// leaked forever whenever the supervisor died before the netns did.
    #[test]
    fn a_slirp_without_published_ports_is_still_ours() {
        let _env = crate::testenv::lock();
        let target = 4242;
        // The DECISION, with an EMPTY publish — not a socket handed in by the
        // test. Passing `Some(...)` here would assert «a slirp with a socket is
        // ours», which was always true: the test would pass with the fix
        // reverted and prove nothing.
        let sock = slirp_api_sock(target, &[])
            .expect("a short TMPDIR fits")
            .expect("a port-less slirp still gets one");
        let mut argv = vec!["slirp4netns".to_string()];
        argv.extend(slirp_attach_args(Some(&sock), 9));
        argv.push(target.to_string());
        argv.push("tap0".into());
        let s = parse(&argv).expect("it is a slirp4netns");
        assert_eq!(s.target, target);
        assert!(
            s.is_ours(),
            "a port-less slirp has to be claimable, or it leaks: {argv:?}"
        );
    }

    /// The finding. Same binary, same argv shape, socket somewhere else.
    #[test]
    fn a_foreign_slirp_is_not_ours_and_is_not_reaped() {
        // `is_ours` compares against the runtime dir, resolved from the env.
        let _env = crate::testenv::lock();
        let argv = vec![
            "slirp4netns".to_string(),
            "--disable-host-loopback".into(),
            "--mtu=65520".into(),
            "--api-socket".into(), // separate-argument form
            "/run/user/1000/libpod/tmp/slirp4netns.sock".into(),
            "1234".into(),
            "tap0".into(),
        ];
        let s = parse(&argv).expect("still a slirp4netns");
        assert_eq!(
            s.target, 1234,
            "the separate form has to be parsed all the same"
        );
        assert!(!s.is_ours());
        assert!(
            !should_reap_orphan(&s, false),
            "a slirp from another tool, even orphaned, is NEVER reaped"
        );
    }

    /// Without the ownership token there is no way to prove it is ours — so it is
    /// not destroyed.
    #[test]
    fn without_an_api_socket_there_is_no_provable_ownership() {
        let argv = vec![
            "slirp4netns".to_string(),
            "--configure".into(),
            "77".into(),
            "tap0".into(),
        ];
        let s = parse(&argv).unwrap();
        assert!(!s.is_ours());
        assert!(!should_reap_orphan(&s, false));
    }

    /// The other side: an orphan that is OURS is still reaped — otherwise the fix
    /// would have traded one bug for another (the published port stayed stuck).
    #[test]
    fn an_orphan_of_ours_is_still_reaped() {
        // `is_ours` compares against the runtime dir, resolved from the env.
        let _env = crate::testenv::lock();
        let s = parse(&our_container_slirp(1234)).unwrap();
        assert!(should_reap_orphan(&s, false), "dead target + ours = orphan");
        assert!(
            !should_reap_orphan(&s, true),
            "a live target is never an orphan, no matter whose it is"
        );
    }

    #[test]
    fn the_target_is_the_last_numeric_and_not_the_mtu() {
        let s = parse(&our_container_slirp(9)).unwrap();
        assert_eq!(s.target, 9, "the 65520 from --mtu must not win");
    }

    #[test]
    fn any_process_is_not_a_slirp() {
        let argv = vec!["/usr/bin/qemu-system-x86_64".to_string(), "1234".into()];
        assert!(parse(&argv).is_none());
        assert!(slirp_from_argv(1, &[]).is_none());
    }
}

/// Finding 6 (doc 62 §6 P1): two `/16` allocators blind to each other, and a
/// `validate_subnet` that accepted overlapping the engine's own space.
#[cfg(test)]
mod tests_single_allocator {
    use super::*;

    fn with_root<T>(f: impl FnOnce(&std::path::Path) -> T) -> T {
        let root = crate::testenv::TempRoot::with_runtime_dir();
        let out = f(root.path());
        root.close();
        out
    }

    #[test]
    fn validate_subnet_refuses_the_engines_own_space() {
        for s in [
            "10.200.0.0/16",
            "10.200.7.0/24",
            "10.0.0.0/8",
            "10.0.2.0/24",
            "10.0.0.0/16",
        ] {
            let e = NetworkStore::validate_subnet(s).unwrap_err();
            assert!(format!("{e}").contains("overlaps"), "{s}: {e}");
        }
        NetworkStore::validate_subnet("10.201.0.0/16").unwrap();
        NetworkStore::validate_subnet("10.0.3.0/24").unwrap();
    }

    /// A bridge network is no longer confined to `10.<200-254>.0.0/16`: ANY
    /// private IPv4 prefix (RFC 1918) of a usable length is accepted, the way
    /// Docker/Podman let an operator bring their own address plan. These are the
    /// exact shapes a `--subnet 172.20.0.0/24` / `192.168.50.0/24` reaches, and
    /// the public/typo/overlap ones it must still refuse — each with its own
    /// reason, so the message tells the operator which mistake they made.
    #[test]
    fn validate_subnet_accepts_arbitrary_private_cidrs_and_refuses_the_rest() {
        // Accepted: the full private space, in all three RFC 1918 blocks and a
        // spread of prefix lengths from the /8 ceiling to the /28 floor.
        for s in [
            "172.20.0.0/24",
            "192.168.50.0/24",
            "172.16.0.0/12",
            "192.168.0.0/16",
            "10.50.0.0/16",
            "172.31.255.0/28",
            "192.168.100.128/28",
        ] {
            let c = NetworkStore::validate_subnet(s)
                .unwrap_or_else(|e| panic!("{s} should be accepted: {e}"));
            assert_eq!(c.to_string_cidr(), s, "{s} came back renumbered");
        }
        // A public prefix: refused for being outside RFC 1918, and the message
        // says so (a workload network on someone else's space would hand the
        // internet's addresses to containers).
        for s in ["8.8.8.0/24", "1.1.1.0/24", "172.32.0.0/16", "11.0.0.0/8"] {
            let e = NetworkStore::validate_subnet(s).unwrap_err();
            assert!(e.is_invalid_argument(), "{s}: {e}");
            assert!(
                format!("{e}").contains("private"),
                "{s} must be refused for not being private: {e}"
            );
        }
        // Not a CIDR at all, or a prefix too small/large to hold a network.
        for s in [
            "not-a-cidr",
            "172.20.0.0",
            "10.0.0.1/32",
            "10.0.0.0/30",
            "10.0.0.0/0",
        ] {
            assert!(
                NetworkStore::validate_subnet(s).is_err(),
                "{s} should be refused"
            );
        }
    }

    /// The overlap check is the ONE question `validate_subnet` cannot answer on
    /// its own (it has no store), so `create_with_cidr` owns it: two bridge
    /// networks sharing addresses is the failure that returns no error on its
    /// own — it hands two containers one IP. And auto-pick (omitted `--subnet`)
    /// keeps working beside the arbitrary ones, drawing from the default space.
    #[test]
    fn create_with_cidr_refuses_overlap_and_auto_pick_still_works() {
        with_root(|root| {
            let store = NetworkStore::open(root).unwrap();

            // An arbitrary private subnet is realized verbatim.
            let a = store
                .create_with_cidr("corp-a", Cidr::parse("172.20.0.0/24").unwrap())
                .unwrap();
            assert_eq!(a.subnet, "172.20.0.0/24");

            // A second one that overlaps it (a wider prefix covering it) is
            // refused as a conflict, naming the network it collides with.
            let e = store
                .create_with_cidr("corp-b", Cidr::parse("172.20.0.0/16").unwrap())
                .unwrap_err();
            assert!(e.is_conflict(), "{e}");
            assert!(format!("{e}").contains("corp-a"), "{e}");

            // A non-overlapping one in another block is fine.
            store
                .create_with_cidr("corp-c", Cidr::parse("192.168.50.0/24").unwrap())
                .unwrap();

            // Auto-pick (no subnet) still lands in the default workload space
            // (10.<first..=last>) and never on top of the arbitrary ones.
            let picked = store.create("corp-auto").unwrap();
            let base: u8 = picked.prefix.rsplit('.').next().unwrap().parse().unwrap();
            assert_eq!(picked.prefix, format!("10.{base}"));
            assert!(
                (first_user_base()..=last_user_base()).contains(&base),
                "auto-pick landed on {} outside the default space",
                picked.prefix
            );
        });
    }

    /// Measured before: the 53rd network of an empty root landed on `10.200` —
    /// the default ingress network. Fill the whole space; none lands there.
    #[test]
    fn the_network_store_never_hands_out_the_ingress_slash16() {
        with_root(|root| {
            let store = NetworkStore::open(root).unwrap();
            let mut seen = std::collections::HashSet::new();
            for i in 0.. {
                match store.create(&format!("s2n{i}")) {
                    Ok(n) => {
                        assert_ne!(n.prefix, "10.200", "network {i} on top of the ingress");
                        assert!(seen.insert(n.prefix.clone()), "{} repeated", n.prefix);
                    }
                    Err(e) => {
                        assert!(e.is_conflict(), "{e}");
                        break;
                    }
                }
            }
            assert_eq!(
                seen.len(),
                usize::from(last_user_base() - first_user_base()) + 1
            );
        });
    }

    /// A network only the VM path realized (`infra::network_create`, no record)
    /// occupies its `/16` for the `NetworkStore` too.
    #[test]
    fn the_network_store_sees_networks_only_vms_created() {
        with_root(|root| {
            let vm = infra::network_create("s2vmnet").unwrap();
            let store = NetworkStore::open(root).unwrap();
            for i in 0..20 {
                let n = store.create(&format!("s2m{i}")).unwrap();
                assert_ne!(n.prefix, vm.prefix, "network {i} on the VM network's /16");
            }
            let cidr = Cidr::parse(&format!("{}.0.0/16", vm.prefix)).unwrap();
            let e = store.create_with_cidr("s2over", cidr).unwrap_err();
            assert!(e.is_conflict(), "{e}");
            let base: u8 = vm.prefix.rsplit('.').next().unwrap().parse().unwrap();
            let e = store.create_with_base("s2base", base).unwrap_err();
            assert!(e.is_conflict(), "{e}");
        });
    }

    /// And the other way round: the VM allocator honours the registry — a
    /// declared network is realized on ITS prefix, and others stay off it.
    #[test]
    fn the_vm_allocator_sees_the_registry() {
        with_root(|root| {
            let store = NetworkStore::open(root).unwrap();
            let declared = store.create_with_base("s2decl", first_user_base()).unwrap();
            let cidr = store
                .create_with_cidr("s2cidr", Cidr::parse("10.202.0.0/16").unwrap())
                .unwrap();
            let def = infra::network_create("s2decl").unwrap();
            assert_eq!(
                def.prefix, declared.prefix,
                "the VM on a different subnet than the containers"
            );
            let vm_only = infra::network_create("s2vmonly").unwrap();
            assert_ne!(vm_only.prefix, declared.prefix);
            assert_eq!(cidr.subnet, "10.202.0.0/16");
            assert_ne!(
                vm_only.prefix, "10.202",
                "the VM network on top of a CIDR one"
            );
        });
    }

    /// `create_with_base` on the ingress octet is refused, saying why.
    #[test]
    fn create_with_base_refuses_the_ingress() {
        with_root(|root| {
            let store = NetworkStore::open(root).unwrap();
            let e = store.create_with_base("s2ing", 200).unwrap_err();
            assert!(format!("{e}").contains("ingress"), "{e}");
        });
    }

    /// CONCURRENCY: both allocators in parallel on one root never give one
    /// `/16` to two networks.
    #[test]
    fn both_allocators_in_parallel_never_share_a_slash16() {
        with_root(|root| {
            let root = root.to_path_buf();
            let hs: Vec<_> = (0..24)
                .map(|i| {
                    let root = root.clone();
                    std::thread::spawn(move || {
                        if i % 2 == 0 {
                            infra::network_create(&format!("p-vm{i}")).map(|d| d.prefix)
                        } else {
                            NetworkStore::open(&root)
                                .and_then(|s| s.create(&format!("p-ct{i}")))
                                .map(|n| n.prefix)
                        }
                    })
                })
                .collect();
            let mut seen = std::collections::HashSet::new();
            for h in hs {
                let p = h.join().unwrap().unwrap();
                assert!(seen.insert(p.clone()), "/16 {p} handed out twice");
            }
        });
    }
}

#[cfg(test)]
mod tests_slirp_mount_namespace {
    /// #1598: a mount made by the child must not reach the host. Needs real root,
    /// which is the only identity it can happen to; without it, nothing to prove.
    #[test]
    fn mounts_of_the_child_stay_out_of_the_host() {
        // SAFETY: geteuid() has no preconditions.
        if unsafe { libc::geteuid() } != 0 || !delonix_node::in_initial_userns() {
            return; // nothing to conclude without that root
        }
        let dir = std::env::temp_dir().join(format!("dlx-slirp-mnt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_str().unwrap().to_string();
        let sh = |script: &str| {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", script, "sh", &path]);
            c
        };
        // A SHARED mount of its own, as `/tmp` is on the affected hosts.
        assert!(
            sh("mount -t tmpfs none \"$1\" && mount --make-shared \"$1\"")
                .status()
                .unwrap()
                .success()
        );
        let inside = "mount -t tmpfs none \"$1\" && touch \"$1/leaked\"";
        let contained = super::own_mount_namespace(&mut sh(inside)).status();
        let leaked = dir.join("leaked").exists();
        // The control: without the namespace the very same command does reach it.
        let plain = sh(inside).status();
        let control = dir.join("leaked").exists();
        let _ = sh("umount \"$1\"; umount \"$1\"; rmdir \"$1\"").status();
        assert!(contained.unwrap().success() && !leaked, "it leaked");
        assert!(
            plain.unwrap().success() && control,
            "the control saw nothing"
        );
    }

    /// #1601: an UNMOUNT made by the child must not reach the host either. It is
    /// the sandbox's `umount2(old, MNT_DETACH)`, reduced to one nested mount: an
    /// unmount propagates through the PARENT mount, and slirp makes `/` private,
    /// so what the host loses is what sits a level below — `/sys/fs/cgroup` under
    /// `/sys`, `/dev/pts` under `/dev` — and never a mount directly under `/`.
    #[test]
    fn unmounts_of_the_child_stay_out_of_the_host() {
        // SAFETY: geteuid() has no preconditions.
        if unsafe { libc::geteuid() } != 0 || !delonix_node::in_initial_userns() {
            return; // nothing to conclude without that root
        }
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap().to_string();
        let sh = |script: &str| {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", script, "sh", &path]);
            c
        };
        assert!(sh(
            "mount -t tmpfs none \"$1\" && mount --make-shared \"$1\" && mkdir \"$1/sub\" \
             && mount -t tmpfs none \"$1/sub\" && touch \"$1/sub/still-here\""
        )
        .status()
        .unwrap()
        .success());
        let marker = tmp.path().join("sub/still-here");
        // What slirp4netns does by itself: a new namespace with only `/` private.
        let sandbox = "unshare -m --propagation unchanged sh -c \
                       'mount --make-private /; umount -l \"$1\"' sh \"$1\"";
        let contained = super::own_mount_namespace(&mut sh(sandbox)).status();
        let survived = marker.exists();
        let plain = sh(sandbox).status();
        let control = !marker.exists();
        let _ = sh("umount \"$1/sub\" 2>/dev/null; umount \"$1\"").status();
        assert!(
            contained.unwrap().success() && survived,
            "the host lost its mount"
        );
        assert!(
            plain.unwrap().success() && control,
            "the control saw nothing"
        );
    }
}
