//! `infra` — manager of the rootless ingress's **infrastructure netns** (Phase 1).
//!
//! Eventually replaces the `1 slirp4netns per container` model with a **single
//! ingress**: a shared infra netns, with the `delonix0` bridge inside it, ONE
//! `slirp4netns` as a host↔infra bridge, and the NAT/DNAT in `nft` INSIDE the netns.
//! Containers attach by `veth` to `delonix0` (Phase 3) and ports are published
//! via `add_hostfwd` + DNAT (Phase 4). This phase delivers only the **manager**: bring up,
//! observe and tear down the infra, with a lifecycle *ref-count*.
//!
//! **Why it's rootless:** a non-root is root INSIDE its own user+network
//! namespace → it has `CAP_NET_ADMIN` there and can create a bridge and `nft` rules. The netns
//! lives as long as the *holder* process lives; it's discovered by PID (host-visible).
//!
//! **Known gotcha:** you CANNOT `nsenter --user --net` from the host
//! (it gives `setgroups: Operation not permitted`). So all the configuration INSIDE the
//! netns is done by the holder itself (already root in the userns) — hence the re-exec of the
//! binary to the holder entry point (`netns holder`/`netns pin`, intercepted in
//! the bin's `main()` before clap parses anything).

use crate::policy_nft::Family;
use crate::{run, run_ok, Error, Result, SLIRP_IP};
use delonix_host::peer_cred::peer_uid;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Bridge inside the infra netns (same name as the root model; doesn't collide
/// because it's in another netns).
pub const INFRA_BRIDGE: &str = "delonix0";
/// Gateway/IP of the bridge in the infra netns.
pub const INFRA_GATEWAY: &str = "10.200.0.1";
/// CIDR of the bridge in the infra netns (containers land in `10.200.x/16`).
pub const INFRA_CIDR: &str = "10.200.0.1/16";
/// `/16` prefix of the infra subnet (to validate container IPs).
pub const INFRA_PREFIX: &str = "10.200";
/// How the holder's mount namespace propagates, applied to `/` by
/// [`setup_infra_netns`]. `slave` and never `private`: see that function for the
/// measurement: a network `kind: Volume` is mounted on the HOST (it cannot be
/// mounted in a user namespace at all) and only propagation makes it visible to
/// the Pod members, containers and VMs that run inside the holder.
pub const HOLDER_ROOT_PROPAGATION: &str = "--make-rslave";
/// Subnet of the single slirp's `tap0` (its host↔infra side), target of the masquerade.
pub const INFRA_TAP_SUBNET: &str = "10.0.2.0/24";
/// The ingress's `nft` table, LIVES INSIDE the infra netns (distinct from the root
/// mode's `delonix`, which lives in the host's netns).
pub const INGRESS_TABLE: &str = "dlxing";

/// The nft FAMILY the ingress table lives in. `inet` since ADR-0082 phase 3: one
/// dual-stack table carries both IPv4 and IPv6. The v4 rules are unchanged — an
/// `ip saddr` match in an `inet` table matches exactly the v4 packets it did in an
/// `ip` table — and since ADR-0082 phase 4 the v6 side is LIVE: the v6 sets are
/// filled from the ULA IPAM and the v6 dispatch governs forwarded v6 the way the v4
/// side governs v4 (`ingress_v6_refusal_ruleset` is now the `DELONIX_DISABLE_IPV6`
/// opt-out, not the default). Every `nft` command that
/// addresses this table is addressed by `<family> <name>`, so this is the single
/// source of truth for the family half of that pair.
pub const INGRESS_FAMILY: &str = "inet";

// ---- artifact locations (pidfiles, socket, status, refcount) ----------------

/// Delonix data root, WITHOUT depending on `geteuid()` when `DELONIX_ROOT`
/// is defined — crucial because the holder runs with uid mapped to 0 in the userns
/// (otherwise it would resolve to `/var/lib/delonix` instead of the user's store). The
/// parent always passes `DELONIX_ROOT` to the holder so the paths line up.
pub(crate) fn base_root() -> PathBuf {
    #[cfg(test)]
    crate::testenv::assert_pinned("base_root");
    if let Some(root) = std::env::var_os("DELONIX_ROOT") {
        return PathBuf::from(root);
    }
    default_root()
}

/// The state root when nobody names one — i.e. THE root of this machine's normal
/// engine. Split out of [`base_root`] because [`runtime_dir`] has to answer "is
/// this the default root?", and comparing against the computed value is the only
/// answer that stays right when someone sets `DELONIX_ROOT` to the default path
/// by hand (checking whether the variable is merely *set* would give that caller
/// its own socket directory while it shares everyone else's pidfiles — the same
/// split-brain, inverted).
fn default_root() -> PathBuf {
    // SAFETY: geteuid() has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("."));
        return base.join("delonix");
    }
    PathBuf::from("/var/lib/delonix")
}

/// The suffix that makes a NON-default state root's runtime dir its own.
///
/// **The bug this closes** (measured live 2026-08-15, and described in the
/// comment on `ensure_up`'s `control_reachable` guard long before that): the
/// sockets are per-UID while the pidfiles are per-ROOT, so two roots on one login
/// — a test root beside the normal CLI, a `delonix-cri` with its own state dir —
/// each read their own (absent) pidfile, each conclude "no infra", and the second
/// one calls `teardown()`: it deletes the FIRST one's sockets and unplugs every
/// workload on that netns. Four `slirp4netns` were found bound to the same
/// `/tmp/delonix-net-1000/slirp.sock` from four different roots.
///
/// **The default root keeps the bare name, byte for byte.** That is deliberate
/// and is what keeps this change safe to ship: the machine's normal engine —
/// including any holder already running from an older binary — resolves exactly
/// the path it always did, so there is no in-place-upgrade trap of the kind
/// v0.34.2 had to be written to recover from. Only the roots that CAUSE the
/// collision move, and they are by definition short-lived or secondary.
///
/// Fixed width on purpose: `runtime_dir` must not grow with the root's length,
/// or a deep test root pushes the socket past `AF_UNIX`'s 108-byte `sun_path`
/// (the very failure that moved these sockets out of `DELONIX_ROOT` to begin
/// with). Trailing separators are trimmed so `/tmp/r` and `/tmp/r/` are one root
/// and not two; anything beyond that (symlinks, `..`) would need canonicalisation,
/// which does I/O and fails on a root that does not exist yet.
fn root_suffix() -> String {
    let root = base_root();
    if root == default_root() {
        return String::new();
    }
    let s = root.to_string_lossy();
    format!("-{:08x}", crate::fnv32(s.trim_end_matches('/')))
}

/// Directory `<base>/ingress/` with the infra's state.
pub(crate) fn ingress_dir() -> PathBuf {
    base_root().join("ingress")
}
/// The **pin**'s pid — the process that owns the userns/netns/mountns and does
/// nothing else.
///
/// Deliberately keeps the historic file name and the `holder_*` naming across the
/// codebase: this is the pid every `nsenter -t <holder>` in the tree targets
/// (`join_argv`, `infra_join_argv`, `disable_ipv6_live`, …), and after the
/// pin/control split it is the pid that NEVER changes. Renaming it would have
/// meant touching every consumer to say the same thing.
fn holder_pid_path() -> PathBuf {
    ingress_dir().join("holder.pid")
}
/// The **control** process's pid — the restartable half (control socket, DNS, RA,
/// DHCP). Killing it does not touch a single wire.
fn control_pid_path() -> PathBuf {
    ingress_dir().join("control.pid")
}
/// Where the control plane's stderr goes. Lives next to the pidfiles, in the
/// PERSISTENT state dir and not the ephemeral socket dir: a control plane that
/// died is exactly the case where the file has to outlive the process.
fn control_log_path() -> PathBuf {
    ingress_dir().join("control.log")
}
/// The pin's stderr. A file and not the caller's — see `start_pin`.
fn pin_log_path() -> PathBuf {
    ingress_dir().join("pin.log")
}
fn slirp_pid_path() -> PathBuf {
    ingress_dir().join("slirp.pid")
}
/// The single slirp's api-socket (where the `add_hostfwd`s are requested in Phase 4).
pub fn slirp_sock_path() -> PathBuf {
    runtime_dir().join("slirp.sock")
}
/// The holder's control socket (netns/veth factory): the host requests attach/detach.
fn control_sock_path() -> PathBuf {
    runtime_dir().join("control.sock")
}

/// Where the control socket lived BEFORE v0.34.2 (directly under `ingress_dir()`,
/// i.e. derived from `DELONIX_ROOT`) — see `runtime_dir` for why it moved. Kept
/// for ONE purpose only: a holder started by a pre-v0.34.2 binary is still bound
/// HERE, so finding this file lets [`stale_holder_message`] name the cause
/// (in-place upgrade) instead of leaving the operator with a bare `ENOENT`.
/// Never bound or connected to — diagnosis only.
fn legacy_control_sock_path() -> PathBuf {
    ingress_dir().join("control.sock")
}

/// Where the ingress slirp's api-socket lived BEFORE v0.34.2 — under
/// `ingress_dir()`, i.e. under `DELONIX_ROOT`, exactly like the control socket
/// above and for the same reason.
///
/// `teardown_locked` has always removed this file; it is given a name here
/// because the OWNERSHIP proof needs it too (ACH-016). A slirp started by a
/// pre-v0.34.2 build carries THIS path in its `--api-socket`, and the path is
/// still per-ROOT, so it proves the slirp is ours just as well as today's does.
/// Refusing it would silently break the one recovery [`stale_holder_message`]
/// promises: "kills holder + slirp by pidfile, so it works whatever build
/// started them".
fn legacy_slirp_sock_path() -> PathBuf {
    ingress_dir().join("slirp.sock")
}

/// Waits (up to ~2s, the same budget as [`control_query`]'s retry loop) for the
/// control socket to appear. Returns immediately on the happy path — the file is
/// already there — so this costs one `stat` when everything is fine. The wait
/// covers the legitimate startup race: another process spawned the holder
/// microseconds ago and it hasn't `bind`ed yet.
/// Is something actually LISTENING on the control socket?
///
/// BUG FIXED HERE: this used to be `path.exists()`. A unix socket file outlives
/// the process that bound it, so a control plane that had died left a file that
/// answered "yes" forever — the third appearance in this codebase of the same
/// mistake, after `status()` reading pidfiles ("`holder_pid.is_some()` is not
/// «the holder is reachable»") and `container.userns`. It mattered the moment
/// the pin/control split gave the control plane a way to die on its own: with
/// the stale file passing, `ensure_up` returned a cheerful `ingress UP` over a
/// node with NO control plane at all — dataplane fine (that is the point of the
/// split), but no attach, no publish, no DNS, and not a word about it.
///
/// A connect is the only question worth asking: a leftover file gives
/// `ECONNREFUSED`, a live listener accepts.
fn control_reachable() -> bool {
    std::os::unix::net::UnixStream::connect(control_sock_path()).is_ok()
}

/// The actionable message for "holder ALIVE but its control socket is absent" —
/// the in-place-upgrade trap. [`status`] only reads pidfiles, so an old holder
/// left running by an upgrade looks perfectly `up` while every control command
/// hits `ENOENT` on a path that build never knew about. Reported live: a holder
/// from a pre-v0.34.2 binary made `cluster create` fail at "Preparing nodes"
/// with nothing but `control socket: No such file or directory`.
///
/// Deliberately does NOT auto-restart the infra: killing a live holder frees its
/// netns, dropping the network of every container attached to the SDN. That is the
/// operator's call, so the message says exactly what to run instead. PURE.
/// The actionable message for "a listener answers on the control socket and
/// NOTHING can prove whose it is".
///
/// It used to be the message for "the pin is gone", and stated a cause it had
/// never checked: *another* state root owns the infra. ACH-015 showed what that
/// costs. The branch is reached whenever there is no LIVE pin, so a pidfile
/// naming a pid that merely died arrives here too — and the operator was then
/// sent looking for a second root that did not exist, while the real owner was
/// his own control plane, alive, two lines up in `net netns status`. The
/// wording now states only what was measured: a listener exists, and this root
/// cannot show a control process of its own to account for it.
///
/// Pure so the wording is testable: it is the whole value of the branch, and the
/// branch itself cannot be exercised without two live holders.
fn foreign_holder_message(sock: &Path, ours: &Path) -> String {
    format!(
        "`{}` has a live listener, but nothing under `{}` can prove whose it is: there is no \
         control pidfile naming a live `netns control` started by THIS root. Rebuilding from \
         here would delete that infra and unplug every workload on it, so it is refused. If \
         the infra is another root's, use that root (unset/point `DELONIX_ROOT` at it); if it \
         is this one's and its `ingress/` was wiped by hand, stop it deliberately with \
         `delonix net netns down` and bring it back up — that DOES restart every workload on \
         the SDN.",
        sock.display(),
        ours.display()
    )
}

fn stale_holder_message(holder_pid: i32, sock: &Path, legacy: Option<&Path>) -> String {
    let cause = match legacy {
        Some(old) => format!(
            "it is bound to `{}` instead — the path the control socket used BEFORE v0.34.2, \
             so this holder was started by an older delonix build (in-place upgrade)",
            old.display()
        ),
        None => "it was very likely started by a different delonix build (in-place upgrade), \
                 or its runtime directory was removed while it ran"
            .to_string(),
    };
    format!(
        "ingress holder (pid {holder_pid}) is alive but `{}` does not exist: {cause}. \
         Restart the infra to recover: `delonix net netns down` (kills holder + slirp by \
         pidfile, so it works whatever build started them; the next command respawns both), \
         then `delonix container restart <name>` for each container on the SDN — they keep \
         running but lose their veth along with the old netns.",
        sock.display()
    )
}

/// Env var the PARENT passes explicitly to the holder — same reason as
/// `DELONIX_ROOT` above: the holder's uid is mapped to 0 INSIDE its userns,
/// so a `geteuid()`-based computation done independently in each process
/// would DIVERGE (parent sees its real uid, holder sees 0) — the two MUST
/// agree on this path, or the holder binds `control.sock` in a directory the
/// parent never created and never looks in.
const RUNTIME_DIR_ENV: &str = "DELONIX_NET_RUNTIME_DIR";

/// Directory for **ephemeral runtime state** — today only the two AF_UNIX
/// sockets (`slirp.sock`/`control.sock`) — kept DELIBERATELY separate from
/// `base_root()`/`DELONIX_ROOT`. `DELONIX_ROOT` holds regular files (VMs,
/// containers, images) with no length limit beyond the kernel's `PATH_MAX`
/// (~4096 bytes); a bound AF_UNIX socket's `sun_path`, however, is capped at
/// 108 bytes on Linux (`SUN_LEN`) — nesting sockets under an arbitrarily deep
/// `DELONIX_ROOT` hits that limit in practice (confirmed live: `bind` failing
/// with "path must be shorter than SUN_LEN" under a long test/tmp root).
/// Mirrors the convention every other container/VM engine already follows —
/// Docker's `/run/docker.sock`, Podman's `/run/podman/podman.sock`,
/// containerd's `/run/containerd/containerd.sock` — none of which nest their
/// control socket under the (potentially deep) data/storage root.
fn runtime_dir() -> PathBuf {
    #[cfg(test)]
    crate::testenv::assert_pinned("runtime_dir");
    if let Some(dir) = std::env::var_os(RUNTIME_DIR_ENV) {
        return PathBuf::from(dir);
    }
    // SAFETY: geteuid() has no preconditions.
    let uid = unsafe { libc::geteuid() };
    runtime_dir_for(uid)
}

/// Resolves the runtime dir for a given euid, split out from [`runtime_dir`] so
/// the real-root case (uid 0) is testable from a non-root test process — a test
/// cannot change the live `geteuid()` [`runtime_dir`] reads, so the `/run` bug
/// below went unnoticed by a suite that never runs as uid 0.
///
/// EVERY uid resolves under `/tmp`, never `/run`: rootless, uid 0 mapped into a
/// user namespace, and the INITIAL namespace's real root alike.
///
/// #1598: real root used to get `/run/delonix-net` here, on the theory that it
/// "never reaches this module's holder". It does — a `--net <custom>` container,
/// a Pod or a VM run as real root all call `ensure_up()` with no root gate, and
/// the holder then does `mount -t tmpfs none /run` (`setup_infra_netns`) inside
/// its own mount namespace BEFORE it binds `control.sock`. So the parent's
/// `/run/delonix-net` is invisible to the holder and the bind fails with a bare
/// `ENOENT`, breaking every such run as real root — the only escape being
/// `DELONIX_NET_RUNTIME_DIR`.
///
/// `/tmp` is a separate mount the remount never touches, always short (AF_UNIX
/// `sun_path` ≤ 108 bytes) and always writable; `$XDG_RUNTIME_DIR`/`/run/user/
/// <uid>` is NOT used for the very same remount reason. uid-scoping stops two
/// users on one host from colliding (the control socket is ALSO `SO_PEERCRED` +
/// `0600` — defense in depth); `root_suffix()` scopes it to a non-default
/// `DELONIX_ROOT`.
fn runtime_dir_for(uid: u32) -> PathBuf {
    std::env::temp_dir().join(format!("delonix-net-{uid}{}", root_suffix()))
}

/// The `(env var, value)` pair that PINS `runtime_dir` for a child that will run
/// with a different **uid view** than ours: the holder (`start_holder`) and the
/// `--net <custom>` re-exec passes (`nsenter -U … ip netns exec`, see
/// `cmd::container::reexec_into_netns`). Inside the holder's userns `geteuid()` is
/// **0**, so a child left to compute `runtime_dir` on its own resolves
/// `/tmp/delonix-net-0` (uid 0 in its OWN userns), not the parent's
/// `/tmp/delonix-net-<uid>` — and every socket operation there fails with a bare
/// `ENOENT`.
///
/// **Reported live (v0.34.1 regression):** `container run/start --net <custom> -p
/// <port>` failed with ``slirp api-socket … No such file or directory`` because the
/// re-exec passed `DELONIX_ROOT` but not this. Until v0.34.1 the sockets lived under
/// `ingress_dir()` (i.e. `DELONIX_ROOT`-derived), so pinning the root alone happened
/// to be enough; moving them to `runtime_dir` made this a second, independent
/// thing to pin. Returned as ONE pair precisely so no caller can pass a var/value
/// mismatch, and so `grep runtime_dir_env` finds every child that needs it.
pub fn runtime_dir_env() -> (&'static str, PathBuf) {
    (RUNTIME_DIR_ENV, runtime_dir())
}

/// Brings `runtime_dir` into existence as OURS, `0700`, fail-closed (R4).
///
/// `runtime_dir` is 100%% predictable — `/tmp/delonix-net-<uid>` — and `/tmp` is
/// world-writable, so on a multi-user host an attacker can pre-create the victim's
/// directory under their OWN ownership. The old code did `create_dir_all` (which
/// happily ADOPTS such a directory) followed by a `set_permissions` whose result was
/// discarded (`let _`): the chmod then failed with `EPERM`, silently, and the control
/// / slirp sockets were bound inside a directory the attacker owns — DoS or
/// interception. So before trusting the path we VERIFY it is ours and tight, and
/// refuse rather than adopt anything else.
///
/// Deliberately NOT moved to `$XDG_RUNTIME_DIR`/`/run/user/<uid>` (podman's choice)
/// despite being the conventional home for this state: the holder remounts a private
/// tmpfs over `/run`, which makes anything the parent created there invisible to the
/// child (the whole reason `runtime_dir` lives in `/tmp` — see its doc comment). This
/// ownership+mode check is orthogonal to that path choice and does not disturb it.
fn ensure_runtime_dir() -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let dir = runtime_dir();
    // SAFETY: geteuid() has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let err = |message: String| Error::Command {
        context: "runtime dir",
        message,
    };
    // `symlink_metadata`, never `metadata`: a symlink planted at the path must be
    // SEEN as a symlink and refused, not silently followed to wherever it points.
    match std::fs::symlink_metadata(&dir) {
        Ok(md) => {
            if md.file_type().is_symlink() || !md.is_dir() {
                return Err(err(format!(
                    "{} exists but is not a directory (a symlink or file at a \
                     predictable path is a hijack attempt); refusing to use it",
                    dir.display()
                )));
            }
            if md.uid() != euid {
                return Err(err(format!(
                    "{} is owned by uid {}, not us ({euid}); on a shared host this is a \
                     pre-created path an attacker controls — refusing to bind sockets in it",
                    dir.display(),
                    md.uid()
                )));
            }
            // Ours but loose: tighten it, and — unlike before — a failure here is an
            // ERROR, not a silent `let _`. We own it, so this normally succeeds; if it
            // cannot, the sockets must not sit in a world-/group-reachable directory.
            if md.permissions().mode() & 0o777 != 0o700 {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| err(format!("tightening {} to 0700: {e}", dir.display())))?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Parents of an operator-supplied deep override may be missing; the leaf
            // itself, however, is created with `create` (NOT `create_dir_all`) so it
            // FAILS if it already exists — we never adopt a leaf we did not just make.
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| err(format!("creating parent of {}: {e}", dir.display())))?;
            }
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|e| err(format!("creating {} (0700): {e}", dir.display())))?;
        }
        Err(e) => return Err(err(e.to_string())),
    }
    Ok(())
}
fn status_path() -> PathBuf {
    ingress_dir().join("status")
}
fn refcount_path() -> PathBuf {
    ingress_dir().join("refcount")
}
fn lock_path() -> PathBuf {
    ingress_dir().join("lock")
}

// ---- process/pid helpers -----------------------------------------------------

/// `true` if the process `pid` still exists (via `/proc/<pid>`).
fn pid_alive(pid: i32) -> bool {
    pid > 0 && Path::new(&format!("/proc/{pid}")).exists()
}

fn read_pid(path: &Path) -> Option<i32> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<i32>()
        .ok()
}

/// Which of our processes a pidfile is supposed to name.
///
/// A pid on its own is not an identity: the kernel recycles them, and this host
/// routinely runs pids past 300k with heavy container churn. A stale pidfile plus
/// one wrap-around is all it takes for `teardown()` to `SIGTERM` a process that
/// has nothing to do with us. `ingress_proxy::running_pid` already guards its own
/// pid this way and says why; this is the same guard on the path that kills the
/// holder, the control plane and the slirp.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PidKind {
    Slirp,
    Control,
    /// The pin — and, deliberately, a PRE-SPLIT holder too (see [`argv_matches`]).
    Pin,
}

impl PidKind {
    /// How this process is named in a report.
    pub fn as_str(self) -> &'static str {
        match self {
            PidKind::Slirp => "slirp",
            PidKind::Control => "control",
            PidKind::Pin => "pin",
        }
    }
}

/// Whether `argv` is the process `kind` claims. PURE, so the recycled-pid and
/// upgrade cases are testable without spawning anything.
///
/// **`Pin` accepts `netns holder` as well as `netns pin`, and that is not
/// leniency.** `teardown()` is exactly the command an operator runs to recover a
/// host from an in-place upgrade, where the process still holding the namespaces
/// was started by a PRE-v0.42.0 binary and spells itself `holder`. Matching only
/// today's argv would make the recovery command refuse to kill the very process
/// it exists to remove — and it would fail silently, since a mismatch is a no-op.
pub(crate) fn argv_matches(kind: PidKind, argv: &[String]) -> bool {
    let pair = |a: &str, b: &str| argv.windows(2).any(|w| w[0] == a && w[1] == b);
    match kind {
        // Not `contains`: the target pid trails the argv, so a container whose pid
        // happens to spell the tool's name must not be able to pose as one.
        PidKind::Slirp => argv.first().is_some_and(|a| a.ends_with("slirp4netns")),
        PidKind::Control => pair("netns", "control"),
        PidKind::Pin => pair("netns", "pin") || is_pre_split_holder(argv),
    }
}

/// The PRE-SPLIT spelling of the pin: `netns holder`, from a build older than
/// v0.42.0. PURE.
///
/// Split out of [`argv_matches`] rather than left inline because it is the ONE
/// process shape [`env_proves_this_root`] is allowed to be lenient about, and a
/// leniency keyed on a literal buried in a `match` arm is a leniency nobody
/// finds again.
fn is_pre_split_holder(argv: &[String]) -> bool {
    argv.windows(2).any(|w| w[0] == "netns" && w[1] == "holder")
}

/// The argv of a live process, NUL-separated in `/proc/<pid>/cmdline`.
/// Which of the three infra processes `argv` is, if any.
///
/// The read-side counterpart of [`argv_matches`], for a caller that has an argv
/// and no claim to check it against — [`crate::gc`] scanning `/proc`. Sharing
/// the same matcher is what keeps the sweep and the teardown agreeing on what a
/// pin is, including the pre-split `netns holder` spelling.
pub(crate) fn argv_kind(argv: &[String]) -> Option<PidKind> {
    [PidKind::Pin, PidKind::Control, PidKind::Slirp]
        .into_iter()
        .find(|&kind| argv_matches(kind, argv))
}

/// The argv of a live process, NUL-separated in `/proc/<pid>/cmdline`.
pub(crate) fn proc_argv(pid: i32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        raw.split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect(),
    )
}

/// Sends `SIGTERM` to the pid in `path` **only if that pid is really the process
/// `kind` says it is AND was started by this state root**, and removes the
/// pidfile either way.
///
/// A mismatch means the pidfile is stale — the process died and something else
/// now holds its number. Removing the file is the correct cleanup; signalling it
/// would not be.
///
/// **The second half of that sentence is ACH-016, and it was measured, not
/// feared.** Two isolated roots on one uid, 2026-09-09: `holder.pid` of root A
/// made to name root B's live pin (which is what a pid wrap-around leaves
/// behind), then `delonix net netns down` from root A — B's pin took the
/// SIGTERM and B's node went `ingress DOWN — pin —`. The same run did it to B's
/// slirp. The argv could not have stopped either: every root on this uid runs a
/// pin spelled `delonix netns pin` and a `slirp4netns` spelled the same way.
fn kill_pidfile(path: &Path, kind: PidKind) {
    if let Some(pid) = read_pid(path) {
        let argv = if pid_alive(pid) { proc_argv(pid) } else { None };
        let ours = argv.as_deref().is_some_and(|a| proc_is_ours(kind, pid, a));
        if should_signal(kind, argv.as_deref(), ours) {
            // SAFETY: kill() with a pid confirmed alive AND confirmed ours.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
    let _ = std::fs::remove_file(path);
}

/// The whole decision of [`kill_pidfile`], as a PURE function of what `/proc`
/// said. `None` = the pid is gone. Split out so the recycled-pid case is covered
/// by a test that fails if the identity check is dropped — a test on
/// `argv_matches` alone would keep passing without it.
///
/// `ours` — [`proc_is_ours`]'s answer — is a SEPARATE argument for exactly that
/// reason, one level up: a signature taking only the argv could not express the
/// ACH-016 fix at all, because the argv of another root's pin is byte-for-byte
/// ours. Both halves are required, and the test that fails without the second
/// one is `another_roots_pin_never_takes_a_sigterm`.
fn should_signal(kind: PidKind, argv: Option<&[String]>, ours: bool) -> bool {
    ours && argv.is_some_and(|a| argv_matches(kind, a))
}

/// The pid in `path`, but ONLY when the live process wearing that number really
/// is the `kind` the pidfile claims. `None` covers all three ways a pidfile can
/// be a lie: no file, a number nothing is using, and a number something ELSE is
/// using.
///
/// This is the read-side twin of [`kill_pidfile`], and it exists because the two
/// halves were not written at the same time. `kill_pidfile` learned that a pid is
/// not an identity and started checking the argv before signalling. Every READ of
/// the same pidfiles kept the weaker test — `read_pid(..).filter(pid_alive)`,
/// which answers "is there *a* process with this number", a different question.
///
/// The read side is the one that matters more. Those pids are handed to
/// `nsenter -t <pid> -U -m -n`: a stale pidfile plus one pid wrap-around is
/// enough for `disable_ipv6_live`, `netns_names_live` and the rest to enter the
/// namespaces of an unrelated process. On a host with heavy container churn —
/// this one routinely runs pids past 300k, which is the same measurement that
/// motivated the kill-side guard — the recycled pid most often belongs to an
/// ordinary process sitting in the HOST namespaces, so the commands would take
/// effect there. Signalling the wrong process is loud; reconfiguring the host's
/// network while reporting success is not.
///
/// It also closes the zombie case for free. A child that died but was never
/// waited on keeps its `/proc/<pid>` directory, so `pid_alive` stays true for as
/// long as the parent lives; its `cmdline` is empty, so `argv_matches` correctly
/// calls it dead.
///
/// **The argv alone was not enough, and ACH-016 is the measurement of that.**
/// It answers "is this the right KIND of process", which stops a recycled pid
/// that landed on a browser — the case the paragraphs above were written for —
/// and stops nothing at all when it landed on ANOTHER STATE ROOT's process of
/// the same kind. Every root this user runs spawns a pin spelled `delonix netns
/// pin`; five were alive on this host while the fix was being written. Measured
/// on 2026-09-09 with two isolated roots: with root B's pin in root A's
/// `holder.pid`, `net netns up` from A read it as its own and started A's
/// control plane INSIDE B's namespaces (`net:[4026536584]`, the same inode as
/// B's pin), returning `rc=0`. So the read now demands the second question too —
/// [`proc_is_ours`] — and answers `None` when it cannot be proven.
fn read_pid_verified(kind: PidKind, path: &Path) -> Option<i32> {
    let pid = read_pid(path)?;
    if !pid_alive(pid) {
        return None;
    }
    let argv = proc_argv(pid).filter(|argv| argv_matches(kind, argv))?;
    proc_is_ours(kind, pid, &argv).then_some(pid)
}

/// The value of `key` in a NUL-separated `/proc/<pid>/environ` blob. PURE, so
/// the identity check that depends on it is testable without a process.
fn env_value(raw: &[u8], key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    raw.split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .find_map(|e| {
            String::from_utf8_lossy(e)
                .strip_prefix(&prefix)
                .map(str::to_owned)
        })
}

/// Whether a live process was started by **this** root — i.e. carries the two
/// variables `start_control`/`start_pin` pin explicitly on every child
/// (`DELONIX_ROOT` and `DELONIX_NET_RUNTIME_DIR`) and both match ours. PURE on
/// the environ blob for the same reason as [`should_signal`].
///
/// This is a stronger question than [`argv_matches`], and the difference is the
/// whole point of [`proc_is_ours`]: every root on this user runs a control
/// process — and a pin — with the SAME argv, so argv alone cannot tell one
/// root's from another's. Adopting the wrong one's namespaces, or entering them
/// to start a control plane, is the exact cross-root accident the guard in
/// `ensure_up_locked` exists to prevent (ACH-015 for the control plane,
/// ACH-016 for the pin and the slirp).
fn env_names_this_root(raw: &[u8], root: &Path, runtime: &Path) -> bool {
    env_value(raw, "DELONIX_ROOT").as_deref() == root.to_str()
        && env_value(raw, RUNTIME_DIR_ENV).as_deref() == runtime.to_str()
}

/// Whether a live process's environment PROVES it was started by this root.
///
/// [`env_names_this_root`] is the strict form and the usual answer. The second
/// clause is one documented exception, and it is there so this proof does not
/// silently break the in-place-upgrade recovery. `DELONIX_ROOT` has been pinned
/// on every child of this engine since its first commit — verified on this
/// host's production pin (pid 16634), started months ago by the installed
/// binary, which carries it although nobody exported it — but
/// `DELONIX_NET_RUNTIME_DIR` only exists since v0.34.2 (2026-07-27). A holder
/// older than that carries the first and not the second, spells itself `netns
/// holder`, and is EXACTLY the process [`stale_holder_message`] tells the
/// operator to remove with `net netns down`. Demanding a variable that build
/// never set would turn that recovery into a silent no-op — the same failure
/// mode [`argv_matches`] documents for the same recovery.
///
/// The exception costs nothing where it matters, because `DELONIX_ROOT` on its
/// own already separates two roots on one uid: the recycled pid ACH-016 is about
/// belongs to ANOTHER root's pin, and that pin names the other root here. The
/// runtime dir is a second, redundant witness — required of every process new
/// enough to carry it, never invented for one that is not. PURE.
fn env_proves_this_root(argv: &[String], raw: &[u8], root: &Path, runtime: &Path) -> bool {
    if env_names_this_root(raw, root, runtime) {
        return true;
    }
    is_pre_split_holder(argv)
        && env_value(raw, RUNTIME_DIR_ENV).is_none()
        && env_value(raw, "DELONIX_ROOT").as_deref() == root.to_str()
}

/// Whether a `slirp4netns` argv names one of OUR ingress api-sockets. PURE.
///
/// The slirp gets no environment of ours, so the environ proof above is not
/// available for it — measured on this host, 2026-09-09: the production ingress
/// slirp (pid 16689) carries not one `DELONIX_*` variable, while the pin beside
/// it (16634) carries both. The reason is in [`start_slirp`]: it is not our
/// binary and it is spawned with the caller's environment rather than a pinned
/// one, so it only has those variables when the operator happened to export
/// them.
///
/// What it does carry is the one thing WE choose in its argv: `--api-socket`,
/// whose path is derived from `DELONIX_ROOT` and is therefore per-root. That is
/// the same ownership token [`crate::Slirp::is_ours`] already uses for the
/// orphan reaper, and it is read here by the same parser so the two cannot
/// drift.
///
/// **Only the INGRESS sockets, not [`crate::slirp_container_sock`].** A
/// per-container slirp of ours is ours, but it is not the uplink; accepting it
/// here would let `ingress/slirp.pid` resolve to a container's slirp — the
/// teardown would kill that container's network and `ensure_up` would report an
/// uplink that does not exist.
fn slirp_argv_is_our_ingress(pid: i32, argv: &[String], sock: &Path, legacy: &Path) -> bool {
    let raw: Vec<&[u8]> = argv.iter().map(|s| s.as_bytes()).collect();
    crate::slirp_from_argv(pid, &raw)
        .and_then(|s| s.api_sock)
        .is_some_and(|p| p == sock || p == legacy)
}

/// Whether the live process `pid` is not merely the KIND its pidfile claims
/// ([`argv_matches`]) but also **this state root's** — the half that was
/// missing, and the whole of ACH-016.
///
/// The kind and the owner are two different questions and they are answered from
/// two different places, because the two processes carry two different tokens:
/// the pin and the control plane carry a pinned environment, the slirp carries
/// an api-socket path we chose. Asking each for what it actually has is why
/// there is a `match` here instead of one rule.
///
/// `/proc/<pid>/environ` is readable by the process's own uid, and every delonix
/// process on this path shares ours — including one inside its own user
/// namespace, since the environ read is `PTRACE_MODE_READ` and not an attach,
/// so Yama's descendant rule does not apply (verified live on the pin and the
/// slirp of both roots of the reproduction). A failure to read it is therefore
/// evidence of a process that is NOT ours, and is answered `false`: "cannot
/// prove it is ours" — never an assumption either way.
fn proc_is_ours(kind: PidKind, pid: i32, argv: &[String]) -> bool {
    match kind {
        PidKind::Slirp => {
            slirp_argv_is_our_ingress(pid, argv, &slirp_sock_path(), &legacy_slirp_sock_path())
        }
        PidKind::Pin | PidKind::Control => std::fs::read(format!("/proc/{pid}/environ"))
            .is_ok_and(|raw| env_proves_this_root(argv, &raw, &base_root(), &runtime_dir())),
    }
}

// ---- ingress nft (inside the infra netns) -----------------------------------

// ---- the two unconditional guards (reconciled, not built once) --------------
//
// `fwguard` and `dlxinput` are the holder's two UNCONDITIONAL denials: the first
// refuses cloud metadata and the host loopback as destinations, the second refuses
// new connections to the services the holder itself runs. Both have an escape hatch
// (`DELONIX_ALLOW_LINK_LOCAL` / `DELONIX_ALLOW_HOLDER_INGRESS`) that empties them.
//
// They used to be emitted ONLY by [`ingress_table_ruleset`], whose single production
// caller is `setup_infra_netns` — and the reattach path never reloads that ruleset,
// deliberately (re-applying it re-appends the dispatch rules; it has no `flush`). So a
// node whose infra came up ONCE with an escape hatch set kept the emptied chain for the
// whole life of the pin, which by design never restarts: every later invocation
// WITHOUT the variable reattached to the weakened table and repaired nothing, and
// nothing anywhere said so.
//
// That is the same bug the dispatch had ([`ensure_fw_dispatch_current`]) and the same
// one the private-egress guard was built to avoid ([`ensure_private_egress_guard_current`]).
// The fix has the same shape: ONE source of truth for the rule text, a pure renderer
// that flushes and refills in a single transaction, and a reconciler that runs on the
// paths every workload attach takes.

/// Name of the guard chain that holds the unconditional destination denials.
pub const FWGUARD_CHAIN: &str = "fwguard";
/// Before everything: `fwprivate` (-15), `fwdeny` (-10), the per-container dispatch
/// (-6/-5) and the default policy (0). A denial here cannot be reached around.
pub const FWGUARD_PRIORITY: i32 = -20;
/// Name of the chain that governs traffic addressed TO the holder itself.
pub const DLXINPUT_CHAIN: &str = "dlxinput";
/// The `input` hook has no other chain of ours, so the priority is not load-bearing.
pub const DLXINPUT_PRIORITY: i32 = 0;

/// Is the link-local/loopback denial opted OUT of? Warns when it is.
fn allow_link_local() -> bool {
    let on = std::env::var("DELONIX_ALLOW_LINK_LOCAL").ok().as_deref() == Some("1");
    if on {
        tracing::warn!(
            "SECURITY WARNING — DELONIX_ALLOW_LINK_LOCAL=1: containers may reach \
             169.254.0.0/16 (cloud metadata / instance credentials) and the host loopback. \
             For debugging only — do NOT use in production."
        );
    }
    on
}

/// Is the holder's own-services denial opted OUT of? Warns when it is.
fn allow_holder_ingress() -> bool {
    let on = std::env::var("DELONIX_ALLOW_HOLDER_INGRESS")
        .ok()
        .as_deref()
        == Some("1");
    if on {
        tracing::warn!(
            "SECURITY WARNING — DELONIX_ALLOW_HOLDER_INGRESS=1: containers may reach the \
             services the holder exposes (the L7 proxy, the internal DNS). Through the proxy \
             a container reaches ANY registered backend, in ANY namespace, past that \
             backend's own ingress policy. For debugging only — do NOT use in production."
        );
    }
    on
}

/// The rules of `fwguard`, as the environment asks for them.
fn fwguard_rules() -> Vec<String> {
    fwguard_rules_for(allow_link_local(), ipv6_enabled())
}

/// [`fwguard_rules`] with the decision passed in. PURE — the whole policy is in the
/// return value, so both directions are testable without touching the environment
/// (which is also why this is not one function with an env read inside: the
/// process-wide environment is shared by the test battery, see `crate::testenv`).
///
///   169.254.0.0/16 — cloud metadata (`169.254.169.254`). On a cloud host this is the
///     instance's credentials endpoint, one HTTP GET away from any container. THIS
///     CHAIN IS THE ONLY THING REFUSING IT — unlike the loopback below, there is no
///     second layer anywhere.
///   127.0.0.0/8 — the host's own loopback. Also unreachable because `slirp4netns`
///     runs with `--disable-host-loopback` (hardcoded in [`start_slirp`] and in
///     `crate::slirp_attach`), but that is one flag in one spawn path away from
///     regressing, and this costs one rule.
///
/// When `ipv6` is on (the default since ADR-0082 phase 4 — `DELONIX_DISABLE_IPV6=1`
/// is the only thing that turns it off), the SAME two destinations have v6 forms that
/// a container reaches just as easily, and the v4 rules above do nothing for them:
///
///   `fd00:ec2::254` — the cloud instance's metadata/credentials endpoint over IPv6
///     (AWS IMDS; the ULA a container routes to through the ingress). Left open it is
///     the v6 twin of 169.254.169.254: one HTTP GET from any container to the
///     instance's credentials, and THIS CHAIN is again the only thing refusing it.
///   `::1` — the host's own v6 loopback, the twin of 127.0.0.0/8, blocked for the
///     same defense-in-depth reason (slirp's `--disable-host-loopback` covers it too,
///     but one spawn-path flag away from regressing).
///
/// IPv6 link-local (`fe80::/10`) is deliberately NOT refused here: it is never routed
/// through `forward` (it is on-link, delivered locally), so a drop would be a no-op,
/// and the anti-spoof (`dlxspoof`) is what governs a container's own link-local use.
fn fwguard_rules_for(allow_link_local: bool, ipv6: bool) -> Vec<String> {
    if allow_link_local {
        return Vec::new();
    }
    let mut rules = vec![
        "ip daddr 169.254.0.0/16 counter drop".to_string(),
        "ip daddr 127.0.0.0/8 counter drop".to_string(),
    ];
    if ipv6 {
        rules.push("ip6 daddr fd00:ec2::254 counter drop".to_string());
        rules.push("ip6 daddr ::1 counter drop".to_string());
    }
    rules
}

/// The rules of `dlxinput`, as the environment asks for them.
fn dlxinput_rules() -> Vec<String> {
    // No overlay peer yet: `apply_unconditional_guards` admits them right after
    // the table is built, and until then none is.
    dlxinput_rules_for(allow_holder_ingress(), &BTreeMap::new())
}

/// Who may send into each overlay, from this node's network records. A store
/// that cannot be read admits nobody: the overlay stops, and nothing opens.
fn overlay_members() -> BTreeMap<u32, BTreeSet<Ipv4Addr>> {
    crate::overlay::members(&recorded_networks())
}

/// The MTU of every bridge that has one of its own (ADR-0154 D6).
fn overlay_mtus() -> BTreeMap<String, u32> {
    crate::overlay::mtus(&recorded_networks())
}

/// This node's network records; none, said aloud, when they cannot be read.
fn recorded_networks() -> Vec<crate::Network> {
    let root = base_root();
    if !root.join("networks").is_dir() {
        return Vec::new();
    }
    crate::NetworkStore::open(&root)
        .and_then(|s| s.list())
        .unwrap_or_else(|e| {
            tracing::warn!("no overlay peer is admitted: the network records are unreadable: {e}");
            Vec::new()
        })
}

/// [`dlxinput_rules`] with the decision passed in. PURE, same reason as
/// [`fwguard_rules_for`].
///
/// Every policy chain of this table hangs off `forward`, and traffic addressed TO the
/// holder never goes through `forward` — it goes through `input`, which had no chain at
/// all. That was a whole side of the node with no policy on it, and it was exploitable:
/// the L7 proxy listens in this netns, so any container could reach it on its bridge
/// gateway and be relayed to ANY registered backend — across namespaces, and past an
/// `ingress policy deny` on the backend (both measured; the proxy→backend leg
/// originates here, so it never meets `fwout`/`fwcont` either). See
/// `docs/discovery/46_GAPS_ENCONTRADOS.md` §4.2.
///
/// The allowlist is what a container legitimately needs FROM the holder and nothing
/// else: the internal DNS, DHCP (the VM leases), ICMP for diagnostics, and the return
/// traffic of anything the holder itself opened. `tap0` is the host→slirp→holder path,
/// which is the whole point of an ingress, so it stays open.
///
/// Deliberately keyed on what is ALLOWED, not on the proxy's ports: the listeners are
/// dynamic (`kind: HTTPRoute` declares its own) and enumerating ports would have to be
/// kept in sync with a moving target — and would leave every FUTURE holder-resident
/// listener exposed by default, which is the same shape of gap this closes.
fn dlxinput_rules_for(
    allow_holder_ingress: bool,
    members: &BTreeMap<u32, BTreeSet<Ipv4Addr>>,
) -> Vec<String> {
    // The encrypted overlays' VXLAN comes in over the node's one tunnel
    // (ADR-0154): a peer may send only into the networks that name it.
    // WireGuard has already tied the source address to the peer's key, so the
    // pair (address, VNI) cannot be forged. `@th,96,24` is the VNI: 64 bits of
    // UDP header, 32 of VXLAN flags, then its 24.
    //
    // FIRST, before the conntrack accept: no state may admit what this refuses.
    // Then a refusal of its own, which the escape hatch below does not lift.
    let mut rules: Vec<String> = members
        .iter()
        .map(|(vni, from)| {
            let from: Vec<String> = from.iter().map(ToString::to_string).collect();
            format!(
                "iifname \"wgo*\" udp dport 4789 @th,96,24 {vni} ip saddr {{ {} }} accept",
                from.join(", ")
            )
        })
        .collect();
    rules.push("iifname \"wgo*\" udp dport 4789 counter drop".into());
    let rest = [
        "ct state established,related accept",
        "iifname \"lo\" accept",
        "iifname \"tap0\" accept",
        "udp dport { 53, 67, 68 } accept",
        "tcp dport 53 accept",
        "meta l4proto icmp accept",
    ];
    rules.extend(rest.iter().map(|r| r.to_string()));
    if !allow_holder_ingress {
        rules.push("ct state new counter drop".to_string());
    }
    rules
}

/// Rules as the BODY of a chain inside a `table` block — the shape
/// [`ingress_table_ruleset`] interpolates. Empty for no rules, never a stray newline.
fn indent_chain_body(rules: &[String]) -> String {
    rules.iter().map(|r| format!("\x20\x20 {r}\n")).collect()
}

/// One `nft -f` transaction that brings `fwguard` and `dlxinput` to the shape the
/// environment asks for, whatever shape they held.
///
/// Idempotent and atomic, exactly like [`render_private_egress`]: each chain is created
/// if missing (a table built by an older holder may have neither), flushed and refilled
/// in the same transaction, so no packet ever sees a chain half-written and running it
/// twice changes nothing. Creating the chain with its hook and priority is what makes
/// this safe to run against a table that predates either chain.
pub fn unconditional_guards_script() -> String {
    unconditional_guards_script_for(
        allow_link_local(),
        allow_holder_ingress(),
        ipv6_enabled(),
        &overlay_members(),
    )
}

/// [`unconditional_guards_script`] with all decisions passed in. PURE.
pub fn unconditional_guards_script_for(
    allow_link_local: bool,
    allow_holder_ingress: bool,
    ipv6: bool,
    members: &BTreeMap<u32, BTreeSet<Ipv4Addr>>,
) -> String {
    let t = INGRESS_TABLE;
    let mut s = String::new();
    for (chain, prio, hook, rules) in [
        (
            FWGUARD_CHAIN,
            FWGUARD_PRIORITY,
            "forward",
            fwguard_rules_for(allow_link_local, ipv6),
        ),
        (
            DLXINPUT_CHAIN,
            DLXINPUT_PRIORITY,
            "input",
            dlxinput_rules_for(allow_holder_ingress, members),
        ),
    ] {
        s.push_str(&format!(
            "add chain {INGRESS_FAMILY} {t} {chain} {{ type filter hook {hook} priority {prio}; }}\n\
             flush chain {INGRESS_FAMILY} {t} {chain}\n"
        ));
        for r in rules {
            s.push_str(&format!("add rule {INGRESS_FAMILY} {t} {chain} {r}\n"));
        }
    }
    s
}

/// Where [`ensure_unconditional_guards_current`] records the guards a pin is running.
fn unconditional_guards_marker(pin: i32) -> PathBuf {
    ingress_dir().join(format!("guards.{pin}"))
}

/// Holder side: enforces the guards in THIS netns and stamps the pin. Run by a control
/// plane of this binary when it builds or reattaches to the infra netns.
///
/// `?` for the same reason as the private-egress guard: a control plane that cannot put
/// the unconditional denials in force must not come up announcing a working firewall.
fn apply_unconditional_guards() -> Result<()> {
    let script = unconditional_guards_script();
    apply_nft_stdin(&script)?;
    if let Some(pin) = read_pid_verified(PidKind::Pin, &holder_pid_path()) {
        // Best effort: without the stamp the host side applies it again, idempotently.
        let _ = std::fs::write(unconditional_guards_marker(pin), script_stamp(&script));
    }
    Ok(())
}

/// Host side: brings the RUNNING holder's guards to what the environment asks for, from
/// the host, the way [`ensure_fw_dispatch_current`] migrates the dispatch — so it also
/// reaches a control plane started by an older binary, which is the case that matters
/// (the pin never restarts, so an escape hatch set once would otherwise hold forever).
///
/// A stamp per pin keeps it to one `nft -f` per CHANGE: the common invocation, with no
/// hatch set and a holder already in that shape, does no work at all. When the stamp
/// does not match — the first call after a weakened bring-up — the chain is repaired.
///
/// A failure is an error, never a warning: a node running without its unconditional
/// denials is the hole this exists to close.
pub fn ensure_unconditional_guards_current() -> Result<()> {
    let Some(pin) = read_pid_verified(PidKind::Pin, &holder_pid_path()) else {
        return Ok(()); // no holder: the next one is built with the guards
    };
    let script = unconditional_guards_script();
    let stamp = script_stamp(&script);
    let marker = unconditional_guards_marker(pin);
    if std::fs::read_to_string(&marker).ok().as_deref() == Some(stamp.as_str()) {
        return Ok(());
    }
    // Inside the pin's user namespace already: see `ensure_fw_dispatch_current`.
    if same_user_namespace(pin) {
        return Ok(());
    }
    nft_in_pin(pin, &script).map_err(|why| Error::Command {
        context: "ingress guards",
        message: format!(
            "could not apply the holder's unconditional denials (pin {pin}): {why}. \
             Containers may reach 169.254.0.0/16 (cloud metadata) and the services the \
             holder itself exposes until it is applied"
        ),
    })?;
    let _ = std::fs::write(&marker, stamp);
    Ok(())
}

/// The ingress's BASE `nft` *ruleset*: `pre` chain (DNAT of published ports),
/// `post` (tap0 masquerade) and `fwd` (forward FILTER — the ONLY place of the
/// parameterizable firewall, with per-container chains called by jump). PURE.
pub fn ingress_table_ruleset() -> String {
    // DEFAULT-DENY on the forward (Group B). The dynamic DROPS (anti-spoof, isolation,
    // egress, egress-net, l4guard, per-container fw) live in the `fwdeny` chain
    // (priority -10, runs BEFORE) — so a specific `drop`/`accept` always wins
    // over the default. The `forward` (priority 0) allows returns + egress +
    // inbound + **same network** (intra-bridge `delonix0`); the rest falls into the `policy drop`.
    //
    // WHERE THE PER-CONTAINER FIREWALL IS DISPATCHED: two base chains of its own,
    // `fwout` (priority -6, by SOURCE) and `fwcont` (-5, by DESTINATION), between
    // `fwdeny` (-10) and `forward` (0) — see [`fw_dispatch_chains`] for why it takes
    // two. Deliberately NOT in `fwdeny`: the dispatch rules would be appended among
    // the network-wide egress rules, and their relative order would then depend on
    // the ORDER OF EVENTS (which command ran first), not on intent. Placing them in
    // their own chains makes precedence a property of the design — network-level
    // egress policy is evaluated first and stays authoritative, per-container rules
    // apply within it. An `accept` in `fwdeny` is not terminal across base chains,
    // so a network-level accept never bypasses the container's own firewall.
    //
    // INTRA-NETWORK: with `br_netfilter` (bridge-nf-call-iptables=1) the traffic between
    // containers on the SAME bridge traverses the forward and would fall into the drop → apps
    // wouldn't reach their services/addons on the same network. We accept `delonix0↔delonix0`
    // (Docker user-network/k8s model: same network communicates; crossing networks is dropped by
    // the inter-bridge `fwdeny`). Intra-network micro-segmentation is done with `kind:NetworkPolicy`
    // (P12), whose rules go into the `fwdeny` (run first, pre-empt this accept).
    // Instant rollback: DELONIX_FORWARD_POLICY=accept → back to default-allow.
    let policy = if std::env::var("DELONIX_FORWARD_POLICY").ok().as_deref() == Some("accept") {
        // NET-03: the opt-out reverts the default-deny — don't leave this silent.
        tracing::warn!(
            "SECURITY WARNING — DELONIX_FORWARD_POLICY=accept: the ingress netns forward \
             reverts to default-ALLOW (no `policy drop`). For debugging only — do NOT use in production."
        );
        ""
    } else {
        " policy drop;"
    };
    // RF-NET-02 — destinations that are denied REGARDLESS of the declared policy, in
    // their own base chain at priority -20, so they are evaluated before `fwdeny`
    // (-10), before the per-container chains (-5) and before the default policy (0).
    // A user rule cannot reach in front of them; only the opt-in below removes them.
    //
    //   169.254.0.0/16 — cloud metadata (`169.254.169.254`). On a cloud host this is
    //     the instance's credentials endpoint, one HTTP GET away from any container.
    //     Measured on this workstation: nothing answers, because nothing is listening
    //     — NOT because anything blocked it. There was no denial anywhere in the tree.
    //   127.0.0.0/8 — the host's own loopback. Already unreachable in practice because
    //     `slirp4netns` runs with `--disable-host-loopback` (verified live: `Network is
    //     unreachable`), but that is one flag in one spawn path away from regressing,
    //     and this costs one rule.
    //
    // IPv6 link-local (`fe80::/10`) is covered by the v6 refusal instead — there are no
    // v6 addresses to filter, see `ipv6_enabled`.
    //
    // NOT covered here, and deliberately so: the management sockets. `serve api`,
    // `serve cri` and `serve docker-api` all default to UNIX sockets, not TCP
    // (`unix:///run/delonix-*.sock`), so there is no address for a container to reach.
    //
    // Private address space (RFC 1918, CGNAT) reached through the uplink is not here
    // either: refusing it is the node's own policy decision, not an unconditional
    // denial, so it lives in its own chain (see [`private_egress_guard_script`]),
    // declared empty here and filled from the guard the node has recorded.
    //
    // The services the holder itself exposes ARE covered now, by `dlxinput` below —
    // this comment used to record that as a follow-up, and the follow-up turned out to be
    // an exploitable bypass (measured, see `docs/discovery/46_GAPS_ENCONTRADOS.md` §4.2).
    // The rules themselves live in [`fwguard_rules`], which this shares with
    // [`unconditional_guards_script`] — the base ruleset is loaded once, the guard is
    // reconciled on every `ensure_up`, and two copies of the rule text would drift.
    let guard = indent_chain_body(&fwguard_rules());
    // `dlxinput` — the holder's OWN services are not reachable from a container.
    //
    // Every policy chain in this table hangs off `forward`, and traffic addressed TO the
    // holder never goes through `forward` — it goes through `input`, which had no chain at
    // all. That is a whole side of the node with no policy on it, and it was exploitable:
    // the L7 proxy listens in this netns, so any container could reach it on its bridge
    // gateway and be relayed to ANY registered backend — across namespaces, and past a
    // `ingress policy deny` on the backend (both measured; the proxy→backend leg originates
    // here, so it never meets `fwout`/`fwcont` either).
    //
    // The allowlist is what a container legitimately needs FROM the holder, and nothing
    // else: the internal DNS, DHCP (the VM leases), ICMP for diagnostics, and the return
    // traffic of anything the holder itself opened. `tap0` is the host→slirp→holder path,
    // which is the whole point of an ingress, so it stays open.
    //
    // Deliberately keyed on what is ALLOWED, not on the proxy's ports: the listeners are
    // dynamic (`kind: HTTPRoute` declares its own) and this chain is built once at
    // `ensure_up`, long before any proxy exists. Enumerating ports would have to be kept in
    // sync with a moving target — and would leave every FUTURE holder-resident listener
    // exposed by default, which is the same shape of gap being closed here.
    // Whole chain, allowlist included, from [`dlxinput_rules`] — same single source of
    // truth as the guard above, and for the same reason: the reconciler FLUSHES this
    // chain and refills it, so it needs every rule, not just the conditional tail.
    let holder_input = indent_chain_body(&dlxinput_rules());
    let render_dispatch = |chains: [(&'static str, i32, String); 2]| -> String {
        chains
            .iter()
            .map(|(chain, prio, rule)| {
                format!(
                    "\x20 chain {chain} {{ type filter hook forward priority {prio};\n\
                     \x20\x20 {rule}\n\
                     \x20 }}\n"
                )
            })
            .collect()
    };
    let dispatch = render_dispatch(fw_dispatch_chains());
    // ADR-0082 phase 4 — the IPv6 twin of the dispatch, in the same dual-family
    // table and LIVE: `@fwmap6` is filled from the ULA IPAM, so these govern
    // forwarded v6 exactly as the v4 dispatch governs v4 (off only under
    // `DELONIX_DISABLE_IPV6`, where the v6 refusal drops forwarded v6 instead).
    let dispatch6 = render_dispatch(fw_dispatch_chains_v6());
    format!(
        "table {INGRESS_FAMILY} {INGRESS_TABLE} {{\n\
         \x20 set {DLXALL_SET} {{ type ipv4_addr; }}\n\
         \x20 map {FWMAP} {{ type ipv4_addr : verdict; }}\n\
         \x20 set {DLXALL6_SET} {{ type ipv6_addr; }}\n\
         \x20 map {FWMAP6} {{ type ipv6_addr : verdict; }}\n\
         \x20 set {DLXBR_SET} {{ type ifname; }}\n\
         \x20 map {NETPAIR_MAP} {{ type ifname . ifname : verdict; counter; }}\n\
         \x20 chain {FWGUARD_CHAIN} {{ type filter hook forward priority {FWGUARD_PRIORITY};\n\
         {guard}\
         \x20 }}\n\
         \x20 chain {PRIVATE_EGRESS_CHAIN} {{ type filter hook forward priority {PRIVATE_EGRESS_PRIORITY};\n\
         \x20 }}\n\
         {dispatch}\
         {dispatch6}\
         \x20 chain pre {{ type nat hook prerouting priority -100; }}\n\
         \x20 chain post {{ type nat hook postrouting priority 100; oifname \"tap0\" masquerade; }}\n\
         \x20 chain fwdeny {{ type filter hook forward priority -10;\n\
         \x20\x20 ct state established,related accept\n\
         \x20\x20 iifname . oifname vmap @{NETPAIR_MAP}\n\
         \x20\x20 iifname @{DLXBR_SET} oifname @{DLXBR_SET} counter drop\n\
         \x20 }}\n\
         \x20 chain {DLXINPUT_CHAIN} {{ type filter hook input priority {DLXINPUT_PRIORITY};\n\
         {holder_input}\
         \x20 }}\n\
         \x20 chain forward {{ type filter hook forward priority 0;{policy}\n\
         \x20\x20 ct state established,related accept\n\
         \x20\x20 ct state invalid drop\n\
         \x20\x20 oifname \"tap0\" accept\n\
         \x20\x20 iifname \"tap0\" accept\n\
         \x20\x20 iifname \"delonix0\" oifname \"delonix0\" accept\n\
         \x20\x20 iifname . oifname vmap @{NETPAIR_MAP}\n\
         \x20 }}\n\
         }}\n"
    )
}

/// The per-container firewall dispatch, as `(base chain, priority, rule)` — one
/// base chain per DIRECTION, the SOURCE's first.
///
/// **It used to be ONE base chain** (`fwcont`) with `ip daddr vmap @fwmap` and then
/// `ip saddr vmap @fwmap`. The map's elements are `jump fw<hash>`, and an `accept`
/// inside a jumped-to chain is terminal for the BASE chain that jumped: when the
/// DESTINATION's chain accepted (same namespace, a Dependency, an `ingress allow`),
/// the packet left `fwcont` right there and the SOURCE's chain was never walked. An
/// `egress policy deny` or `egress deny` was silently void towards every destination
/// that accepted the source — measured live (NaaS audit P0-1): A with `egress policy
/// deny` pinged B in its namespace 3/3, the drop in A's chain counted 0 packets and
/// the namespace accept in B's counted 2.
///
/// Two base chains fix that without a second lookup structure: across base chains
/// an `accept` only ends ITS chain and the packet goes on to the next priority,
/// while a `drop` is final everywhere. So the source decides first (`fwout`, -6) and
/// the destination still decides after (`fwcont`, -5) — a flow needs BOTH to let it
/// through. Each direction stays one hashed lookup in the same `@fwmap`, however many
/// containers there are. The per-container chain body is unchanged: every rule in it
/// is anchored on `ip saddr <own-ip>` or `ip daddr <own-ip>`, so walking the chain
/// from the "wrong" direction matches only the stateful prologue, which accepts
/// exactly what the other direction would have accepted anyway.
///
/// `fwcont` keeps its name so a table created by an older holder is MIGRATED in place
/// ([`fw_dispatch_migration_script`]) rather than left with a second, duplicate
/// destination dispatch.
pub fn fw_dispatch_chains() -> [(&'static str, i32, String); 2] {
    [
        ("fwout", -6, format!("ip saddr vmap @{FWMAP}")),
        ("fwcont", -5, format!("ip daddr vmap @{FWMAP}")),
    ]
}

/// The IPv6 twin of [`fw_dispatch_chains`] — LIVE since ADR-0082 phase 4 in the
/// dual-family table. Same source-before-destination split as the v4 dispatch (so
/// the P0-1 fix holds for v6 too), but at priorities of its OWN: the two families
/// never share a forward-hook priority, because equal priorities have no defined
/// order between chains. `@fwmap6` is filled from the ULA IPAM, so these govern
/// forwarded v6 the way the v4 dispatch governs v4. Only with v6 OFF
/// (`DELONIX_DISABLE_IPV6`) does `ingress_v6_refusal_ruleset` drop forwarded v6 at
/// -10, before these at -8/-7, leaving them to govern nothing.
pub fn fw_dispatch_chains_v6() -> [(&'static str, i32, String); 2] {
    [
        ("fwout6", -8, format!("ip6 saddr vmap @{FWMAP6}")),
        ("fwcont6", -7, format!("ip6 daddr vmap @{FWMAP6}")),
    ]
}

/// One `nft -f` transaction that brings the dispatch of an EXISTING `dlxing` table to
/// the shape of [`fw_dispatch_chains`], whatever shape it had.
///
/// Needed because the base ruleset is only loaded when the infra netns is BUILT: a
/// control plane restarted by a newer binary reattaches to the table an older one
/// created — which still has the single `fwcont` with both lookups, i.e. still the
/// P0-1 bypass. Flushing and re-adding both chains in one transaction is idempotent
/// (the second run changes nothing) and atomic (no packet ever sees the table with
/// no dispatch), and it never touches the per-container chains or `@fwmap`, so every
/// container keeps its firewall across the migration.
pub fn fw_dispatch_migration_script() -> String {
    let mut s = format!(
        "add map {INGRESS_FAMILY} {INGRESS_TABLE} {FWMAP} {{ type ipv4_addr : verdict; }}\n"
    );
    for (chain, prio, _) in fw_dispatch_chains() {
        s.push_str(&format!(
            "add chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain} {{ type filter hook forward priority {prio}; }}\n\
             flush chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain}\n"
        ));
    }
    for (chain, _, rule) in fw_dispatch_chains() {
        s.push_str(&format!(
            "add rule {INGRESS_FAMILY} {INGRESS_TABLE} {chain} {rule}\n"
        ));
    }
    s
}

/// Brings the firewall dispatch of the RUNNING holder to [`fw_dispatch_chains`],
/// once per pin, from the host.
///
/// [`fw_dispatch_migration_script`] used to run only when the control plane
/// started (`reattach_or_setup_infra_netns`). An in-place upgrade leaves the old
/// control running, so the old single-chain dispatch — the P0-1 bypass, where the
/// destination's accept skipped the source's egress rules — stayed in force, with
/// nothing saying so, until someone killed the control by hand (NaaS S1 review, A1).
/// This enters the pin's user and network namespaces with `nsenter`, the way
/// [`disable_ipv6_live`] reconfigures an old holder it cannot ask, so it works
/// whatever binary the control came from.
///
/// Called on the paths every network change takes ([`ensure_up`] with the infra
/// already up, [`apply_firewall_all`]). A marker per pin pid keeps it to one `nft -f`
/// per holder lifetime; a new pin gets a new marker, and the script is idempotent
/// anyway. A failure is an error, never a warning: leaving the old dispatch in place
/// means every egress policy on the node is silently void.
pub fn ensure_fw_dispatch_current() -> Result<()> {
    let Some(pin) = read_pid_verified(PidKind::Pin, &holder_pid_path()) else {
        return Ok(()); // no holder: the next one is built with the new dispatch
    };
    let marker = fw_dispatch_marker(pin);
    if marker.exists() {
        return Ok(());
    }
    // Already INSIDE the pin's user namespace — the second pass of a `run --net`
    // re-exec, the control itself: `nsenter -U` into the namespace we are in is
    // EINVAL, and it is not needed. Every path that reaches here from inside was
    // preceded by one from the host (the attach that created the netns), and a
    // control started by this binary writes the marker itself.
    if same_user_namespace(pin) {
        return Ok(());
    }
    nft_in_pin(pin, &fw_dispatch_migration_script()).map_err(|why| Error::Command {
        context: "firewall dispatch migration",
        message: format!(
            "the running holder (pin {pin}) still has the old firewall dispatch, where a \
             destination's accept skips the source's egress rules, and migrating it failed: \
             {why}. Egress policies are NOT enforced until it is migrated: restart only the \
             control plane (`delonix net netns status`, kill the control pid, then \
             `delonix net netns up`)"
        ),
    })?;
    // Best effort: without the marker the next call migrates again, which is
    // idempotent — a cost, never a hole.
    let _ = std::fs::write(&marker, b"2\n");
    Ok(())
}

/// Runs `script` through `nft -f -` inside the pin's user and network namespaces
/// ([`fw_dispatch_nsenter_args`]), from the host. Works whatever binary started the
/// running control plane, which is the point: it is how an in-place upgrade reaches
/// a holder that predates the change. The error is the reason, for the caller to
/// put in its own context.
fn nft_in_pin(pin: i32, script: &str) -> std::result::Result<(), String> {
    use std::io::Write;
    let pin_s = pin.to_string();
    let mut child = Command::new("nsenter")
        .args(fw_dispatch_nsenter_args(&pin_s))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(())
}

/// Where [`ensure_fw_dispatch_current`] records that a pin's dispatch is current.
fn fw_dispatch_marker(pin: i32) -> PathBuf {
    ingress_dir().join(format!("fw-dispatch-v2.{pin}"))
}

/// Written by a control plane of THIS binary once it has built or migrated the
/// dispatch, so the host side never enters the namespaces for a pin whose control
/// already did the work. Best effort for the same reason as the host-side marker.
fn mark_fw_dispatch_current() {
    if let Some(pin) = read_pid_verified(PidKind::Pin, &holder_pid_path()) {
        let _ = std::fs::write(fw_dispatch_marker(pin), b"2\n");
    }
}

/// `true` when this process already lives in `pin`'s user namespace.
fn same_user_namespace(pin: i32) -> bool {
    match (
        std::fs::read_link("/proc/self/ns/user"),
        std::fs::read_link(format!("/proc/{pin}/ns/user")),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// `nsenter` arguments that run `nft -f -` in the pin's user and network
/// namespaces. Pure, so the invocation is testable without a holder.
pub fn fw_dispatch_nsenter_args(pin: &str) -> Vec<String> {
    [
        "-t",
        pin,
        "-U",
        "-n",
        "--preserve-credentials",
        "--",
        "nft",
        "-f",
        "-",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

// ---- private-egress guard (RFC 1918 / CGNAT through the uplink) -------------
//
// A workload on an engine network reaches the outside world through ONE door: the
// holder's uplink, the `tap0` side of the single slirp, which connects from the host.
// Whatever the host can reach, the workload could reach — the host's LAN, the node's
// own management services, its neighbours. `fwguard` closes link-local and loopback
// unconditionally; private address space is different, because plenty of nodes have
// legitimate private upstreams, so refusing it is the NODE's decision, recorded once
// and enforced here for every workload behind the uplink.
//
// The workload's own network and every network routed to it on this node are never
// matched, and that is structural, not an exception list: traffic between bridges of
// the holder leaves by a bridge, never by the uplink (the isolation between networks is
// the `@netpair` drop in `fwdeny`, unchanged). An overlay leaves by its own device, and
// its encapsulated packets are the holder's own output, not forwarded traffic.

/// The forward base chain that holds the private-egress guard.
pub const PRIVATE_EGRESS_CHAIN: &str = "fwprivate";
/// After `fwguard` (-20), whose denials are unconditional, and BEFORE `fwdeny` (-10),
/// where a network's own egress policy lives. A `drop` here is final in every later
/// chain, so neither a network's `allowlist:` nor a workload's `egress allow` can
/// reopen a range the node refuses; an `accept` here only ends THIS chain, so a
/// destination the node grants is still subject to both.
pub const PRIVATE_EGRESS_PRIORITY: i32 = -15;
/// The holder's side of the single slirp: everything that leaves the node, and
/// nothing that stays on it.
const UPLINK: &str = "tap0";
/// Destinations the guard refuses: RFC 1918 and shared address space (RFC 6598).
/// Link-local and loopback are not repeated here, `fwguard` already denies them. The
/// slirp's own network ([`INFRA_TAP_SUBNET`]) falls inside `10.0.0.0/8`, and that is
/// intended: its gateway and resolver ARE the host.
pub const PRIVATE_EGRESS_DESTINATIONS: [&str; 4] = [
    "10.0.0.0/8",
    "100.64.0.0/10",
    "172.16.0.0/12",
    "192.168.0.0/16",
];
/// The IPv6 half: unique local addresses (RFC 4193) and the deprecated
/// site-local range still found on old LANs. Since ADR-0082 the uplink carries
/// v6 (`--enable-ipv6`), and with only the v4 list a workload reached the
/// host's private v6 networks through a guard that read as on (2026-12-02
/// production review). The grants are v4 prefixes, so nothing reopens these.
pub const PRIVATE_EGRESS_DESTINATIONS_V6: [&str; 2] = ["fc00::/7", "fec0::/10"];

/// What the guard does with a NEW connection to private address space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrivateEgressMode {
    /// No guard: the chain stays empty and the node behaves as it always did.
    #[default]
    Off,
    /// Counted and let through — for rolling the guard out before it bites. The
    /// counter on the rule says how much would have been refused.
    Warn,
    /// Dropped.
    Deny,
}

/// The node's private-egress guard, as recorded for the holder to enforce.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrivateEgressGuard {
    #[serde(default)]
    pub mode: PrivateEgressMode,
    /// Private destinations still reachable while the guard is on (a resolver, a
    /// gateway, a registry the node depends on). Canonical `a.b.c.d/len`.
    #[serde(default)]
    pub allowed: Vec<String>,
}

/// A canonical `a.b.c.d/len` — four octets, host bits clear, no padding — parsed.
/// `None` for anything else, including a bare address and the legacy two-octet form
/// [`crate::Cidr::parse`] also accepts. Canonical so that what is written is exactly
/// what is enforced: a typo never widens into a different prefix.
pub fn canonical_ipv4_prefix(s: &str) -> Option<crate::Cidr> {
    let (addr, len) = s.split_once('/')?;
    if addr.split('.').count() != 4 || len.is_empty() || !len.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let c = crate::Cidr::parse(s)?;
    (format!("{}/{}", crate::Cidr::fmt_u32(c.base), c.len) == s).then_some(c)
}

/// One `nft -f` transaction that brings the guard chain to `g`, whatever it held.
/// PURE — the whole policy is in the text, so it is testable without a holder.
///
/// Idempotent and atomic: the chain is created if missing (a table built by an older
/// holder has none), flushed and refilled in the same transaction, so no packet ever
/// sees it half-written and running it twice changes nothing. A grant that is not a
/// canonical prefix is refused here, before anything reaches `nft`.
pub fn private_egress_guard_script(g: &PrivateEgressGuard) -> Result<String> {
    let mut allowed = Vec::with_capacity(g.allowed.len());
    for p in &g.allowed {
        let Some(c) = canonical_ipv4_prefix(p) else {
            return Err(Error::InvalidEgressPolicy(format!(
                "private egress grant {p:?}: not a canonical a.b.c.d/len prefix"
            )));
        };
        allowed.push(c);
    }
    Ok(render_private_egress(g.mode, &allowed))
}

/// [`private_egress_guard_script`] over grants already validated. Infallible, so the
/// fail-closed path can never fail to produce a script.
fn render_private_egress(mode: PrivateEgressMode, allowed: &[crate::Cidr]) -> String {
    let t = INGRESS_TABLE;
    let c = PRIVATE_EGRESS_CHAIN;
    let mut s = format!(
        "add chain {INGRESS_FAMILY} {t} {c} {{ type filter hook forward priority {PRIVATE_EGRESS_PRIORITY}; }}\n\
         flush chain {INGRESS_FAMILY} {t} {c}\n"
    );
    let verdict = match mode {
        PrivateEgressMode::Off => return s,
        PrivateEgressMode::Warn => "counter",
        PrivateEgressMode::Deny => "counter drop",
    };
    // Replies are not new connections: a client on the LAN that reached a published
    // port gets its answer through the uplink, addressed to a private destination.
    s.push_str(&format!(
        "add rule {INGRESS_FAMILY} {t} {c} ct state established,related accept\n"
    ));
    let mut granted: Vec<String> = allowed
        .iter()
        .map(|a| format!("{}/{}", crate::Cidr::fmt_u32(a.base), a.len))
        .collect();
    granted.sort();
    granted.dedup();
    // One rule per grant rather than one anonymous set: grants may overlap (a /16 and
    // a /24 inside it), and `nft` refuses overlapping intervals in a set.
    for a in granted {
        s.push_str(&format!(
            "add rule {INGRESS_FAMILY} {t} {c} oifname \"{UPLINK}\" ip daddr {a} accept\n"
        ));
    }
    s.push_str(&format!(
        "add rule {INGRESS_FAMILY} {t} {c} oifname \"{UPLINK}\" ip daddr {{ {} }} {verdict}\n",
        PRIVATE_EGRESS_DESTINATIONS.join(", ")
    ));
    s.push_str(&format!(
        "add rule {INGRESS_FAMILY} {t} {c} oifname \"{UPLINK}\" ip6 daddr {{ {} }} {verdict}\n",
        PRIVATE_EGRESS_DESTINATIONS_V6.join(", ")
    ));
    s
}

/// The script for the guard recorded in `raw` (the record's bytes; `None` = no record),
/// and what was wrong with the record if anything. PURE.
///
/// No record is no guard. A record that does not parse, or names a grant that is not a
/// canonical prefix, FAILS CLOSED: every range refused, nothing granted. The node's
/// intent is unknown, and leaving the ranges open would be the silent degradation.
pub fn private_egress_script_for_record(raw: Option<&[u8]>) -> (String, Option<String>) {
    let Some(raw) = raw else {
        return (render_private_egress(PrivateEgressMode::Off, &[]), None);
    };
    let checked = serde_json::from_slice::<PrivateEgressGuard>(raw)
        .map_err(|e| e.to_string())
        .and_then(|g| private_egress_guard_script(&g).map_err(|e| e.to_string()));
    match checked {
        Ok(script) => (script, None),
        Err(why) => (
            render_private_egress(PrivateEgressMode::Deny, &[]),
            Some(why),
        ),
    }
}

/// `<ingress>/private-egress.json` — the guard the holder enforces. Absent on a node
/// that never recorded one.
fn private_egress_guard_path() -> PathBuf {
    ingress_dir().join("private-egress.json")
}

/// The script the recorded guard asks for, failing closed on a record that exists and
/// cannot be read — see [`private_egress_script_for_record`].
fn recorded_private_egress_script() -> String {
    let path = private_egress_guard_path();
    let (script, problem) = match std::fs::read(&path) {
        Ok(raw) => private_egress_script_for_record(Some(&raw)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            private_egress_script_for_record(None)
        }
        Err(e) => (
            render_private_egress(PrivateEgressMode::Deny, &[]),
            Some(e.to_string()),
        ),
    };
    if let Some(why) = problem {
        tracing::error!(
            path = %path.display(),
            error = %why,
            "the recorded private-egress guard cannot be read; every private destination \
             is refused until it is rewritten"
        );
    }
    script
}

/// The table the private-egress guard uses INSIDE a container's own network
/// namespace — the default `--net private`, and `-p` without `--net <network>`.
pub const CONTAINER_EGRESS_TABLE: &str = "dlxegress";

/// The guard for a container that has its OWN uplink (a per-container slirp, or the
/// rootful veth), as one `nft -f` transaction for that container's netns. PURE.
///
/// The holder's guard ([`render_private_egress`]) sits on the uplink of the engine's
/// networks, and a container with its own uplink never crosses it. Measured on
/// 0.2.1 (2026-12-03): with `denyPrivateEgress: true` and `denyHostNetwork: true`, a
/// default `--net private` container fetched a page from the host's LAN address while
/// the same request from a user network timed out. This closes that path where the
/// traffic is born: an `output` chain in the container's own netns.
///
/// `keep_nets` stay reachable on every port (the slirp's own network: its gateway and
/// resolver); `resolvers` stay reachable on port 53 only (the host's private
/// nameservers, which the rootful uplink hands the container). `None` when there is
/// nothing to install: no guard, or `mode: off` — the netns is born empty, so there
/// is nothing to take away either.
fn render_container_egress(
    mode: PrivateEgressMode,
    allowed: &[crate::Cidr],
    keep_nets: &[&str],
    resolvers: &[String],
) -> Option<String> {
    let verdict = match mode {
        PrivateEgressMode::Off => return None,
        PrivateEgressMode::Warn => "counter",
        PrivateEgressMode::Deny => "counter drop",
    };
    let t = CONTAINER_EGRESS_TABLE;
    // `add` then `delete` then `add`: whatever the table held (a restart reuses
    // nothing, but a hand-made table of the same name might exist), it is rebuilt
    // from this text in one transaction.
    let mut s = format!(
        "add table inet {t}\n\
         delete table inet {t}\n\
         add table inet {t}\n\
         add chain inet {t} out {{ type filter hook output priority 0; policy accept; }}\n\
         add rule inet {t} out ct state established,related accept\n"
    );
    for n in keep_nets {
        s.push_str(&format!("add rule inet {t} out ip daddr {n} accept\n"));
    }
    let mut dns: Vec<&String> = resolvers.iter().collect();
    dns.sort();
    dns.dedup();
    for r in dns {
        s.push_str(&format!(
            "add rule inet {t} out ip daddr {r} udp dport 53 accept\n\
             add rule inet {t} out ip daddr {r} tcp dport 53 accept\n"
        ));
    }
    let mut granted: Vec<String> = allowed
        .iter()
        .map(|a| format!("{}/{}", crate::Cidr::fmt_u32(a.base), a.len))
        .collect();
    granted.sort();
    granted.dedup();
    for a in granted {
        s.push_str(&format!("add rule inet {t} out ip daddr {a} accept\n"));
    }
    s.push_str(&format!(
        "add rule inet {t} out ip daddr {{ {} }} {verdict}\n",
        PRIVATE_EGRESS_DESTINATIONS.join(", ")
    ));
    Some(s)
}

/// The container script for the guard recorded in `raw` (`None` = no record), and
/// what was wrong with the record if anything. PURE, and the SAME reading as the
/// holder's ([`private_egress_script_for_record`]): a record that does not parse, or
/// names a grant that is not a canonical prefix, fails CLOSED — every range refused,
/// nothing granted.
pub fn container_egress_script_for_record(
    raw: Option<&[u8]>,
    keep_nets: &[&str],
    resolvers: &[String],
) -> (Option<String>, Option<String>) {
    let Some(raw) = raw else {
        return (None, None);
    };
    let checked = serde_json::from_slice::<PrivateEgressGuard>(raw)
        .map_err(|e| e.to_string())
        .and_then(|g| {
            let mut allowed = Vec::with_capacity(g.allowed.len());
            for p in &g.allowed {
                match canonical_ipv4_prefix(p) {
                    Some(c) => allowed.push(c),
                    None => {
                        return Err(format!(
                            "private egress grant {p:?}: not a canonical a.b.c.d/len prefix"
                        ))
                    }
                }
            }
            Ok((g.mode, allowed))
        });
    match checked {
        Ok((mode, allowed)) => (
            render_container_egress(mode, &allowed, keep_nets, resolvers),
            None,
        ),
        Err(why) => (
            render_container_egress(PrivateEgressMode::Deny, &[], keep_nets, resolvers),
            Some(why),
        ),
    }
}

/// The private IPv4 nameservers of a `resolv.conf`. PURE. A rootful `--net private`
/// container inherits the host's resolvers, and on a LAN that is usually a private
/// address (the router): the guard keeps port 53 to those open, and nothing else.
pub fn private_resolvers(resolv_conf: &str) -> Vec<String> {
    let private: Vec<crate::Cidr> = PRIVATE_EGRESS_DESTINATIONS
        .iter()
        .filter_map(|c| crate::Cidr::parse(c))
        .collect();
    resolv_conf
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            (w.next()? == "nameserver").then(|| w.next())?
        })
        .filter_map(|a| a.parse::<std::net::Ipv4Addr>().ok())
        .filter(|ip| private.iter().any(|c| c.contains(u32::from(*ip))))
        .map(|ip| ip.to_string())
        .collect()
}

/// Installs the private-egress guard in the network namespace of `pid` — a container
/// with its own uplink — BEFORE its workload runs. A no-op when the node records no
/// guard or `mode: off`. An error refuses the start: a container the node says may
/// not reach private space must not start without the rule that says so.
///
/// It enters the container's netns with `nsenter` (and its user namespace when it
/// has one, as the rootless engine owns it) and runs the HOST's `nft`, the same way
/// the holder's rules are written: the image needs no tool of its own.
pub fn apply_container_egress_guard(
    pid: i32,
    keep_nets: &[&str],
    resolvers: &[String],
) -> Result<()> {
    let path = private_egress_guard_path();
    let raw = match std::fs::read(&path) {
        Ok(raw) => Some(raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Error::InvalidEgressPolicy(format!(
                "cannot read the private-egress guard {}: {e} — refusing to start a container the \
                 node may not want on private address space",
                path.display()
            )))
        }
    };
    let (script, problem) =
        container_egress_script_for_record(raw.as_deref(), keep_nets, resolvers);
    if let Some(why) = problem {
        tracing::error!(
            path = %path.display(),
            error = %why,
            "the recorded private-egress guard cannot be read; the container gets every private \
             destination refused"
        );
    }
    let Some(script) = script else {
        return Ok(());
    };
    let own_userns = std::fs::read_link("/proc/self/ns/user").ok();
    let its_userns = std::fs::read_link(format!("/proc/{pid}/ns/user")).ok();
    let mut cmd = Command::new("nsenter");
    cmd.arg(format!("--target={pid}")).arg("--net");
    if its_userns.is_some() && its_userns != own_userns {
        cmd.arg("--user");
    }
    cmd.args(["nft", "-f", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| Error::Command {
        context: "private egress guard",
        message: format!("nsenter … nft: {e}"),
    })?;
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin
            .write_all(script.as_bytes())
            .map_err(|e| Error::Command {
                context: "private egress guard",
                message: format!("writing the nft script: {e}"),
            })?;
    }
    let out = child.wait_with_output().map_err(|e| Error::Command {
        context: "private egress guard",
        message: e.to_string(),
    })?;
    if !out.status.success() {
        return Err(Error::Command {
            context: "private egress guard",
            message: format!(
                "nft in the container's netns failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        });
    }
    Ok(())
}

/// Where a pin's applied guard is stamped (the hash of the script it runs).
fn private_egress_marker(pin: i32) -> PathBuf {
    ingress_dir().join(format!("private-egress.{pin}"))
}

/// A pin's marker content for an `nft` script: the hash of the script it runs. Shared
/// by both reconcilers (the private-egress guard and the two unconditional denials) —
/// same question in both, "is the holder already running exactly this?".
fn script_stamp(script: &str) -> String {
    format!("{:08x}\n", crate::fnv32(script))
}

/// Holder side: enforces the recorded guard in THIS netns and stamps the pin. Run by a
/// control plane of this binary when it builds or reattaches to the infra netns, so a
/// holder born after the record already enforces it.
fn apply_recorded_private_egress() -> Result<()> {
    let script = recorded_private_egress_script();
    apply_nft_stdin(&script)?;
    if let Some(pin) = read_pid_verified(PidKind::Pin, &holder_pid_path()) {
        // Best effort: without the stamp the host side applies it again, idempotently.
        let _ = std::fs::write(private_egress_marker(pin), script_stamp(&script));
    }
    Ok(())
}

/// Host side: brings the RUNNING holder's guard to the recorded one, from the host,
/// the way [`ensure_fw_dispatch_current`] migrates the dispatch — so it also reaches a
/// control plane started by an older binary. A stamp per pin keeps it to one `nft -f`
/// per change.
///
/// A failure is an error, never a warning: a node that recorded a guard and runs
/// without it is the hole this exists to close.
pub fn ensure_private_egress_guard_current() -> Result<()> {
    let Some(pin) = read_pid_verified(PidKind::Pin, &holder_pid_path()) else {
        return Ok(()); // no holder: the next one enforces the record when it is built
    };
    let marker = private_egress_marker(pin);
    // Never recorded, and never applied to this holder: nothing to bring current. A
    // node that never asked for the guard does not pay for it.
    if !private_egress_guard_path().exists() && !marker.exists() {
        return Ok(());
    }
    let script = recorded_private_egress_script();
    let stamp = script_stamp(&script);
    if std::fs::read_to_string(&marker).ok().as_deref() == Some(stamp.as_str()) {
        return Ok(());
    }
    // Inside the pin's user namespace already: see `ensure_fw_dispatch_current`.
    if same_user_namespace(pin) {
        return Ok(());
    }
    nft_in_pin(pin, &script).map_err(|why| Error::Command {
        context: "private egress guard",
        message: format!(
            "could not apply this node's private-egress guard to the running holder \
             (pin {pin}): {why}. Workloads on engine networks may still open connections \
             to private address space until it is applied"
        ),
    })?;
    let _ = std::fs::write(&marker, stamp);
    Ok(())
}

/// Records `g` as this node's private-egress guard and brings the running holder to
/// it. The engine's caller derives `g` from its own node policy; this crate only
/// enforces what it is given.
///
/// Validated BEFORE anything is written: the record is read by the holder, and a grant
/// that is not a canonical prefix is refused here rather than failing closed there.
/// Writing an unchanged record is skipped, and so is recording «off» on a node that
/// never had a record — such a node keeps no file for a guard it never asked for.
pub fn set_private_egress_guard(g: &PrivateEgressGuard) -> Result<()> {
    private_egress_guard_script(g)?;
    let path = private_egress_guard_path();
    let json = serde_json::to_vec_pretty(g).map_err(|e| Error::Command {
        context: "private egress guard",
        message: e.to_string(),
    })?;
    let unchanged = match std::fs::read(&path) {
        Ok(current) => current == json,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => *g == PrivateEgressGuard::default(),
        Err(_) => false,
    };
    if !unchanged {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::Command {
                context: "private egress guard",
                message: format!("{}: {e}", dir.display()),
            })?;
        }
        delonix_state::write_atomic(&path, &json).map_err(|e| Error::Command {
            context: "private egress guard",
            message: format!("{}: {e}", path.display()),
        })?;
    }
    ensure_private_egress_guard_current()
}

// ---- ref-count (lifecycle shared by the containers, Phase 3) ----------------
//
// SET model (not an integer counter). Each container/pod that enters the
// ingress infra leaves a MARKER (a file in `<ingress>/refs/`, whose
// name is the hex of the id); the "ref-count" is the CARDINALITY of the set. Why a
// set and not an `i64`:
//   - `release` becomes IDEMPOTENT per-id — removing a marker that no longer exists
//     is a no-op, so a `stop` followed by a `rm` (two detaches for the same
//     id) does NOT tear down the infra too early, and a container killed abruptly that
//     is only reaped later doesn't count double.
//   - it enables a DETERMINISTIC REAPER: cross the markers with the LIVE ids
//     (Store + CRI pods) and free only the orphans (marker with no live owner). A
//     blind counter would never know WHICH ones to free.
// Closes the "16 refs with 3 live containers" leak: each exit path (normal
// rm, dead container, error midway) removes ITS id's marker, and whatever
// escapes (abrupt death without `rm`) is caught by the reaper.

/// Directory with one marker per container/pod attached to the ingress infra.
fn refs_dir() -> PathBuf {
    ingress_dir().join("refs")
}

/// Marker filename for an id — hex of the id, reversible and always safe
/// on disk. Unlike [`sanitize`] it does NOT truncate: the id has to survive the
/// round-trip so the reaper can cross it with the Store without collisions.
fn ref_marker_name(id: &str) -> String {
    hex_encode(id.as_bytes())
}

/// Registers `id`'s marker in `dir` (idempotent). Testable core: takes the
/// dir explicitly, touches neither the global path nor the kernel.
fn ref_add_in(dir: &Path, id: &str) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(dir.join(ref_marker_name(id)), id.as_bytes());
}

/// Removes `id`'s marker in `dir` (idempotent). Testable core.
fn ref_remove_in(dir: &Path, id: &str) {
    let _ = std::fs::remove_file(dir.join(ref_marker_name(id)));
}

/// Reads the ATTACHED ids from the markers in `dir` (decodes the hex of the
/// name). Testable core.
fn refs_in(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            hex_decode(&name).and_then(|b| String::from_utf8(b).ok())
        })
        .collect()
}

/// **PURE** — which of the ATTACHED ids no longer have a live owner (reap candidates).
/// It's the heart of the ref-count's deterministic reaper: a marker whose id is not
/// in `live` (running containers + CRI pods, assembled by the caller) has lost
/// its owner and should be freed. Touches neither disk nor kernel — dry-testable.
pub fn orphan_refs(attached: &[String], live: &std::collections::HashSet<String>) -> Vec<String> {
    attached
        .iter()
        .filter(|id| !live.contains(*id))
        .cloned()
        .collect()
}

/// Ids currently attached to the ingress infra (for the caller — e.g.: `system
/// prune` — to preserve the ones it knows are alive when assembling the reaper's `live`).
pub fn attached_refs() -> Vec<String> {
    refs_in(&refs_dir())
}

/// The same ids, but for the root the CALLER names.
///
/// [`attached_refs`] resolves the root from the ENVIRONMENT (`DELONIX_ROOT`/`XDG_DATA_HOME`),
/// which forces anyone with their own root — the CRI server keeps it in `self.base` —
/// to compare markers from one root against containers from another. On a normal server
/// they coincide; with a divergent `--root` they are two populations, and the result is a
/// count that means nothing.
pub fn attached_refs_in(root: &Path) -> Vec<String> {
    refs_in(&root.join("ingress").join("refs"))
}

/// Number of containers using the infra (cardinality of the marker set).
fn read_refcount() -> i64 {
    refs_in(&refs_dir()).len() as i64
}

/// Exclusive file lock (`flock`) around the ref-count operations, so that
/// concurrent `acquire`/`release` (several `run` in parallel) don't run on
/// top of each other. Closing the file (on `Drop`) releases the lock.
///
/// **Acquires or FAILS — never "proceeds unlocked".** It used to return a lock
/// holding fd `-1` when `open` failed and to ignore `flock`'s result, so a caller
/// ran its critical section with no lock and no word about it. The critical
/// sections here are not bookkeeping: `release` and `teardown` tear the network
/// infra DOWN, and doing that unlocked while a concurrent `acquire` is bringing a
/// container up takes the network away from a running workload. Same defect, and
/// same fix, as the state store's `FileLock` in `delonix-state`. A path that
/// could not be a C string used to fall back to a lock at `/tmp/dlxlock`, shared by
/// every user of the host; that fallback is gone too.
struct FileLock {
    /// Held only to keep the lock: the kernel releases a `flock` when its last fd closes.
    _file: std::fs::File,
}
impl FileLock {
    fn acquire() -> Result<FileLock> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let path = lock_path();
        let lock_err = |what: String| Error::Command {
            context: "network lock",
            message: format!(
                "{what} ({}) — refusing to change the network infra without the lock, \
                 which could tear it down under a container that is starting",
                path.display()
            ),
        };
        std::fs::create_dir_all(ingress_dir())
            .map_err(|e| lock_err(format!("cannot create {}: {e}", ingress_dir().display())))?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|e| lock_err(format!("cannot open the lock file: {e}")))?;
        // Bounded exclusive lock (shared `delonix_host::flock_exclusive`,
        // which retries `EINTR` and caps the wait): a bare `flock(LOCK_EX)`
        // here waited forever if a holder was stuck — one of the hangs behind
        // the custom-network attach. Fail closed at the deadline.
        match delonix_host::flock_exclusive(f.as_raw_fd()) {
            Ok(true) => Ok(FileLock { _file: f }),
            Ok(false) => Err(lock_err(
                "could not take the ingress lock within the deadline (a holder is stuck) — refusing".into(),
            )),
            Err(e) => Err(lock_err(format!("flock failed: {e}"))),
        }
    }
}

/// Increments the ref-count and ensures the infra is up on the 1st user. Call once
/// per container/pod that enters the ingress network (Phase 3). `id` = the
/// container/pod's id — the SAME key that `release`/the reaper use to cross it with the
/// Store; idempotent (attaching the same id twice doesn't count double).
pub fn acquire(id: &str) -> Result<()> {
    let _lock = FileLock::acquire()?;
    // `_locked`: we are already inside the critical section — see `ensure_up_locked`.
    ensure_up_locked()?; // idempotent — robust even with stale markers
    ref_add_in(&refs_dir(), id);
    Ok(())
}

/// Decrements the ref-count (removes `id`'s marker, **idempotent**) and tears down
/// the infra when the LAST user leaves. Safe on any exit path:
/// `stop` and then `rm` of the same container don't tear down the infra twice.
pub fn release(id: &str) {
    // No lock, no teardown: the marker stays, and the next `release` or the reaper
    // removes it. Leaving one extra marker costs a network that stays up a little
    // longer; tearing down unlocked can cut the network of a container that is starting.
    let _lock = match FileLock::acquire() {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("release({id}) skipped: {e}");
            return;
        }
    };
    ref_remove_in(&refs_dir(), id);
    if refs_in(&refs_dir()).is_empty() {
        teardown_locked();
    }
}

/// **Deterministic ref-count reaper**: frees the markers whose id is NOT
/// among the live ones (`live` = ids of running containers + CRI pods, assembled
/// by the caller — like `reap_orphan_hostfwds` receives the `live_ports`). Returns
/// how many it freed; tears down the infra if it runs out of markers. **Never touches a
/// live id.** Closes the leak of markers left by abrupt deaths that never
/// went through `detach_container`.
/// A freshly-`acquire`d marker is spared from reaping for this long, no
/// matter what `live` says. Closes a real TOCTOU: `attach_container` writes
/// the ref-marker BEFORE the container's Store record is saved (the network
/// has to exist before the container does), so a `system prune` racing that
/// exact window sees an id with a marker but no Store entry, calls it an
/// orphan, and — if it's the last marker — tears down the ENTIRE holder/
/// slirp/nft state out from under the in-flight `run`, and drops every
/// other container's veths/nft rules too (the holder netns is shared).
/// Container creation is not expected to take anywhere near this long
/// between `acquire` and `store.save`; generous on purpose since the cost
/// of skipping a genuinely-orphaned marker for a few extra seconds is
/// nothing, while the cost of the race is total ingress teardown.
///
/// `pub(crate)`: `ipam::reap_orphan_leases` reuses the SAME constant for the
/// SAME reason (a lease is written before the container's Store record), so
/// the two reapers cannot silently drift to different grace windows.
pub(crate) const REF_MARKER_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// Marker `mtime`-based grace check, factored out for testing without
/// needing a real clock race: `now` and `grace` are parameters, not
/// `SystemTime::now()`/the constant above, baked in.
fn marker_within_grace(
    mtime: std::time::SystemTime,
    now: std::time::SystemTime,
    grace: std::time::Duration,
) -> bool {
    now.duration_since(mtime)
        .map(|age| age < grace)
        .unwrap_or(true) // clock went backwards → don't reap
}

pub fn reap_orphan_refs(live: &std::collections::HashSet<String>) -> usize {
    // A reaper that cannot lock reaps nothing — it runs again on the next sweep.
    let _lock = match FileLock::acquire() {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("reap_orphan_refs skipped: {e}");
            return 0;
        }
    };
    let dir = refs_dir();
    let now = std::time::SystemTime::now();
    let candidates = orphan_refs(&refs_in(&dir), live);
    let orphans: Vec<String> = candidates
        .into_iter()
        .filter(|id| {
            std::fs::metadata(dir.join(ref_marker_name(id)))
                .and_then(|m| m.modified())
                .map(|mtime| !marker_within_grace(mtime, now, REF_MARKER_GRACE))
                .unwrap_or(true) // marker vanished/unreadable — nothing to spare
        })
        .collect();
    for id in &orphans {
        ref_remove_in(&dir, id);
    }
    if refs_in(&dir).is_empty() {
        teardown_locked();
    }
    orphans.len()
}

// ---- state / observation ----------------------------------------------------

/// Observable state of the ingress infra (for `ingress status` and the Console).
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct InfraStatus {
    /// Host-visible PID of the **pin** — the process that owns the namespaces and
    /// does nothing else. Alive for the whole life of the infra; if it dies, every
    /// wire dies with it.
    pub holder_pid: Option<i32>,
    /// PID of the **control plane** (control socket, DNS, RA, DHCP). Restartable:
    /// it can be absent for a moment without any workload noticing, so it is
    /// reported separately rather than folded into `up`.
    ///
    /// `None` does NOT mean "no control plane" — see `control_reachable`. A
    /// PRE-SPLIT holder (a single process doing both jobs, which is what an
    /// in-place upgrade leaves running) serves the socket perfectly while having
    /// no control pidfile at all.
    pub control_pid: Option<i32>,
    /// Is something actually LISTENING on the control socket? Decided by a
    /// connect, not by a pidfile or a file's existence — the two states that look
    /// identical without it ("no separate control process because the holder
    /// predates the split" and "the control plane is dead") are the two that most
    /// need telling apart when diagnosing a node.
    pub control_reachable: bool,
    /// PID of the single `slirp4netns` (the host↔infra bridge).
    pub slirp_pid: Option<i32>,
    /// `true` if holder AND slirp are alive.
    pub up: bool,
    pub bridge: String,
    pub gateway: String,
    /// Counter of containers using the infra (ref-count).
    pub refcount: i64,
}

/// Reads the current state from the pidfiles (without touching the kernel).
pub fn status() -> InfraStatus {
    let holder = read_pid_verified(PidKind::Pin, &holder_pid_path());
    let control = read_pid_verified(PidKind::Control, &control_pid_path());
    let slirp = read_pid_verified(PidKind::Slirp, &slirp_pid_path());
    InfraStatus {
        up: holder.is_some() && slirp.is_some(),
        holder_pid: holder,
        control_pid: control,
        control_reachable: control_reachable(),
        slirp_pid: slirp,
        bridge: INFRA_BRIDGE.to_string(),
        gateway: INFRA_GATEWAY.to_string(),
        refcount: read_refcount(),
    }
}

// ---- bring up / tear down ---------------------------------------------------

/// Ensures the infra is up (holder + bridge + single slirp). **Idempotent**: if
/// everything is already alive, does nothing. It's the manager's entry point.
/// A `/proc/<pid>/exe` link of a process whose binary was replaced on disk.
/// PURE — the kernel's own spelling.
fn exe_was_replaced(link: &str) -> bool {
    link.ends_with(" (deleted)")
}

/// The control plane's pid when it is still running a binary that has since
/// been replaced on disk — an in-place upgrade. Its DNS, DHCP, VIP prober and
/// control verbs stay at the OLD version until it restarts, and nothing said
/// so: `InfraStatus` carries no version, and a verb the old control does not
/// know just fails (2026-12-02 production review).
pub fn stale_control_pid() -> Option<i32> {
    let pid = read_pid_verified(PidKind::Control, &control_pid_path())?;
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    exe_was_replaced(&exe.to_string_lossy()).then_some(pid)
}

/// Restarts a control plane that runs a replaced binary ([`stale_control_pid`])
/// INSIDE the surviving pin — the path the pin/control split exists for: the
/// namespaces, every wire and the nft ruleset stay where they are, and only the
/// control process is new. `Ok(false)` when there was nothing to restart.
pub fn restart_stale_control() -> Result<bool> {
    let _lock = FileLock::acquire()?;
    let Some(pid) = stale_control_pid() else {
        return Ok(false);
    };
    // SAFETY: SIGTERM to a pid `read_pid_verified` just proved is OUR control.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while pid_alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if pid_alive(pid) {
        return Err(Error::Command {
            context: "control restart",
            message: format!("the old control plane (pid {pid}) did not exit within 10s"),
        });
    }
    ensure_up_locked()?;
    Ok(true)
}

pub fn ensure_up() -> Result<()> {
    // Serialises the whole decide-and-rebuild against a concurrent `ensure_up`
    // or `teardown` OF THIS ROOT. The lock is per-ROOT (`ingress_dir()/lock`) and
    // that is now the right scope: since `root_suffix`, the runtime dir is per-root
    // too, so a root's sockets are no longer reachable by anybody else's teardown.
    // Before that change a per-root lock could not have helped — two roots take two
    // different lock files and exclude nothing.
    let _lock = FileLock::acquire()?;
    ensure_up_locked()
}

/// [`ensure_up`]'s body, for callers that ALREADY hold [`FileLock`].
///
/// **This split is a deadlock fix, and the deadlock was shipped for half an hour
/// before the CLI battery caught it.** `flock` is per open file description, so
/// `acquire()` — which takes the lock and then brings the infra up on the first
/// user — blocked the process against itself: every `container run` hung forever,
/// with the kernel showing it in `locks_lock_inode_wait` holding two lock fds.
///
/// The lesson is the ordering of the check, not the check itself: when the
/// `teardown` half of this was written, the callers of `teardown` were enumerated
/// and the callers of `ensure_up` were not. **Both directions have to be walked,
/// every time a lock is added to a function that already has callers.** The
/// functions that hold `FileLock` today are `acquire`, `release`,
/// `reap_orphan_refs`, `ensure_up` and `teardown`; anything they reach must use a
/// `_locked` variant.
fn ensure_up_locked() -> Result<()> {
    // The pin is alive: the namespaces, and everything plugged into them, are
    // intact. The only question is whether the CONTROL plane is there.
    if let Some(pin) = read_pid_verified(PidKind::Pin, &holder_pid_path()) {
        if control_reachable() {
            if let Some(stale) = stale_control_pid() {
                // Said once per control process, not on every command.
                let marker = ingress_dir().join(format!("control.stale.{stale}"));
                if std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&marker)
                    .is_ok()
                {
                    tracing::warn!(
                        pid = stale,
                        "the network control plane still runs the binary that was replaced \
                         by an upgrade; run `delonix net netns up` to restart it (no workload \
                         loses its network)"
                    );
                }
            }
            // The control may predate the two-chain dispatch (an in-place upgrade):
            // migrate it here, on the path every workload attach takes. Same path,
            // same reason, for the node's private-egress guard.
            ensure_fw_dispatch_current()?;
            ensure_private_egress_guard_current()?;
            // The pin never restarts, so a guard emptied by an escape hatch on some
            // earlier invocation is still empty here — this is the path that repairs it.
            return ensure_unconditional_guards_current();
        }
        // An in-place upgrade over a PRE-split build: that holder is a single
        // process serving the legacy socket path, and its presence on disk is the
        // proof. Deliberately NOT auto-healed — killing it frees the netns and
        // drops the network of every workload on it. The operator's call.
        let legacy = legacy_control_sock_path();
        if legacy.exists() {
            return Err(Error::Command {
                context: "control socket",
                message: stale_holder_message(pin, &control_sock_path(), Some(legacy.as_path())),
            });
        }
        // THE CASE THIS SPLIT EXISTS FOR: the pin is alive — so the netns, every
        // veth, every tap, the nft ruleset and the slirp uplink are all still
        // there — and only the control plane died (a crash, a kill, an in-place
        // upgrade of the control half). Restart it INSIDE the surviving
        // namespaces and not a single wire moves. Before the split this path did
        // not exist: a dead holder meant a brand-new netns and every workload on
        // the node permanently unplugged.
        std::fs::create_dir_all(ingress_dir()).map_err(|e| Error::Command {
            context: "ingress dir",
            message: e.to_string(),
        })?;
        ensure_runtime_dir()?;
        let _ = std::fs::remove_file(control_sock_path());
        start_control(pin)?;
        // The slirp is the uplink and belongs to the pin, not to the control — it
        // only needs restarting if it, too, is gone.
        if read_pid_verified(PidKind::Slirp, &slirp_pid_path()).is_none() {
            start_slirp(pin)?;
        }
        return Ok(());
    }

    // The pin is gone *for this root* — and that is NOT the same as "gone for
    // this user".
    //
    // The pidfiles live under `DELONIX_ROOT/ingress/`, per-ROOT; the control
    // socket and the slirp live in `/tmp/delonix-net-<uid>`, per-UID and
    // therefore SHARED by every root the same user runs. Two roots on one user
    // — a `delonix-cri` with its own state dir next to the normal CLI, which is
    // exactly how this repo runs its own conformance suite — each read their own
    // (absent) pidfile, each conclude "no infra", and the second one calls
    // `teardown()`: it deletes the FIRST one's sockets and unplugs every
    // workload on that netns, in silence.
    //
    // Measured 2026-08-10: a conformance run and a normal session collided this
    // way after a reboot cleared `/tmp`. The suite's holder came up at 07:01:57,
    // the session's at 07:04:23 and took the socket; every `RunPodSandbox`
    // afterwards hung for the full 600s spec timeout, and the run reported 79
    // failures that had nothing to do with conformance.
    //
    // So: ask the RESOURCE, not our bookkeeping. A live listener on the socket
    // means somebody owns this infra, and destroying it is the operator's call,
    // never a side effect of a command that wanted a network.
    //
    // **The cross-ROOT scenario above can no longer happen** (ADR-0014,
    // 2026-08-15): `runtime_dir` carries a `root_suffix`, so two roots resolve
    // two different sockets and neither can see — let alone tear down — the
    // other's. And two processes of the SAME root now serialize on `FileLock`,
    // so the second one finds the first's infra up and returns early, never
    // reaching this branch.
    //
    // The guard is kept, and is NOT dead code, but the case it still covers is
    // narrower than the story above: THIS root's pidfiles are gone (an `ingress/`
    // wiped by hand, a partial `rm`) while its control plane is still listening.
    // Rebuilding on top of that would strand a live holder with every workload
    // attached to it. The paragraphs above are kept as the history that produced
    // the guard — but read them as history, not as a live failure mode.
    if control_reachable() {
        // ACH-015. Reaching here does NOT mean somebody else owns this infra —
        // and the message used to say it did. The branch above answers
        // "is there a LIVE pin", so a `holder.pid` naming a pid that simply died
        // lands here just like a missing one, and the operator was told to go
        // find a second root that does not exist. Measured 2026-09-09: after
        // `kill -9` on the pin, `holder.pid` is still on disk with its old
        // number, and the listener on the socket is this very root's control
        // plane, still holding the namespaces open.
        //
        // So ask the only question that separates the two: is that listener
        // provably OURS? `read_pid_verified` answers with three independent
        // facts — our own `ingress/` names it, the live process really is a
        // `netns control`, and its environment names our root and our runtime
        // dir — and never with an assumption. When it is ours, the namespaces
        // are ours too and can be re-pinned in place, touching nothing — see
        // `adopt_pin`. When it cannot be proven, the refusal below stands
        // unchanged, because the cost of being wrong is every workload on
        // somebody else's node.
        //
        // The proof used to live in a function of its own here (`own_control_pid`,
        // ACH-015). ACH-016 moved it into the pidfile READ itself, where it
        // covers the pin and the slirp too — the two pidfiles that were still
        // being read on the argv alone.
        if let Some(control) = read_pid_verified(PidKind::Control, &control_pid_path()) {
            let pin = adopt_pin(control)?;
            // The uplink belongs to the pin, not to the control — restart it
            // only if it, too, is gone. Same rule as the pin-alive branch above.
            if read_pid_verified(PidKind::Slirp, &slirp_pid_path()).is_none() {
                start_slirp(pin)?;
            }
            return Ok(());
        }
        return Err(Error::Command {
            context: "control socket",
            message: foreign_holder_message(&control_sock_path(), &ingress_dir()),
        });
    }
    // A pin pidfile with no live pin behind it, and workloads still attached:
    // the pin DIED, and rebuilding gives every one of them a fresh, empty netns
    // while they keep running unplugged. This used to happen silently from any
    // command that needed the network; only `net netns up` reattaches them, so
    // say so where it happens (2026-12-02 production review).
    let stranded = holder_pid_path().exists() && !attached_refs().is_empty();
    teardown_locked();
    if stranded {
        tracing::warn!(
            "the network pin died: the network infra is being rebuilt, and running \
             containers lost their network — run `delonix net netns up` to reattach them"
        );
    }
    std::fs::create_dir_all(ingress_dir()).map_err(|e| Error::Command {
        context: "ingress dir",
        message: e.to_string(),
    })?;
    ensure_runtime_dir()?;
    let pin_pid = start_pin()?;
    if let Err(e) = start_control(pin_pid) {
        teardown_locked();
        return Err(e);
    }
    if let Err(e) = start_slirp(pin_pid) {
        // if the slirp fails, we don't leave an orphan pin.
        teardown_locked();
        return Err(e);
    }
    Ok(())
}

/// Starts the control plane inside the pin's namespaces (`nsenter -t <pin> -U -m
/// -n`) and waits for it to signal `ready` on the state file.
///
/// `-m` as well as `-U -n`: the control needs the pin's MOUNT namespace, where
/// `/run/netns` lives — that is where every named netns of every pod and
/// `--net <custom>` container is pinned.
/// The binary that understands `netns pin` / `netns control`: the engine CLI.
///
/// Not this process's own executable, blindly. A server that reaches this code — the node API
/// (`delonix-node-api`) or the CRI (`delonix-cri`) — is a different program, and
/// the holder spawned from it exited at once with «unknown argument: netns»
/// (measured 2026-10-11: a VM created through the node API on a network failed
/// with «the pin exited before creating its namespaces»). Inside the `delonix`
/// CLI itself the answer stays its own executable, so the holder and the CLI are
/// always one build; elsewhere it is the dispatch module's CLI binary
/// (`DELONIX_BIN`, or the `delonix` next to this executable).
fn engine_exe() -> Result<std::path::PathBuf> {
    let current = delonix_node::own_exe().map_err(|e| Error::Command {
        context: "current_exe",
        message: e.to_string(),
    })?;
    let (exe, substituted) = engine_exe_from(current, delonix_host::dispatch::cli_bin);
    if let Some(why) = substituted {
        tracing::warn!("{why}");
    }
    Ok(exe)
}

/// The path, and — when it is NOT this process's own executable — a line
/// saying so.
///
/// The substitution is right for the node API and the CRI, and it is a trap
/// for anything else: a build of the engine under another name
/// (`target/debug/delonix-spike`, a renamed artifact) gets a holder from
/// `/usr/local/bin/delonix`, which is a DIFFERENT BUILD, and every netns the
/// run creates comes from code nobody is testing. Measured twice on
/// 2026-12-10: an A/B of the DNS fix compared the installed binary with
/// itself and said the fix changed nothing.
///
/// The warning is a RETURN VALUE, not a `tracing::warn!` inside this
/// function, so the test can read it without standing up a subscriber. It
/// names both paths, because "the holder ran the wrong binary" is only
/// actionable next to which one it ran instead.
///
/// Refusing instead of warning was considered and rejected: a node API or a
/// CRI under its own `DELONIX_ROOT` is the normal case, not the suspicious
/// one, and refusing there would break the path this substitution exists for.
fn engine_exe_from(
    current: std::path::PathBuf,
    cli_bin: impl FnOnce() -> std::path::PathBuf,
) -> (std::path::PathBuf, Option<String>) {
    if current.file_name().is_some_and(|n| n == "delonix") {
        return (current, None);
    }
    let chosen = cli_bin();
    let why = format!(
        "the holder will run {} and not {}, because this executable is not named `delonix` \
         and only the engine CLI understands `netns pin`. Expected for delonix-node-api and \
         delonix-cri. If {} IS the build under test, point DELONIX_BIN at it — otherwise the \
         holder is a different build from the one being measured.",
        chosen.display(),
        current.display(),
        current.display(),
    );
    (chosen, Some(why))
}

#[cfg(test)]
mod bridge_mac_tests {
    use super::link_mac;

    #[test]
    fn the_mac_is_read_from_the_link_ether_field() {
        let shown = "7: dlxn881d13e6: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc noqueue \
                     state UP mode DEFAULT group default qlen 1000\\    link/ether \
                     ca:2e:5d:06:f0:ca brd ff:ff:ff:ff:ff:ff";
        assert_eq!(link_mac(shown).as_deref(), Some("ca:2e:5d:06:f0:ca"));
    }

    #[test]
    fn nothing_is_set_from_a_line_without_a_valid_mac() {
        // Not the broadcast that follows `brd`, not a truncated field, not an
        // error message: each would pin the bridge to a wrong address.
        assert_eq!(link_mac(""), None);
        assert_eq!(link_mac("Device \"x\" does not exist."), None);
        assert_eq!(
            link_mac("3: lo: <LOOPBACK> link/loopback 00:00:00:00:00:00"),
            None
        );
        assert_eq!(link_mac("link/ether ca:2e:5d:06:f0"), None);
        assert_eq!(
            link_mac("link/ether zz:2e:5d:06:f0:ca brd ff:ff:ff:ff:ff:ff"),
            None
        );
    }
}

#[cfg(test)]
mod engine_exe_tests {
    use super::engine_exe_from;
    use std::path::PathBuf;

    #[test]
    fn a_server_spawns_the_holder_from_the_engine_cli_not_from_itself() {
        let cli = || PathBuf::from("/opt/delonix/bin/delonix");
        assert_eq!(
            engine_exe_from(PathBuf::from("/opt/delonix/bin/delonix-node-api"), cli).0,
            PathBuf::from("/opt/delonix/bin/delonix")
        );
        assert_eq!(
            engine_exe_from(PathBuf::from("/usr/bin/delonix-cri"), cli).0,
            PathBuf::from("/opt/delonix/bin/delonix")
        );
        // The CLI keeps its own build for the holder.
        assert_eq!(
            engine_exe_from(PathBuf::from("/tree/target/debug/delonix"), cli).0,
            PathBuf::from("/tree/target/debug/delonix")
        );
    }

    /// Substituting the binary is never silent.
    ///
    /// What this closes: a build of the engine under another name gets a
    /// holder from the INSTALLED `delonix`, and the run then exercises code
    /// that is not the code under test. Twice on 2026-12-10 that turned an
    /// A/B of the DNS fix into a comparison of the installed binary with
    /// itself. Nothing in the output said so.
    #[test]
    fn substituting_the_holder_binary_says_which_one_it_ran_and_which_one_it_skipped() {
        let cli = || PathBuf::from("/usr/local/bin/delonix");

        // The case that bites: a renamed build of the engine itself.
        let (exe, why) = engine_exe_from(PathBuf::from("/tree/target/debug/delonix-spike"), cli);
        assert_eq!(exe, PathBuf::from("/usr/local/bin/delonix"));
        let why = why.expect("a substituted binary must say so");
        // Both paths, or the warning cannot be acted on: the one that ran and
        // the one that did not.
        assert!(
            why.contains("/usr/local/bin/delonix"),
            "it has to name what ran: {why}"
        );
        assert!(
            why.contains("/tree/target/debug/delonix-spike"),
            "it has to name what was skipped: {why}"
        );
        // And the way out, by name: `cli_bin` reads it.
        assert!(
            why.contains("DELONIX_BIN"),
            "it has to name the way to fix it: {why}"
        );

        // The expected case still warns — it is a different program, and the
        // line is what makes the unexpected one legible when it appears in
        // the same log.
        assert!(engine_exe_from(PathBuf::from("/usr/bin/delonix-cri"), cli)
            .1
            .is_some());

        // The CLI's own build: nothing was substituted, so there is nothing
        // to say. A warning here would be noise on every single netns.
        assert_eq!(
            engine_exe_from(PathBuf::from("/tree/target/debug/delonix"), cli).1,
            None
        );
    }
}

fn start_control(pin: i32) -> Result<i32> {
    let exe = engine_exe()?;
    let _ = std::fs::remove_file(status_path());
    let mut cmd = Command::new("nsenter");
    // Restartable and long-lived: it must not keep the descriptors of
    // whichever CLI happened to start it (see `leave_callers_descriptors`),
    // nor get the signals meant for that CLI (see `in_own_session`).
    let child = crate::in_own_session(crate::leave_callers_descriptors(&mut cmd))
        .args([
            "-t",
            &pin.to_string(),
            "-U",
            "-m",
            "-n",
            "--preserve-credentials",
            "--",
        ])
        .arg(&exe)
        .args(["netns", "control"])
        .env("DELONIX_ROOT", base_root())
        .env(runtime_dir_env().0, runtime_dir_env().1)
        .env("DELONIX_INTERNAL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // NOT `/dev/null`, and the difference is diagnosability. The control
        // process runs the DNS server, the RA emitter and the DHCP threads; a
        // panic in any of them used to go to the void, so the service degraded
        // with no line anywhere — measured during the DNS review, where it was
        // the single biggest reason a diagnosis took as long as it did.
        // Inherit is wrong here — and, as of 2026-08-15, wrong for the pin too,
        // which this comment used to name as the counter-example: the control
        // plane is RESTARTABLE and long-lived, so it would hold the stderr of
        // whichever short-lived CLI happened to start it. A file is the thing that
        // survives. Appends, because the reason a control plane DIED is worth
        // more than the log of the one that replaced it.
        .stderr(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(control_log_path())
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null()),
        )
        .spawn()
        .map_err(|e| Error::Command {
            context: "spawn nsenter (control)",
            message: e.to_string(),
        })?;
    let pid = child.id() as i32;
    let _ = std::fs::write(control_pid_path(), pid.to_string());
    std::mem::forget(child);
    for _ in 0..100 {
        if !pid_alive(pid) {
            return Err(Error::Command {
                context: "ingress control",
                message: "the control plane died during startup".into(),
            });
        }
        match std::fs::read_to_string(status_path()) {
            Ok(s) if s.trim() == "ready" => return Ok(pid),
            Ok(s) if s.trim_start().starts_with("err:") => {
                return Err(Error::Command {
                    context: "ingress control",
                    message: s.trim().trim_start_matches("err:").trim().to_string(),
                });
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    Err(Error::Command {
        context: "ingress control",
        message: "timeout waiting for the control plane".into(),
    })
}

/// Tears down the infra: kills the slirp and the holder (which frees the netns) and cleans up the
/// artifacts. Best-effort and idempotent.
///
/// Returns `Err` when the lock cannot be taken, and then tears down NOTHING: this is
/// the operator's recovery command (`delonix net netns down`), and answering «DOWN»
/// for a teardown that never ran would send them to debug a network that is still up.
pub fn teardown() -> Result<()> {
    let _lock = FileLock::acquire()?;
    teardown_locked();
    Ok(())
}

/// [`teardown`]'s body, for callers that ALREADY hold [`FileLock`].
///
/// The split is not tidiness — it is a deadlock. `flock` is held per open file
/// description, so a second `FileLock::acquire()` in the same process opens a new
/// fd and blocks on a lock the process itself is holding. Every internal caller
/// (`release`, `reap_orphan_refs`, `ensure_up`, `start_pin`) is already inside the
/// critical section, so calling the public `teardown` from any of them would hang
/// every `container run` on this host, forever.
fn teardown_locked() {
    // the DHCP/DNS/RA servers are threads of the holder — they die when it's killed.
    kill_pidfile(&slirp_pid_path(), PidKind::Slirp);
    // Control BEFORE pin: the control lives inside the pin's namespaces, and
    // killing the pin first would leave it running in a netns nobody can name.
    kill_pidfile(&control_pid_path(), PidKind::Control);
    kill_pidfile(&holder_pid_path(), PidKind::Pin);
    let _ = std::fs::remove_file(slirp_sock_path());
    let _ = std::fs::remove_file(control_sock_path());
    // Also the PRE-v0.34.2 locations: this is the command that recovers a host from
    // an in-place upgrade (see `stale_holder_message`), so it has to leave no socket
    // behind from the build it just killed — a leftover legacy file would make a
    // LATER diagnosis blame an old binary that is no longer running.
    let _ = std::fs::remove_file(legacy_control_sock_path());
    let _ = std::fs::remove_file(legacy_slirp_sock_path());
    let _ = std::fs::remove_file(status_path());
    // Clean state — no stale markers holding the infra up in the next cycle.
    let _ = std::fs::remove_dir_all(refs_dir());
    let _ = std::fs::remove_file(refcount_path()); // legacy (old integer counter)
}

/// Starts the **holder**: re-exec of the binary itself inside `unshare
/// --user --map-root-user --net --mount`, which runs [`holder_main`] (root in the
/// userns) to set up `delonix0` + `nft` and then block. Waits for the
/// "ready" state file before returning the host-visible PID.
/// Waits for `fd` to become readable, capped at `timeout_ms`. `true` = readable (or
/// EOF, which is also an event and unblocks the `read`); `false` = timed out.
///
/// It exists so there are no more bare `read`s on fds that depend on an external
/// process signaling: if that process never signals AND never closes the fd (a
/// grandchild inheriting it is enough), the `read` hangs forever — that's how a
/// `run` got stuck 1h in `skb_wait_for_more_packets` with no log or exit.
/// `poll` doesn't need to touch the fd's flags (no `O_NONBLOCK` leaking
/// to whoever inherits it).
pub(crate) fn wait_readable(fd: i32, timeout_ms: i32) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is valid and lives for the duration of the call; poll doesn't retain the pointer.
    // EINTR (signal) returns -1 → we treat it as "not ready", the caller warns.
    unsafe { libc::poll(&mut pfd, 1, timeout_ms) > 0 }
}

fn start_pin() -> Result<i32> {
    let exe = engine_exe()?;
    let _ = std::fs::remove_file(status_path());
    // The pin creates its own user, network and mount namespaces, and this
    // process — still outside them — writes the id maps: see `pin_userns` for why
    // this is no longer `unshare(1)` (an AppArmor profile is attached by the path
    // of the executable that creates the namespace, and that was never ours).
    //
    // The maps are the ones `unshare --map-auto --map-root-user` wrote: uid 0 →
    // our uid, and the user's WHOLE subuid/subgid range from 1, because real
    // images (nginx uid 101, postgres, …) chown to uids != 0 INSIDE the container.
    // Inside a NESTED user namespace `newuidmap` refuses any range, so there only
    // uid 0 is mapped — a documented reduction, strictly better than an engine
    // that hangs.
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let pipes = crate::pin_userns::SyncPipes::new()?;
    let child_fds = [pipes.child_read.as_raw_fd(), pipes.child_write.as_raw_fd()];
    let mut cmd = Command::new(&exe);
    // Registered BEFORE the `pre_exec` below that hands the two sync
    // descriptors over: this one marks everything close-on-exec, that one
    // clears the mark on exactly those two.
    crate::in_own_session(crate::leave_callers_descriptors(&mut cmd));
    cmd.args(["netns", "pin"])
        .env(crate::pin_userns::SYNC_ENV, pipes.env_value())
        // the holder runs with uid->0 in the userns; forces the paths to the real base.
        .env("DELONIX_ROOT", base_root())
        // same reason, same fix: forces the SHORT socket dir too (see `runtime_dir_env`).
        .env(runtime_dir_env().0, runtime_dir_env().1)
        .env("DELONIX_INTERNAL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // Kept out of `/dev/null`, deliberately: the pin failing to start is
        // reported to the caller as a bare timeout, and the reason — an
        // `unshare`/`newuidmap` refusal, printed here and nowhere else — used to
        // be discarded.
        //
        // But a FILE, not `inherit`. This line said "inheriting stderr costs
        // nothing (the process is detached)", and that was measured FALSE on
        // 2026-08-15: the pin sleeps for the entire life of the infra, so it
        // holds its inherited stderr open forever. Any caller that captures
        // output through a pipe — `out=$(delonix …)`, a CI step,
        // `scripts/e2e.sh` — then blocks on a read that never sees EOF, for as
        // long as the infra lives. The battery hung exactly there: the shell
        // waiting on a pipe whose write end was fd 2 of `delonix netns pin`,
        // with no child of its own left alive. **Detached is not the same as
        // done with the caller's fds.**
        //
        // The control plane two functions up already does this, for the same
        // reason and with the reasoning written out; the pin — which outlives
        // it, being the one process that never restarts — was left behind.
        .stderr(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(pin_log_path())
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null()),
        );
    // SAFETY: the closure runs in the forked child before `exec`, and only clears
    // `FD_CLOEXEC` on the two descriptors the pin must inherit — a raw `fcntl`,
    // async-signal-safe, no allocation.
    unsafe {
        cmd.pre_exec(move || {
            for fd in child_fds {
                crate::pin_userns::make_inheritable(fd)?;
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| Error::Command {
        context: "spawn netns pin",
        message: e.to_string(),
    })?;
    let pid = child.id() as i32;
    if let Err(e) = crate::pin_userns::handshake(pipes, pid, 5000) {
        let _ = child.kill();
        let _ = child.wait();
        // The pin writes WHY it could not create its namespaces to the status
        // file; that reason beats the handshake's own "exited early".
        let reason = std::fs::read_to_string(status_path())
            .ok()
            .and_then(|s| s.trim().strip_prefix("err:").map(|m| m.trim().to_string()));
        return Err(match reason {
            Some(message) => Error::Command {
                context: "ingress holder",
                message,
            },
            None => e,
        });
    }
    let _ = std::fs::write(holder_pid_path(), pid.to_string());
    // the holder stays alive for the entire life of the infra — we don't wait on it.
    std::mem::forget(child);

    // waits for the holder to signal "ready" (or error) in the state file (~5s).
    for _ in 0..100 {
        if !pid_alive(pid) {
            teardown_locked();
            return Err(Error::Command {
                context: "ingress holder",
                message: "the netns holder died during startup".into(),
            });
        }
        match std::fs::read_to_string(status_path()) {
            Ok(s) if s.trim() == "pinned" => return Ok(pid),
            Ok(s) if s.trim_start().starts_with("err:") => {
                teardown_locked();
                return Err(Error::Command {
                    context: "ingress holder",
                    message: s.trim().trim_start_matches("err:").trim().to_string(),
                });
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    teardown_locked();
    Err(Error::Command {
        context: "ingress holder",
        message: "timeout waiting for the netns holder".into(),
    })
}

/// Re-pins namespaces that OUTLIVED their pin — the repair for ACH-015.
///
/// **The state this exists for, reproduced 3/3 on 2026-09-09.** `kill -9` the
/// pin (an OOM kill, a crash, an operator) and the namespaces do not die with
/// it: the control plane was started with `nsenter -t <pin> -U -m -n`, so it is
/// *inside* them and holds all three open. Every workload keeps its wire — the
/// bridge, the veths and the pinned `/run/netns/*` are all exactly where they
/// were. What is gone is the one process whose pid was the HANDLE to those
/// namespaces, and `holder.pid` now names a number nobody is using.
///
/// Before this function, that cost the node everything it had not already
/// started. `ensure_up_locked` saw no live pin, found a listener on the control
/// socket, and refused — correctly, because rebuilding from there would have
/// killed the live control plane and unplugged every workload on it. But the two
/// ways out it offered were "use the other root" (there is no other root) and
/// `net netns down` (which destroys precisely what the refusal was protecting).
/// So a single `kill -9` turned into a choice between a node that never accepts
/// another workload and a node that drops the ones it has. Measured, on both the
/// pod and the plain-container path: `net netns up` and
/// `container run --net <net>` both `rc=1`, forever.
///
/// **Why re-pinning is safe where rebuilding is not.** This does not create a
/// namespace, a bridge, a veth or a rule; it starts one process that enters the
/// namespaces that are already there and calls `pause()`. Nothing on the
/// dataplane moves, which is the same guarantee the control-plane restart in
/// `ensure_up_locked` already makes — this is that branch's mirror image, for
/// the half of the split that was assumed never to die.
///
/// **Why the userns can be re-entered at all**, given that
/// `reconcile_after_respawn` documents adoption as impossible: that entry is
/// about a *different* operation. Binding a dead holder's netns into a NEW
/// userns (`ip netns attach`) needs CAP_SYS_ADMIN over the userns that owns it,
/// and a fresh holder has none — that remains true. Here the owning userns is
/// still alive and we JOIN it, which is the same `nsenter` that `start_control`
/// has always done. Verified live before writing this: `nsenter -t <control> -U
/// -m -n` from the unprivileged CLI lands as uid 0 inside, and sees `delonix0`,
/// `tap0`, the pod's veth and `/run/netns/pod-rp`.
///
/// **Deliberately NOT attempted when the control socket is unreachable.** A
/// control process that is alive but wedged would need its own restart on top of
/// this, and that is a second failure mode with its own design (two control
/// processes must not end up sharing one socket). It has not been reproduced, so
/// it is not handled here — the caller only reaches this function with a live
/// listener answering.
///
/// Failure NEVER falls back to a rebuild: the pidfile we wrote is removed and
/// the half-started pin is signalled, leaving the caller exactly the state it
/// had. A `teardown_locked()` here — as `start_pin` does on the same timeout —
/// would kill the live control plane this function exists to preserve.
fn adopt_pin(control: i32) -> Result<i32> {
    let exe = engine_exe()?;
    let _ = std::fs::remove_file(status_path());
    let mut cmd = Command::new("nsenter");
    let child = crate::in_own_session(crate::leave_callers_descriptors(&mut cmd))
        .args([
            "-t",
            &control.to_string(),
            "-U",
            "-m",
            "-n",
            "--preserve-credentials",
            "--",
        ])
        .arg(&exe)
        .args(["netns", "pin"])
        // Same two variables, for the same reason, as every other child on this
        // path: inside the userns `geteuid()` is 0, so a pin left to compute the
        // paths itself would write its status where nobody is looking.
        .env("DELONIX_ROOT", base_root())
        .env(runtime_dir_env().0, runtime_dir_env().1)
        .env("DELONIX_INTERNAL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // A FILE, never the caller's stderr — the adopted pin outlives this
        // command exactly like the original one, and inheriting a pipe here
        // would hang `out=$(delonix …)` for the life of the infra (measured
        // 2026-08-15, see `start_pin`).
        .stderr(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(pin_log_path())
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null()),
        )
        .spawn()
        .map_err(|e| Error::Command {
            context: "spawn nsenter",
            message: e.to_string(),
        })?;
    let pid = child.id() as i32;
    let _ = std::fs::write(holder_pid_path(), pid.to_string());
    // Same as `start_pin`: the pin lives for the whole life of the infra.
    std::mem::forget(child);

    for _ in 0..100 {
        if !pid_alive(pid) {
            return Err(adopt_failed(
                pid,
                "the re-pinned holder died during startup",
            ));
        }
        match std::fs::read_to_string(status_path()) {
            Ok(s) if s.trim() == "pinned" => {
                // The status file is the infra's stage marker, and after an
                // adoption the infra is not merely pinned — the control plane
                // that kept these namespaces alive is still serving. Put it back
                // to what `start_control` last wrote, so the file does not claim
                // a state the node has been past for minutes.
                write_status("ready");
                return Ok(pid);
            }
            Ok(s) if s.trim_start().starts_with("err:") => {
                return Err(adopt_failed(
                    pid,
                    s.trim().trim_start_matches("err:").trim(),
                ));
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    Err(adopt_failed(
        pid,
        "timeout waiting for the re-pinned holder",
    ))
}

/// Undoes a failed [`adopt_pin`] and wraps `why`. Signals the candidate only if
/// it really is a pin (the [`should_signal`] rule), and removes the pidfile that
/// was written optimistically — a `holder.pid` naming a process that never
/// signalled `pinned` is the same lie the file existed to avoid.
fn adopt_failed(pid: i32, why: &str) -> Error {
    let argv = if pid_alive(pid) { proc_argv(pid) } else { None };
    let ours = argv
        .as_deref()
        .is_some_and(|a| proc_is_ours(PidKind::Pin, pid, a));
    if should_signal(PidKind::Pin, argv.as_deref(), ours) {
        // SAFETY: kill() with a pid confirmed alive AND confirmed ours.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    let _ = std::fs::remove_file(holder_pid_path());
    Error::Command {
        context: "ingress holder",
        message: format!(
            "{why}: this root's control plane is alive and still holds the namespaces, but \
             re-pinning them failed. The running workloads are untouched. Recover with \
             `delonix net netns down` followed by `delonix net netns up` — that DOES restart \
             every workload on the SDN."
        ),
    }
}

/// Starts the **single slirp** attached to the holder's netns (`tap0`), with an api-socket
/// for the Phase 4 `add_hostfwd`s. Waits for the `--ready-fd` before returning.
/// Whether the installed `slirp4netns` advertises `flag` (parsed once from its
/// `--help`). Lets us opt into hardening flags only when the binary supports them,
/// instead of passing an unknown flag that an older build would reject.
pub(crate) fn slirp_supports(flag: &str) -> bool {
    static HELP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let help = HELP.get_or_init(|| {
        let mut cmd = std::process::Command::new("slirp4netns");
        cmd.arg("--help");
        output_within(&mut cmd, std::time::Duration::from_secs(3)).unwrap_or_default()
    });
    help.contains(flag)
}

/// The stdout and stderr of `cmd`, or `None` when it did not exit within
/// `deadline` — then it is killed and reaped, never left running.
///
/// `slirp_supports` asked `slirp4netns --help` with a bare `output()`: no
/// ceiling, the caller's stdin and every descriptor it held. A `slirp4netns`
/// that does not answer — measured with a stand-in that only sleeps — held the
/// container's supervisor in that `output()` before any slirp was even spawned,
/// and `container start` hung until the battery's 90 s timeout killed it, the
/// supervisor and the container's init left behind (#1033). A probe that cannot
/// answer is read as «does not advertise the flag», which is what an older
/// slirp already got: the network comes up without the extra hardening.
fn output_within(cmd: &mut std::process::Command, deadline: std::time::Duration) -> Option<String> {
    let mut child = crate::leave_callers_descriptors(cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let o = child.wait_with_output().ok()?;
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&o.stderr));
    Some(s)
}

fn start_slirp(holder_pid: i32) -> Result<()> {
    let sock = slirp_sock_path();
    let _ = std::fs::remove_file(&sock);
    let mut fds = [0i32; 2];
    // SAFETY: pipe() fills 2 fds; -1 on failure is handled next.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(Error::Command {
            context: "pipe",
            message: "slirp ready-fd".into(),
        });
    }
    let (rd, wr) = (fds[0], fds[1]);
    // ADR-0082 phase 4: `--enable-ipv6` so `tap0` carries v6 and the `post`
    // masquerade can translate container v6 egress onto the host. INERT until the
    // HOST itself has a v6 default route — slirp masquerades onto a host with no v6
    // uplink and the packet dies there, exactly as before; the leg lights up on its
    // own the day the host gains v6 egress. Off entirely when v6 is disabled.
    let mut args = vec![
        "--configure".to_string(),
        "--mtu=65520".to_string(),
        "--disable-host-loopback".to_string(),
        format!("--ready-fd={wr}"),
        format!("--api-socket={}", sock.display()),
    ];
    if ipv6_enabled() {
        args.push("--enable-ipv6".to_string());
    }
    // Defence-in-depth, as podman rootless does by default: run slirp4netns in its
    // OWN mount namespace with all caps dropped (`--enable-sandbox`) and with a
    // seccomp filter (`--enable-seccomp`). Gated on the binary advertising each
    // flag, because builds older than 1.1 predate them and would refuse to start —
    // a stale slirp4netns must still bring the network up.
    if slirp_supports("--enable-sandbox") {
        args.push("--enable-sandbox".to_string());
    }
    if slirp_supports("--enable-seccomp") {
        args.push("--enable-seccomp".to_string());
    }
    args.push(holder_pid.to_string());
    args.push("tap0".to_string());
    // Only the ready fd goes with it: this slirp lives for the whole life of
    // the infra, and whoever happens to be the invocation that starts it must
    // not have its descriptors held open that long (see `spawn_holding_only`).
    let spawned = crate::spawn_holding_only(&mut crate::slirp_command(&args), wr);
    // SAFETY: the parent closes its write copy; only the slirp keeps it open.
    unsafe { libc::close(wr) };
    match spawned {
        Ok(child) => {
            // CAPPED WAIT. A bare `read` here could hang FOREVER: the EOF
            // only arrives if ALL copies of the write-end close, and a single grandchild of the
            // slirp inheriting the fd is enough for that to never happen. And the stakes rose: the
            // `slirp_attach` now runs BEFORE releasing the container (the network
            // has to be ready before the entrypoint), so a slirp that doesn't
            // signal hangs the entire `run`, with no log and no exit — the same class
            // as the console's `recv_fd` deadlock. 10s is more than enough (the slirp
            // signals in ms); after that we move on and the error surfaces downstream,
            // with a message, instead of a process hung forever.
            // BUG FOUND: this used to `read` unconditionally after the poll,
            // even on timeout — defeating the whole point of `wait_readable`.
            // With no data and no EOF (the exact condition the poll timed
            // out on), that bare `read` blocks INDEFINITELY, reintroducing
            // the deadlock this capped wait exists to prevent. Only read
            // when the fd is actually known-readable; always close it either way.
            if wait_readable(rd, 10_000) {
                let mut b = [0u8; 1];
                // SAFETY: reads 1 byte from a read-end already confirmed readable.
                unsafe {
                    libc::read(rd, b.as_mut_ptr() as *mut libc::c_void, 1);
                }
            } else {
                tracing::warn!("slirp4netns did not signal ready within 10s; the container network may not be operational");
            }
            // SAFETY: rd is a valid fd owned by this function either way.
            unsafe {
                libc::close(rd);
            }
            let _ = std::fs::write(slirp_pid_path(), (child.id() as i32).to_string());
            // the slirp lives for the entire life of the infra — we don't wait on it.
            std::mem::forget(child);
            // A new slirp has no hostfwd: the host ports of VIP Services
            // (ADR-0066 D6) come back here, the way a container's come back
            // when it is restarted.
            crate::service_lb::republish_all();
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

// ---- holder body (runs INSIDE the user+net+mount namespace) -----------------

/// Entry point of the **holder** (invoked by `delonix netns holder`, hidden).
/// Runs as root in the freshly-created userns/netns: sets up `delonix0`, enables
/// `ip_forward`, installs the ingress `nft` table, OPENS the control socket,
/// writes "ready" and **serves** container attach/detach requests (the netns/veth
/// factory). The netns lives as long as this process lives; SIGTERM (teardown)
/// kills it → the kernel frees the netns. On startup failure it writes `err:<msg>`.
/// The **pin**: owns the userns/netns/mountns and does nothing else, forever.
///
/// This is the whole point of the pin/control split. Before it, ONE process both
/// owned the namespaces and ran the control plane, so restarting the control
/// plane — an in-place upgrade, a crash, a `kill` — destroyed the netns and with
/// it every wire in it. Measured on a live VM: kill the old single-process
/// holder and the netns actually SURVIVES (the VM process keeps it alive, bridge
/// and taps and nft ruleset all intact) — what killed connectivity was the next
/// `ensure_up` throwing that netns away and building a fresh one.
///
/// So the pin never does anything that can fail after startup: no sockets, no
/// threads, no state. The only way it dies is a kill or the machine going down.
/// The control plane runs INSIDE it via `nsenter` and is free to come and go.
///
/// It also removes a whole class of upgrade hazard: the pin has no
/// version-specific behaviour, so a pin from an older build plus a control from a
/// newer one is safe by construction (see `stale_holder_message` for what that
/// used to cost).
pub fn pin_main() -> ! {
    // The longest-lived process this engine has: it holds the namespaces for
    // the whole life of the infra and never restarts. See `alloc_tuning`.
    delonix_node::alloc_tuning::limit_malloc_arenas();
    if let Some(sync) = std::env::var_os(crate::pin_userns::SYNC_ENV) {
        if let Err(reason) = crate::pin_userns::enter_namespaces(&sync.to_string_lossy()) {
            write_status(&format!("err: {reason}"));
            std::process::exit(1);
        }
    }
    write_status("pinned");
    // Nothing to serve, nothing to poll — just stay alive holding the namespaces.
    loop {
        // SAFETY: `pause()` only returns on a signal; no arguments, no state.
        unsafe {
            libc::pause();
        }
    }
}

/// The background threads [`control_main`] starts, each with the name that
/// identifies it in a diagnostic.
///
/// # Why a roster and not two `spawn` calls
///
/// Whether the RA emitter runs AT ALL is a security decision, and taken inline in
/// `control_main` it is a decision no test can read: that function is `-> !`, it
/// binds the control socket and it never returns. Returning the roster makes the
/// same decision an ordinary value, which is what
/// `the_ra_emitter_only_runs_when_ipv6_is_opted_in` asserts.
///
/// The names are what the test matches on. Comparing function pointers would be
/// the obvious alternative and is not one — `clippy::fn_address_comparisons`
/// rejects it, and rightly: equality of `fn` items is not guaranteed.
fn control_plane_threads() -> Vec<(&'static str, fn())> {
    // ingress DNS server (resolves container/VM names), and the VIP readiness
    // prober + dataplane sync (ADR-0066 D8 a) — both unconditional: the prober is
    // idle on a node that has never served a VIP, and its first round re-syncs the
    // dataplane from the records, which is the control-start trigger.
    let mut threads: Vec<(&'static str, fn())> = vec![
        ("dns", dns_server_main),
        ("vip", crate::service_lb::prober_main),
    ];
    // Router Advertisements emitter (SLAAC IPv6 for VMs/containers) — runs whenever
    // the v6 SDN is on, which ADR-0082 phase 4 makes the DEFAULT (off only under
    // `DELONIX_DISABLE_IPV6`).
    //
    // GATED HERE on `ipv6_enabled()`: emitting RAs is correct only when the v6
    // dataplane actually governs the prefix it announces. Phase 4 fills the v6 sets
    // from the ULA IPAM and the `inet` table renders both families (see the long note
    // on `ipv6_enabled`), so a SLAAC `/64` on an ingress bridge is now backed by the
    // same ingress/egress/`policy deny`/isolation rules as v4. Before phase 4 this
    // same emitter ran UNCONDITIONALLY while the v6 side was empty — announcing a
    // prefix governed by a single blanket drop, an invitation to an east-west bypass
    // — which is why the gate exists and why it must stay tied to `ipv6_enabled()`.
    //
    // The emitter is a plain control-plane thread, not a ruleset, so a gate is the
    // whole fix: the holder is restartable and re-reads this on every start. The
    // build-once problem that forced a reconciler on `ingress_table_ruleset`
    // (single caller, no `flush` on reattach) does not reach here.
    if ipv6_enabled() {
        threads.push(("ra", ra_sender_main));
    }
    threads
}

/// The **control plane**, running inside the pin's namespaces: control socket,
/// DNS, the per-bridge DHCP servers, and Router Advertisements when — and only
/// when — the v6 SDN is opted in (see [`control_plane_threads`]).
///
/// Restartable by design. On a FRESH netns it builds the infra; on one that is
/// already configured (the pin survived, only this process restarted) it
/// reattaches instead — see `setup_infra_netns` for why re-running the build
/// would be actively destructive.
pub fn control_main() -> ! {
    // Measured on the host this was written against: 637 MB of `VmSize` and
    // nine 64 MiB arenas, for 2.3 MB of RSS and six threads. See `alloc_tuning`.
    delonix_node::alloc_tuning::limit_malloc_arenas();
    let started = reattach_or_setup_infra_netns().and_then(|_| {
        let _ = std::fs::remove_file(control_sock_path());
        let listener =
            std::os::unix::net::UnixListener::bind(control_sock_path()).map_err(|e| {
                Error::Command {
                    context: "control socket",
                    message: e.to_string(),
                }
            })?;
        // only the engine's uid can talk to the holder: 0600 + SO_PEERCRED (control_loop).
        use std::os::unix::fs::PermissionsExt;
        let _ =
            std::fs::set_permissions(control_sock_path(), std::fs::Permissions::from_mode(0o600));
        Ok(listener)
    });
    match started {
        Ok(listener) => {
            for (name, thread_main) in control_plane_threads() {
                tracing::debug!(thread = name, "starting a control-plane thread");
                std::thread::spawn(thread_main);
            }
            // only now do we signal ready — the control socket already accepts connections.
            write_status("ready");
            control_loop(listener); // never returns (until SIGTERM)
        }
        Err(e) => {
            write_status(&format!("err: {e}"));
            std::process::exit(1);
        }
    }
}

/// How long the holder waits for a client to finish sending its command line,
/// and for it to drain the reply.
///
/// BUG FIXED HERE: `control_loop` serves ONE connection at a time (deliberately
/// — it is the netns/veth/nft factory and those operations must not interleave),
/// and it used to `read_line` with **no deadline at all**. A client that
/// connected and never completed a line therefore blocked the holder *forever*,
/// and with it the control plane of every container on the node: no attach, no
/// detach, no publish, no firewall, no `cni-add`. Nothing ever recovered it —
/// there was no timeout to expire and no second thread to make progress.
///
/// It does not take a malicious peer (`SO_PEERCRED` already restricts callers to
/// the engine's own uid). The reachable trigger is ordinary: `control_query`
/// does `connect` then `write`, so any CLI descheduled, `SIGSTOP`ped, or
/// OOM-throttled in that window wedges the node. This is the same class of hang
/// that `recv_fd` already grew an `SO_RCVTIMEO` for; the holder simply never got
/// the same treatment.
///
/// Generous on purpose: the client has already written its command before the
/// holder is scheduled in the normal case, so this only ever fires on a peer
/// that is genuinely stuck. It matches the client's own 5s read timeout in
/// `control_query`.
const CONTROL_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Largest command line the holder accepts on the control socket.
const CONTROL_LINE_MAX: u64 = 64 * 1024;

/// Reads ONE command line from a control connection, bounded by
/// [`CONTROL_IO_TIMEOUT`]. `None` when the peer sent nothing in time, hung up,
/// or the deadline could not be armed — in every case the caller drops the
/// connection and moves on to the next one instead of blocking the holder.
///
/// Extracted from `control_loop` so the deadline is exercisable by a test
/// without standing up a real holder (which would need a userns/netns and would
/// run `nft` for real).
/// How long a caller waits for the holder's reply. Generous on purpose: the
/// holder serializes every mutating command, so under a burst the wait is the
/// queue ahead of you, not a hang. It is bounded anyway — a caller that waits
/// forever on a wedged holder is the failure this whole pair of timeouts exists
/// to avoid.
const CONTROL_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn read_control_line(stream: &std::os::unix::net::UnixStream) -> Option<String> {
    use std::io::{BufRead, BufReader, Read};
    // Fail CLOSED: if the deadline cannot be armed we refuse the connection
    // rather than fall back to the unbounded read this exists to prevent.
    stream.set_read_timeout(Some(CONTROL_IO_TIMEOUT)).ok()?;
    let mut line = String::new();
    // The deadline bounds the TIME, not the SIZE: within 5 s a peer can still
    // stream a newline-less gigabyte and `read_line` keeps growing the String
    // in the one thread that serves the node's whole control plane. A real
    // command is a few hundred bytes; a line that fills the cap is refused.
    match BufReader::new(stream.take(CONTROL_LINE_MAX)).read_line(&mut line) {
        Ok(n) if n as u64 >= CONTROL_LINE_MAX && !line.ends_with('\n') => None,
        Ok(0) => None, // peer hung up without sending anything
        Ok(_) => Some(line),
        Err(_) => None, // includes WouldBlock/TimedOut once the deadline fires
    }
}

/// Accepts connections on the control socket and serves one command per connection (the netns/veth
/// factory). Runs INSIDE the holder, so the `ip`/`ip netns` operations stay
/// in the infra netns without `nsenter`. Synchronous (one attach at a time — sufficient).
///
/// Both halves of the exchange are bounded by [`CONTROL_IO_TIMEOUT`] — see there
/// for why. **Residual, deliberately not closed here**: a `handle_control` that
/// itself hangs (an `nft`/`ip` blocked on a netlink lock) still stalls the loop.
/// Fixing that needs the dispatch to move off this thread, which would break the
/// serialization the factory depends on — a separate change with its own design,
/// not a timeout.
/// How long a caller waits for a MUTATING command before being told the factory
/// is busy. Generous: a legitimate `cni-add` runs external plugins, and an
/// `attach` runs several `ip` invocations.
const CONTROL_WORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Verbs that only READ holder state and mutate nothing.
///
/// These are the ones worth serving off the serialized worker: they cannot
/// corrupt the netns/veth/nft factory by interleaving, and keeping them
/// answerable is what lets an operator still SEE the node while a mutating
/// command is stuck. Anything not listed here is treated as mutating —
/// fail-closed, so a verb added later is serialized by default rather than
/// silently racing the factory.
fn is_readonly_verb(line: &str) -> bool {
    matches!(
        line.split_whitespace().next().unwrap_or(""),
        "ping"
            | "has-netns"
            | "fwstats"
            | "fwsummary"
            | "egress-show"
            | "netroute-show"
            | "l4guard-show"
            | "br-netfilter-check"
            | "svc-state"
    )
}

/// Accepts connections on the control socket and serves one command per connection (the netns/veth
/// factory). Runs INSIDE the holder, so the `ip`/`ip netns` operations stay
/// in the infra netns without `nsenter`.
///
/// **Mutating commands are still strictly serialized** — they are the netns/veth/
/// nft factory and interleaving them would corrupt state. What changed is WHERE
/// that serialization lives: a single dedicated worker owns it, instead of it
/// being an accidental property of running everything on the accept thread.
///
/// That distinction buys two things a hung `nft`/`ip` used to take away:
///
///  * **the accept loop keeps accepting**, so a caller gets a clear
///    `holder busy` after [`CONTROL_WORK_TIMEOUT`] instead of hanging forever
///    on a socket that will never answer;
///  * **read-only verbs keep being served** ([`is_readonly_verb`]) — `ping`,
///    `has-netns`, `fwstats`, `egress-show` — so the node stays observable, and
///    `net netns up`'s reconciliation can still ask which containers are served,
///    while a mutation is wedged.
///
/// **What it does NOT do, deliberately stated**: it cannot make a hung
/// `handle_control` harmless. The worker is single by design, so a command
/// stuck in a netlink lock still blocks every LATER mutation — they now fail
/// with a bounded, diagnosable error rather than never returning. Turning that
/// into real progress needs the factory itself to become interruptible, which
/// is a different piece of work.
fn control_loop(listener: std::os::unix::net::UnixListener) -> ! {
    use std::io::Write;
    use std::sync::mpsc;

    // Bounded: a flood of mutating commands must not grow memory without limit
    // while the worker is busy. Callers beyond the queue get the same busy
    // error as a timeout, which is the truth.
    let (tx, rx) = mpsc::sync_channel::<(String, mpsc::SyncSender<String>)>(64);
    std::thread::spawn(move || {
        // THE serialization point. Every mutating command in the holder runs
        // here, one at a time, in arrival order — exactly the invariant the
        // single-threaded accept loop used to provide by accident.
        for (line, reply_to) in rx {
            let _ = reply_to.try_send(handle_control(line.trim()));
        }
    });

    // SAFETY: geteuid() has no preconditions.
    let own_uid = unsafe { libc::geteuid() };
    for conn in listener.incoming() {
        let Ok(mut stream) = conn else { continue };
        // SO_PEERCRED: only accepts commands from the engine's own uid — prevents a
        // non-privileged local user from driving the holder / injecting nft (CAP_NET_ADMIN).
        if peer_uid(&stream) != Some(own_uid) {
            continue;
        }
        let Some(line) = read_control_line(&stream) else {
            // Say it instead of hanging up mute. A silent close reaches the caller
            // as an EMPTY reply, and an empty reply used to print an error with
            // nothing after the colon. The peer that never wrote is usually one
            // that lost the CPU race under load, not an attacker — it deserves a
            // sentence it can act on. (The `SO_PEERCRED` mismatch above stays
            // silent on purpose: that one IS the hostile case, and it gets no
            // oracle.)
            let _ = stream.set_write_timeout(Some(CONTROL_IO_TIMEOUT));
            let _ = stream.write_all(
                b"err: no command received within the read deadline - the caller was too slow, or hung up\n",
            );
            continue;
        };
        let line = line.trim().to_string();

        let reply = if is_readonly_verb(&line) {
            // Cheap and non-mutating: answer here so the node stays observable
            // even while the factory is busy.
            handle_control(&line)
        } else {
            let (rtx, rrx) = mpsc::sync_channel::<String>(1);
            match tx.try_send((line, rtx)) {
                Ok(()) => rrx.recv_timeout(CONTROL_WORK_TIMEOUT).unwrap_or_else(|_| {
                    format!(
                        "err: holder busy — a network operation has been running for over {}s; \
                         inspect with `delonix net netns status` and see if an `nft`/`ip` is stuck\n",
                        CONTROL_WORK_TIMEOUT.as_secs()
                    )
                }),
                Err(_) => "err: holder busy — too many network operations queued\n".to_string(),
            }
        };

        // The reply is a single short line, but a peer that never reads it would
        // otherwise be able to block the holder in `write_all` once the socket
        // buffer filled — the same wedge from the other direction.
        let _ = stream.set_write_timeout(Some(CONTROL_IO_TIMEOUT));
        let _ = stream.write_all(reply.as_bytes());
    }
    std::process::exit(0);
}

/// A strict dotted IPv4 address — `std`'s parser, which refuses the `+1`
/// octets and the short forms `Cidr::parse_addr`/`Cidr::parse` tolerate.
fn control_ipv4_ok(s: &str) -> bool {
    s.parse::<std::net::Ipv4Addr>().is_ok()
}

/// A strict `a.b.c.d/len` — the address strict as above, the length digits
/// only, and the whole thing a prefix [`crate::Cidr`] accepts.
/// A VM tap name exactly as [`vm_tap_name`] builds it: `vt` and eight
/// lower-case hex digits.
fn control_vm_tap_ok(s: &str) -> bool {
    s.len() == 10
        && s.starts_with("vt")
        && s[2..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn control_ipv4_cidr_ok(s: &str) -> bool {
    let Some((addr, len)) = s.split_once('/') else {
        return false;
    };
    control_ipv4_ok(addr)
        && !len.is_empty()
        && len.bytes().all(|b| b.is_ascii_digit())
        && crate::Cidr::parse(s).is_some()
}

/// A count sent as bare decimal digits (`u64` so the holder never truncates
/// what the host computed). `str::parse` alone would also take a leading `+`.
fn control_count_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 20
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u64>().is_ok()
}

/// **Every token of a control line, checked BEFORE the dispatch runs a single
/// command** (S4 of the NaaS audit, doc 62 §6 P1).
///
/// The holder is mapped-root with `CAP_NET_ADMIN` over the infra netns, and
/// each token below lands verbatim in an `ip`/`tc`/`wg`/`nft` argv — or, for
/// the WireGuard interface, in a FILE NAME. `SO_PEERCRED` limits who may speak
/// on the socket, not what a value that came from a manifest or a flag is
/// allowed to be. Before this, `attach`'s `ip`/`gateway`, `netrate`'s `burst`
/// and every WireGuard field reached their command unchecked:
///
/// * a token that starts with `-` is read by `ip`/`tc`/`wg` as an OPTION —
///   `sanitize` keeps `-` (it is a legal interface character), so even the
///   sanitized names were exposed.
///
/// Two layers: a universal one (no argv-bound token may start with `-`; the
/// only exception is the literal `-` placeholder for «none») and a
/// typed one per verb for the fields that are not names. Names keep going
/// through `sanitize` at their `do_*`, as before.
///
/// **Compatibility**: the wire format does not change — every line a client of
/// this build or an older one legitimately sends passes. What changes is that
/// a holder started from THIS binary refuses values it used to pass on. A
/// holder still running from an older binary keeps the old behaviour until it
/// is respawned (`delonix net netns down` + `up`); the client needs nothing.
fn validate_control_tokens(parts: &[&str]) -> Result<()> {
    let refuse = |field: &str, v: &str| {
        Err(Error::InvalidControlCommand(format!(
            "control token refused: {field} {v:?}"
        )))
    };
    let Some((verb, args)) = parts.split_first() else {
        return Ok(());
    };
    // The logical namespace is the one token that never reaches an argv: it is
    // canonicalised by `namespace_isolation_key` and HASHED into a set name.
    // Holding it to the option rule would refuse a namespace the rest of the
    // engine accepts, for no gain.
    let ns_pos = match (*verb, args.len()) {
        ("attach", 5) | ("vmtap", 5) => Some(4),
        ("attach-extra", 6) => Some(5),
        _ => None,
    };
    for (i, t) in args.iter().enumerate() {
        if Some(i) != ns_pos && t.starts_with('-') && *t != "-" {
            return refuse("option-like", t);
        }
    }
    match parts {
        ["attach", _, ip, _, gw] | ["attach", _, ip, _, gw, _] => {
            if !control_ipv4_ok(ip) {
                return refuse("attach ip", ip);
            }
            if !control_ipv4_ok(gw) {
                return refuse("attach gateway", gw);
            }
        }
        ["attach-extra", _, _, ip, _, gw] | ["attach-extra", _, _, ip, _, gw, _] => {
            if !control_ipv4_ok(ip) {
                return refuse("attach-extra ip", ip);
            }
            if !control_ipv4_ok(gw) {
                return refuse("attach-extra gateway", gw);
            }
        }
        ["vmtap", _, _, gw] | ["vmtap", _, _, gw, _, _] | ["vxlan", _, _, _, gw, _] => {
            if !control_ipv4_ok(gw) {
                return refuse("gateway", gw);
            }
            if let ["vmtap", _, _, _, ip, _] = parts {
                if !control_ipv4_ok(ip) {
                    return refuse("vmtap ip", ip);
                }
            }
        }
        ["spoofbind", _, ip, mac] => {
            if !control_ipv4_ok(ip) {
                return refuse("spoofbind ip", ip);
            }
            if *mac != "-" && !control_mac_ok(mac) {
                return refuse("spoofbind mac", mac);
            }
        }
        ["spoofallow", _, cidrs] if *cidrs != "-" => {
            for c in cidrs.split(',') {
                if !control_ipv4_cidr_ok(c) {
                    return refuse("spoofallow prefix", c);
                }
            }
        }
        // ADR-0121 D2. The port must be a VM tap as `vm_tap_name` spells it, so
        // this verb can never re-point a container's (`vh*`) prefixes, which
        // `spoofallow` owns.
        ["spoofallowtap", tap, cidrs] => {
            if !control_vm_tap_ok(tap) {
                return refuse("spoofallowtap tap", tap);
            }
            if *cidrs != "-" {
                for c in cidrs.split(',') {
                    if !control_ipv4_cidr_ok(c) {
                        return refuse("spoofallowtap prefix", c);
                    }
                }
            }
        }
        ["netrate", _, rate, burst] => {
            if !control_count_ok(rate) {
                return refuse("netrate rate", rate);
            }
            if !control_count_ok(burst) {
                return refuse("netrate burst", burst);
            }
        }
        ["l4guard", rate, max] => {
            if !control_count_ok(rate) || rate.parse::<u32>().is_err() {
                return refuse("l4guard rate", rate);
            }
            if !control_count_ok(max) || max.parse::<u32>().is_err() {
                return refuse("l4guard max", max);
            }
        }
        ["wg-sync", port, key, addrs, peers] => {
            if !control_count_ok(port) || port.parse::<u16>().map_or(true, |p| p == 0) {
                return refuse("wg-sync port", port);
            }
            if *key != "-" && !crate::wg::valid_wg_key(key) {
                // Never echo a private key back, not even a malformed one.
                return refuse("wg-sync private key", "<redacted>");
            }
            if crate::overlay::Tunnel::decode(addrs, peers).is_none() {
                return refuse("wg-sync tunnel", &format!("{addrs} {peers}"));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Dispatches a control command (`attach <netns> <ip>`, `detach <netns>`,
/// `ping`) and returns the reply (`ok\n` or `err: <msg>\n`).
fn handle_control(line: &str) -> String {
    let parts: Vec<&str> = line.split_whitespace().collect();
    // Before ANY branch below, the read-only queries included: see
    // `validate_control_tokens`.
    if let Err(e) = validate_control_tokens(&parts) {
        return format!("err: {e}\n");
    }
    // CNI (rootless): the plugin runs HERE, in the holder — mapped-root and owner of the netns
    // (the host, the user's uid, wouldn't have CAP_NET_ADMIN in it). `cni-add` returns
    // the assigned IP in the reply body (`ok <cidr>`), for the host to register.
    // Four tokens (no pod identity) OR five (the `CNI_ARGS` hex, from a sender
    // that had the pod's namespace/name). Both accepted, so the host and holder
    // can differ in age without the attach failing.
    if let Some((netns, id, ifname, hex, args)) = parse_cni_add(&parts) {
        return match do_cni_add(netns, id, ifname, hex, args.as_deref()) {
            Ok(ip) => format!("ok {ip}\n"),
            Err(e) => format!("err: {e}\n"),
        };
    }
    // Query: FQDN IPs currently learned (in the nft set) for the bridge — for
    // `egress show`. Runs in the holder (owner of the netns where the set lives).
    if let ["egress-show", bridge] = parts.as_slice() {
        return format!("ok {}\n", egress_set_members(bridge).join(","));
    }
    // Query: the container's firewall chain WITH its counters, for `ingress/egress ls`.
    // Hex-encoded because the reply is a single line and an nft listing is not — the
    // same encoding the `firewall` command already uses in the other direction.
    if let ["fwstats", ip] = parts.as_slice() {
        if !is_sdn_workload_ip(ip) {
            return "err: IP outside the ingress space\n".to_string();
        }
        let listing = crate::capture(
            "nft",
            &[
                "list",
                "chain",
                INGRESS_FAMILY,
                INGRESS_TABLE,
                &fw_chain_name(ip),
            ],
        )
        .unwrap_or_default();
        return format!("ok {}\n", hex_encode(listing.as_bytes()));
    }
    // Query: the DNAT rules and the blocked set, for the control-plane firewall
    // summary. Read-only, and on the holder because the `dlxing` table
    // lives in its netns.
    //
    // Returns BOTH listings in one response, separated by `|`: the caller
    // wants the full picture, and two round-trips to the holder would give two snapshots
    // from different instants — with a publish happening in between, the
    // summary would show a port that no longer exists next to a block that
    // did not yet exist.
    if let ["fwsummary"] = parts.as_slice() {
        let pre = crate::capture(
            "nft",
            &["list", "chain", INGRESS_FAMILY, INGRESS_TABLE, "pre"],
        )
        .unwrap_or_default();
        let blocked = crate::capture(
            "nft",
            &["list", "set", INGRESS_FAMILY, INGRESS_TABLE, "blocked"],
        )
        .unwrap_or_default();
        return format!(
            "ok {}|{}\n",
            hex_encode(pre.as_bytes()),
            hex_encode(blocked.as_bytes())
        );
    }
    // Query: the LIVE exemption map, for `stack ls`/`network route ls`. Read-only
    // and hex-encoded for the same reason as `fwstats` — an nft listing is not
    // one line.
    if let ["netroute-show"] = parts.as_slice() {
        let listing = crate::capture(
            "nft",
            &["list", "map", INGRESS_FAMILY, INGRESS_TABLE, NETPAIR_MAP],
        )
        .unwrap_or_default();
        return format!("ok {}\n", hex_encode(listing.as_bytes()));
    }
    // Query: the L4 DDoS guard's live rules (with counters), for `net l4guard
    // status`. Filtered to the two meter rules `do_l4guard` writes — the
    // `forward` chain also carries the base accept/drop policy and every
    // `NetworkRoute` exemption, and neither is this command's business.
    if let ["l4guard-show"] = parts.as_slice() {
        let listing = crate::capture(
            "nft",
            &["list", "chain", INGRESS_FAMILY, INGRESS_TABLE, "forward"],
        )
        .unwrap_or_default();
        let filtered: String = listing
            .lines()
            .filter(|l| l.contains("dlx_conn_rate") || l.contains("dlx_conn_count"))
            .collect::<Vec<_>>()
            .join("\n");
        return format!("ok {}\n", hex_encode(filtered.as_bytes()));
    }
    // Query: is the intra-bridge traffic between two containers on the SAME
    // network actually being filtered? Namespace isolation (`@dlxns_*`) and
    // the per-container firewall (`fwcont`) live in the `forward` hook, and a
    // bridged packet only reaches an IP hook — where `forward` lives — when
    // `br_netfilter` is loaded AND `net.bridge.bridge-nf-call-iptables=1`.
    // Without it EVERY rule still installs, `nft list` shows it, and the
    // traffic walks straight past it: measured 2026-08-12 (see the
    // `br_netfilter` section of AGENTS.md — namespace isolation is INERT
    // without it). Read in the
    // HOLDER's netns on purpose — this sysctl is per-netns since Linux 4.x,
    // so the value that matters is the one the dataplane itself sees, not
    // whatever the CLI's own netns happens to report.
    if let ["br-netfilter-check"] = parts.as_slice() {
        let active = std::fs::read_to_string("/proc/sys/net/bridge/bridge-nf-call-iptables")
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        return format!("ok {}\n", if active { "1" } else { "0" });
    }
    // Query: what each `VirtualIP` Service serves right now — the prober's last
    // round (ADR-0066 F3). Read-only, hex JSON for the one-line reply.
    if let ["svc-state"] = parts.as_slice() {
        return format!("ok {}\n", crate::service_lb::state_reply());
    }
    let res = match parts.as_slice() {
        ["ping"] => Ok(()),
        // Re-evaluate every `VirtualIP` Service now and rewrite the VIP
        // dataplane (ADR-0066 D7): sent by the CLI on apply/delete.
        ["svcsync"] => crate::service_lb::sync_now(true),
        // ADR-0013 tier B: a declared route between two networks. One ELEMENT in
        // the exemption map — the spike proved the forwarding already exists and
        // an explicit pair drop is what closes it, so opening a path is not a
        // dataplane, it is an exemption.
        ["netroute", op, a, b] => do_netroute(op, a, b).map(|()| sync_all_workload_routes()),
        // 5 tokens = `default` namespace (compat with the old client); 6 = namespaced.
        ["attach", netns, ip, bridge, gateway] => do_attach(netns, ip, bridge, gateway, "default"),
        ["attach", netns, ip, bridge, gateway, ns] => do_attach(netns, ip, bridge, gateway, ns),
        // Reconciliation after a holder respawn: adopt the netns of a container
        // that is STILL RUNNING (by pid) instead of creating a fresh one. See
        // `do_reattach`. A holder from an older binary does not know this verb
        // and answers `err:` — the caller reports it rather than pretending the
        // container was recovered.
        // Does this holder already serve that netns? Lets the host side skip
        // containers that are healthy, so reconciliation is idempotent and an
        // explicit `net netns up` on a working system does not tear down and
        // rebuild every container's wire for nothing.
        ["has-netns", netns] => {
            let name = sanitize(netns);
            return if std::path::Path::new(&format!("/run/netns/{name}")).exists() {
                "ok yes\n".to_string()
            } else {
                "ok no\n".to_string()
            };
        }
        ["detach", netns] => do_detach(netns),
        // Takes the IP out of `@dlxall`/`@dlxns_*`. Its OWN line, and not part of `detach`,
        // for two reasons: `detach` carries no address, and `unfirewall` (which does) is
        // also sent by `clear_firewall` for a container that is still very much alive —
        // hanging the removal there would evict a live peer from the namespace sets.
        // Additive and sent best-effort, so an older holder just refuses it and behaves
        // exactly as before (it leaks, as it always did) instead of failing the teardown.
        ["nsleave", ip] => {
            ns_set_leave(ip);
            // Out of every VIP map before the detach returns (ADR-0066 D7).
            crate::service_lb::forget_address(ip);
            Ok(())
        }
        ["cni-del", netns, id, ifname, hex] => do_cni_del(netns, id, ifname, hex),
        // live multi-homing (rootless): connects/disconnects an ADDITIONAL network to a
        // container already running (extra veth to the private network's bridge).
        // 6 tokens = `default` namespace (compat with an older client, same shape as
        // `attach` above); 7 = namespaced.
        ["attach-extra", netns, ifname, ip, bridge, gateway] => {
            do_attach_extra(netns, ifname, ip, bridge, gateway, "default")
                .map(|()| sync_workload_routes_of(netns))
        }
        ["attach-extra", netns, ifname, ip, bridge, gateway, ns] => {
            do_attach_extra(netns, ifname, ip, bridge, gateway, ns)
                .map(|()| sync_workload_routes_of(netns))
        }
        ["detach-extra", netns, ifname] => {
            do_detach_extra(netns, ifname).map(|()| sync_workload_routes_of(netns))
        }
        // live bandwidth limit (rootless): shaping on the infra-side veth
        // (download via tbf at the root, upload via ingress police).
        ["netrate", vh, rate, burst] => do_netrate(vh, rate, burst),
        ["netrate-clear", vh] => {
            do_netrate_clear(vh);
            Ok(())
        }
        ["netdel", bridge] => do_netdel(bridge),
        ["vmtap", tap, bridge, gateway] => do_vmtap(tap, bridge, gateway, None, None),
        // Namespaced form. Same compat idiom `attach`/`attach-extra` already use:
        // the short line keeps working against an older holder, only the
        // namespaced one needs the newer binary.
        ["vmtap", tap, bridge, gateway, ip, ns] => {
            do_vmtap(tap, bridge, gateway, Some(ip), Some(ns))
        }
        ["vmtapdel", tap] => do_vmtapdel(tap),
        // Anti-spoofing (see `SPOOF_TABLE`). `spoofbind` pins a VM tap the
        // client names; containers are pinned by `attach` itself.
        ["spoofbind", port, ip, mac] => {
            let port = sanitize(port);
            spoof_bind(&port, ip, (*mac != "-").then_some(*mac))
        }
        ["spoofoff", netns] => {
            spoof_off_port(&vh_name(&sanitize(netns)));
            Ok(())
        }
        ["spoofallowtap", tap, cidrs] => {
            let list: Vec<&str> = if *cidrs == "-" {
                Vec::new()
            } else {
                cidrs.split(',').collect()
            };
            spoof_allow_port(tap, &list)
        }
        ["spoofallow", netns, cidrs] => {
            let port = vh_name(&sanitize(netns));
            let list: Vec<&str> = if *cidrs == "-" {
                Vec::new()
            } else {
                cidrs.split(',').collect()
            };
            spoof_allow_port(&port, &list)
        }
        ["publish", proto, host_port, cip, cport] => do_publish(proto, host_port, cip, cport),
        // 2 tokens = every proto on the port (teardown); 3 = only that proto.
        ["unpublish", host_port] => do_unpublish(host_port, None),
        ["unpublish", host_port, proto] => do_unpublish(host_port, Some(proto)),
        ["firewall", _netns, ip, hex] => do_firewall(ip, hex),
        ["unfirewall", ip] => do_unfirewall(ip),
        ["egress", policy] => do_egress(policy),
        ["egress-net", bridge, policy] => do_egress_net(bridge, policy),
        ["egress-host", bridge, suffix] => do_egress_host(bridge, suffix, false),
        ["egress-host-rm", bridge, suffix] => do_egress_host(bridge, suffix, true),
        ["l4guard", rate, max] => {
            do_l4guard(rate.parse().unwrap_or(50), max.parse().unwrap_or(200))
        }
        ["l4guard-clear"] => {
            clear_l4guard();
            Ok(())
        }
        // The node's one tunnel, whole (ADR-0154): it lives in the infra netns.
        ["wg-sync", port, key, addrs, peers] => crate::overlay::Tunnel::decode(addrs, peers)
            .ok_or_else(|| Error::InvalidControlCommand("wg-sync: not a tunnel".to_string()))
            .and_then(|want| crate::wg::sync(key, port.parse().unwrap_or(OVERLAY_WG_PORT), &want)),
        // VXLAN uplink of an overlay network (the L2 shared between nodes). `dsts` = the
        // FDB destinations (`wg_ip` if encrypted, otherwise `node_ip`; `-` = no peers).
        ["vxlan", dev, vni, bridge, gateway, dsts] => do_vxlan(dev, vni, bridge, gateway, dsts),
        // Dropping ONE peer, which the `vxlan` verb above cannot express: it
        // seeds what is missing and never removes, so a shrinking peer list was
        // silently a no-op. An OLD holder answers `err:` to both of these, and
        // the caller reports that rather than pretending the peer is gone.
        ["vxlan-peer-del", dev, dst] => do_vxlan_peer_del(dev, dst),
        // The verb only: a tunnel's line carries the node's private key, and this
        // text reaches the caller's terminal and its log.
        _ => Err(Error::InvalidControlCommand(format!(
            "invalid control command: {:?}",
            line.split_whitespace().next().unwrap_or_default()
        ))),
    };
    match res {
        Ok(()) => "ok\n".to_string(),
        Err(e) => format!("err: {e}\n"),
    }
}

/// Ensures a network's BRIDGE in the infra netns: creates `<bridge>` with the
/// holder's own address on it if missing, and ISOLATES it from the other
/// delonix bridges (forward drop between networks, like docker) — but egress (oifname tap0)
/// and intra-network communication remain. Idempotent.
///
/// `fallback_addr` is used ONLY for a bridge with no `NetDef` — the infra bridge,
/// which is not a user network and has no registry entry. For every other bridge
/// the registry is the authority and the argument is not consulted. It is named
/// for what it does: an earlier shape took a `gateway` and then silently ignored
/// it, which is how `reexec_start` came to use its `id` in place of the `netns`
/// it was handed and work only by coincidence.
///
/// **The bridge's address is never the DECLARED gateway.** The holder has to keep
/// an address on the network it routes and masquerades for; a declared gateway
/// only changes the default route the workloads receive. Confusing the two would
/// put the appliance's address on the holder's bridge and leave the holder with
/// no way to speak on its own network.
fn ensure_net_bridge(bridge: &str, fallback_addr: &str) -> Result<()> {
    let exists = crate::capture("ip", &["link", "show", bridge])
        .map(|o| o.contains(bridge))
        .unwrap_or(false);
    // The length comes from the network's PREFIX and is no longer a fixed `/16`. With the
    // fixed one, a `172.20.4.0/22` network produced `ip addr add
    // 172.20.4.1/16` — a bridge whose address declares a network four
    // thousand times larger than the one that exists, overlapping everything
    // in 172.20.x. Measured when wiring layer A: `create` passed and
    // the first container failed on attach.
    // The prefix comes from the registry, via the bridge — the same path this function
    // already uses further down to re-apply egress. Without a `NetDef` (the infra
    // bridge, which is not a user network) the historical /16 is the right
    // answer and not a guess: it is what `INFRA_CIDR` declares.
    //
    // Computed OUTSIDE the `if !exists` because the DHCP server below has to
    // start from exactly the same address: deriving it twice is how the
    // server would end up leasing on a different network from the one the bridge
    // is addressed on.
    let cidr = cidr_of_bridge(bridge);
    let gateway = cidr
        .and_then(|c| c.gateway())
        .unwrap_or_else(|| fallback_addr.to_string());
    let gateway = gateway.as_str();
    if !exists {
        run("ip", &["link", "add", bridge, "type", "bridge"])?;
        let plen = cidr.map(|c| c.len).unwrap_or(16);
        crate::netlink::addr_add(bridge, &format!("{gateway}/{plen}"))?; // KRN-0001
        crate::netlink::link_set_up(bridge)?; // KRN-0001: native netlink
                                              // IPv6 (ULA): gateway on the bridge + v6 forwarding (best-effort),
                                              // only for a network that holds its `/64` (`v6_allowed_in`): a
                                              // second bridge on the same prefix is what misrouted v6.
        if let Some((_, gw6)) = v6_planned(gateway, gateway) {
            run_ok(
                "ip",
                &["-6", "addr", "add", &format!("{gw6}/64"), "dev", bridge],
            );
            let _ = std::fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1");
        }
    }
    // Outside the `if !exists`: a bridge an older holder created is still
    // following its ports, and pinning it here fixes it without a restart.
    pin_bridge_mac(bridge);
    // Isolation, in TWO element additions instead of a mesh.
    //
    // What used to be here: an `iifname X oifname X accept` per bridge, plus a
    // loop over every OTHER delonix bridge emitting `iifname "<a>" oifname
    // "<b>" drop` for both directions — so creating the n-th network appended
    // 2(n-1) rules, and every forwarded packet walked all of them. Measured on
    // a live host: 8 bridges, 73 rules.
    //
    // Now the chain is fixed (see `base_ruleset`): a vmap lookup for the
    // exemptions, then one counter-carrying drop for any pair of delonix
    // bridges. A network joins the model by adding itself to the set and its own
    // self-pair to the map. Both are idempotent (`nft add element` on an
    // existing element is a no-op), which is what makes this safe to re-run on
    // every `network create` exactly like the loop it replaces.
    //
    // The `counter` is new and deliberate: the mesh carried none, so «did these
    // two networks ever try to talk» had no answer at all — the one question
    // this rule exists to be asked. Every other rule this engine emits has one.
    for (target, element) in isolation_elements(bridge) {
        run_ok(
            "nft",
            &[
                "add",
                "element",
                INGRESS_FAMILY,
                INGRESS_TABLE,
                target,
                &element,
            ],
        );
    }
    // The network's DHCP server (for VMs/clients that request an IP), given the
    // network's REAL prefix. It used to get the two octets of the bridge's
    // address, which named the right network only on a `/16`: on a `/24` the
    // server offered an address, a mask and a router of a `/16` the VM was not
    // on (measured: `172.20.254.110/16` via `172.20.0.1` on `172.20.9.0/24`).
    // With no `NetDef` (the infra bridge) the two octets are still the network
    // — a legacy `/16`. Never a declared gateway: that would move the pool onto
    // the appliance.
    start_dhcp(bridge, &dhcp_network(cidr, gateway));
    // Re-applies the PERSISTED egress intent when the bridge is (re)created — it's what
    // makes it survive the holder's respawn (the nft and the FQDN registry live in the
    // ephemeral netns). Only on `!exists` (new bridge): idempotent and cheap.
    if !exists {
        if let Some(def) = network_list().into_iter().find(|d| d.bridge == bridge) {
            if def.egress.policy.is_some() || !def.egress.hosts.is_empty() {
                let _ = apply_egress_from_state(bridge, &def.egress);
            }
        }
        // Same reason, same place: a declared route is one element of an
        // EPHEMERAL verdict map, so without this a holder respawn silently
        // closes every path the manifest opened — and the plan, reading the
        // record, would keep saying everything is fine.
        //
        // `bridge_name` and not `resolve_net`: the latter does I/O and requires
        // the OTHER end to still exist, while an element of `@netpair` is just
        // an `ifname` string. A route must come back even if its far end has not
        // been recreated yet.
        for r in route_list() {
            let (bf, bt) = (crate::bridge_name(&r.from), crate::bridge_name(&r.to));
            if bf == bridge || bt == bridge {
                let _ = do_netroute("add", &bf, &bt);
            }
        }
    }
    Ok(())
}

/// The network a bridge's DHCP server serves: the `NetDef`'s real prefix, or —
/// with no `NetDef` (the infra bridge) — the legacy `/16` named by the first two
/// octets of the bridge's own address. PURE, so the choice is testable: the
/// server itself is only reachable inside the holder's netns.
fn dhcp_network(cidr: Option<crate::Cidr>, bridge_addr: &str) -> String {
    cidr.map_or_else(|| prefix_of(bridge_addr), |c| c.to_string_cidr())
}

/// The native DHCP servers running in this holder, one thread per bridge, each
/// with the flag that stops it.
///
/// **It used to be a set of names that only ever grew.** `do_netdel` deleted the
/// bridge and left the entry — and the thread, still blocked in `recv` on a socket
/// bound to an ifindex that no longer exists. A network recreated under the same
/// name gets the same bridge name, `start_dhcp` found it "already running" and
/// returned: measured, the recreated network had NO server on `:67` (the old
/// socket showed up as `0.0.0.0%if4:67`), so every VM on it waited for a lease
/// forever. The flag is what lets `do_netdel` end the old thread, and removing the
/// entry is what lets the next create start a fresh one.
struct DhcpServers(
    std::sync::Mutex<
        std::collections::BTreeMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>,
    >,
);

impl DhcpServers {
    const fn new() -> Self {
        DhcpServers(std::sync::Mutex::new(std::collections::BTreeMap::new()))
    }

    /// The stop flag of a NEW server for `bridge`, or `None` if one is running.
    fn claim(&self, bridge: &str) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        let mut m = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if m.contains_key(bridge) {
            return None;
        }
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        m.insert(bridge.to_string(), stop.clone());
        Some(stop)
    }

    /// Stops `bridge`'s server (it notices within one receive timeout) and forgets
    /// it, so a bridge recreated under the same name gets a server of its own.
    fn release(&self, bridge: &str) {
        let mut m = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(stop) = m.remove(bridge) {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

static DHCP_SERVERS: DhcpServers = DhcpServers::new();

/// How long a DHCP server blocks in `recv` before it looks at its stop flag.
const DHCP_RECV_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Starts a network bridge's **NATIVE** (Rust) DHCP server, if it isn't already
/// running. Replaces `busybox udhcpd` — the holder becomes self-contained
/// (no dependency on host binaries). One thread per bridge.
fn start_dhcp(bridge: &str, prefix: &str) {
    let Some(stop) = DHCP_SERVERS.claim(bridge) else {
        return; // already has a DHCP server
    };
    let (b, p) = (bridge.to_string(), prefix.to_string());
    std::thread::spawn(move || dhcp_serve(b, p, stop));
}

/// The IPv4 address the holder's native DHCP server will hand to `mac` on the
/// network `prefix` (a CIDR, or the legacy two-octet `/16`) — see
/// [`crate::vm_dhcp_pool`] for where the pool sits.
///
/// Deterministic from the MAC, and deliberately so: it is the ONLY reason the
/// HOST side can know a VM's address before the guest has even booted, which is
/// what lets `vm_attach` place that address under namespace isolation at attach
/// time instead of waiting for a lease it has no way to observe (the DHCP
/// exchange happens inside the holder, minutes later, and for a guest that may
/// never come up at all).
///
/// Shared by the server (`dhcp_serve`) and the attach path on purpose. Two
/// copies of this arithmetic would diverge the day the pool changes, and the
/// symptom would be the worst kind: a VM firewalled at an address nobody uses,
/// reported as isolated.
pub fn dhcp_lease_ip(prefix: &str, mac: &str) -> Option<String> {
    // The arithmetic lives in `delonix-net-rules`, shared with the container
    // IPAM, which has to know which addresses it must NOT hand out.
    crate::vm_dhcp_lease_ip(prefix, mac)
}

/// Native DHCPv4 server of a bridge: listens on UDP `:67` (only on that bridge, via
/// `SO_BINDTODEVICE`) and answers DISCOVER/REQUEST with the address of the pool
/// [`crate::vm_dhcp_pool`] that is derived from the MAC, with the network's own
/// mask and **gateway/DNS = the holder's address on the bridge**.
///
/// `prefix` is the network: a CIDR, or the legacy two-octet form of a `/16`.
fn dhcp_serve(bridge: String, prefix: String, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::os::unix::io::FromRawFd;
    if crate::vm_dhcp_pool(&prefix).is_none() {
        return;
    }
    // SAFETY: UDP socket; setsockopt REUSEADDR/PORT/BROADCAST/BINDTODEVICE; bind :67.
    let sock = unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return;
        }
        let one: libc::c_int = 1;
        let so = |n| {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                n,
                &one as *const _ as *const libc::c_void,
                4,
            )
        };
        so(libc::SO_REUSEADDR);
        so(libc::SO_REUSEPORT);
        so(libc::SO_BROADCAST);
        let bn = bridge.as_bytes();
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            bn.as_ptr() as *const libc::c_void,
            bn.len() as u32,
        );
        let mut a: libc::sockaddr_in = std::mem::zeroed();
        a.sin_family = libc::AF_INET as u16;
        a.sin_port = 67u16.to_be();
        a.sin_addr.s_addr = 0; // INADDR_ANY
        if libc::bind(
            fd,
            &a as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as u32,
        ) != 0
        {
            libc::close(fd);
            return;
        }
        std::net::UdpSocket::from_raw_fd(fd)
    };
    // A bounded `recv` so the thread can see `do_netdel`'s stop flag; without a
    // timeout it would block forever on a socket whose device is gone.
    let _ = sock.set_read_timeout(Some(DHCP_RECV_TIMEOUT));
    let mut buf = [0u8; 1024];
    loop {
        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            // Any other error would repeat on the next call: pace it instead of
            // spinning a core until the flag comes.
            Err(_) => {
                std::thread::sleep(DHCP_RECV_TIMEOUT);
                continue;
            }
        };
        let mtu = overlay_mtus().get(&bridge).copied();
        if let Some(r) = dhcp_reply(&prefix, &buf[..n], mtu) {
            let _ = sock.send_to(&r, "255.255.255.255:68");
        }
    }
}

/// The OFFER/ACK for one DHCP request on network `prefix`, or `None` when the
/// packet is not a DISCOVER/REQUEST or the network has no pool. PURE — the
/// whole reply is testable without a socket.
///
/// Address, mask and router all come from the network itself. They used to be
/// `<a>.<b>.254.<h>`, `255.255.0.0` and `<a>.<b>.0.1` whatever the network was,
/// which is only right on a `/16`.
fn dhcp_reply(prefix: &str, req: &[u8], mtu: Option<u32>) -> Option<Vec<u8>> {
    let net = crate::Cidr::parse(prefix)?;
    if req.len() < 240 || req[236..240] != [99, 130, 83, 99] {
        return None; // BOOTP + magic cookie
    }
    let reply_type = match dhcp_opt(&req[240..], 53).and_then(|v| v.first().copied()) {
        Some(1) => 2u8, // DISCOVER → OFFER
        Some(3) => 5u8, // REQUEST → ACK
        _ => return None,
    };
    let mac = &req[28..34];
    let macs = mac
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":");
    // Same arithmetic the host side used at attach time — see `dhcp_lease_ip`.
    let yi = crate::Cidr::parse_addr(&dhcp_lease_ip(prefix, &macs)?)?.to_be_bytes();
    // The holder's own address on the bridge: server, router and resolver.
    let gw = crate::Cidr::parse_addr(&net.gateway()?)?.to_be_bytes();
    let mask = if net.len == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(net.len))
    };
    let mut r = vec![0u8; 240];
    r[0] = 2; // BOOTREPLY
    r[1] = 1; // htype ethernet
    r[2] = 6; // hlen
    r[4..8].copy_from_slice(&req[4..8]); // xid
    r[10..12].copy_from_slice(&req[10..12]); // flags
    r[16..20].copy_from_slice(&yi); // yiaddr
    r[20..24].copy_from_slice(&gw); // siaddr (server)
    r[28..34].copy_from_slice(mac); // chaddr
    r[236..240].copy_from_slice(&[99, 130, 83, 99]); // magic
    r.extend_from_slice(&[53, 1, reply_type]); // message type
    r.extend_from_slice(&[54, 4]);
    r.extend_from_slice(&gw); // server id
    r.extend_from_slice(&[51, 4]);
    r.extend_from_slice(&3600u32.to_be_bytes()); // lease time
    r.extend_from_slice(&[1, 4]);
    r.extend_from_slice(&mask.to_be_bytes()); // subnet mask
    r.extend_from_slice(&[3, 4]);
    r.extend_from_slice(&gw); // router
    r.extend_from_slice(&[6, 4]);
    r.extend_from_slice(&gw); // DNS (our server)
    if let Some(mtu) = mtu.and_then(|m| u16::try_from(m).ok()) {
        r.extend_from_slice(&[26, 2]);
        r.extend_from_slice(&mtu.to_be_bytes()); // interface MTU
    }
    r.push(255); // end
    Some(r)
}

/// Extracts the value of a DHCP option (TLV) from the options block.
fn dhcp_opt(opts: &[u8], want: u8) -> Option<Vec<u8>> {
    let mut i = 0;
    while i < opts.len() {
        let code = opts[i];
        if code == 255 {
            break;
        }
        if code == 0 {
            i += 1;
            continue;
        }
        if i + 1 >= opts.len() {
            break;
        }
        let len = opts[i + 1] as usize;
        if i + 2 + len > opts.len() {
            break;
        }
        if code == want {
            return Some(opts[i + 2..i + 2 + len].to_vec());
        }
        i += 2 + len;
    }
    None
}

// ---- ingress IPv6 (ULA): fd00:<2nd octet>::/64 per network -----------------
//
// **The refusal below is now the `DELONIX_DISABLE_IPV6=1` opt-out — ADR-0082 phase 4
// GOVERNS v6 by default. What follows is the history of why that opt-out must exist.**
//
// The SDN used to hand every container an IPv6 ULA derived from its v4 address
// (`fd00:<o2>::<o3>:<o4>`) while the ENTIRE firewall was v4 only. That is a second,
// completely unfiltered data path to every container. Reproduced live: with the
// firewall dropping on IPv4, the same target answered on port 80 over its ULA. It
// defeats `ingress`/`egress` rules, `policy deny`, namespace isolation,
// `kind: Dependency` and the L4 guard alike, because every one of them only ever
// matched v4. (Phase 3 made the table dual-family `inet` but left its v6 side empty;
// phase 4 has since filled the v6 sets from the ULA IPAM and added the v6 dispatch, so
// with v6 ON there is no bypass left — and with v6 OFF this refusal takes its place.)
// Discovery is a single `ping -6 ff02::1%eth0`, which enumerates every neighbour on
// the bridge, and the address is derivable from the v4 one anyway.
//
// Two independent layers close it, deliberately not one:
//   1. `disable_ipv6` inside the container's netns — no ULA, no link-local, no
//      addresses at all. Does not depend on any host setting.
//   2. `table ip6 dlxing` with `forward policy drop` in the holder — catches whatever
//      still routes v6, e.g. a PRIVILEGED container that remounts `/proc/sys` rw and
//      turns v6 back on. Depends on `bridge-nf-call-ip6tables`, which is why it is the
//      SECOND layer and not the only one.
//
// When v6 is OFF nothing is lost: there is no v6 uplink (`slirp4netns` then runs
// without `--enable-ipv6`, so v6 to the Internet is `Network is unreachable`) and the
// internal resolver only ever answered A records. A ULA with a v4-only firewall
// served east-west traffic that no policy could govern — which is precisely the
// problem this refusal closes.
//
// `DELONIX_DISABLE_IPV6=1` is the switch that turns v6 fully off and reinstates this
// refusal; the old opt-IN `DELONIX_ENABLE_IPV6=1` is now a no-op alias (see
// `ipv6_enabled`). Phase 4 completed the dual stack: the `inet` table's v6 sets are
// filled from the ULA IPAM and the v6 dispatch governs forwarded v6, so with v6 ON
// every surface that governs v4 governs v6 too — and this refusal is the off-switch.

/// Is the dual-stack IPv6 SDN on? ADR-0082 phase 4: v6 is GOVERNED and ON by
/// default. Every container gets a ULA, and every firewall surface that governs v4
/// now governs v6 too — ingress/egress, `policy deny`, namespace isolation and the
/// anti-spoofing — because the firewall is one `inet` table whose emitters render
/// both families (see `policy_nft::Family`). So there is no bypass to refuse any
/// more, and the blanket `table ip6` refusal + per-netns `disable_ipv6` are NOT
/// installed while v6 is on.
///
/// `DELONIX_DISABLE_IPV6=1` is the escape in the other direction: it turns v6 fully
/// OFF again (no ULA, and the refusal reinstated), for a kernel or a site that wants
/// no v6 at all. The old `DELONIX_ENABLE_IPV6=1` is accepted as a no-op alias so an
/// operator who set it (when it was the opt-IN) is not surprised by v6 turning off.
///
/// NOTE: v6 EAST-WEST and v6→holder are governed and live. v6→Internet additionally
/// needs the HOST to have a working v6 uplink (a default v6 route); `slirp4netns
/// --enable-ipv6` carries v6 to `tap0` and `post` masquerades it, but on a host with
/// no v6 route the packet dies there, exactly as it did before. That leg lights up
/// on its own the moment the host gains v6 egress — no code change needed.
pub fn ipv6_enabled() -> bool {
    !matches!(
        std::env::var("DELONIX_DISABLE_IPV6").ok().as_deref(),
        Some("1")
    )
}

/// The v6 refusal table: forwarding of IPv6 dies in the holder's netns. Second layer
/// of the fix above — [`disable_ipv6_argv`] is the first. Its own table so it is as
/// isolated and identifiable as `dlxing`, and so tearing one down never touches the
/// other.
pub fn ingress_v6_refusal_ruleset() -> String {
    format!(
        "table ip6 {INGRESS_TABLE} {{\n\
         \x20 chain forward {{ type filter hook forward priority -10; policy drop;\n\
         \x20\x20 counter\n\
         \x20 }}\n\
         }}\n"
    )
}

/// Turns IPv6 off in EVERY netns the holder currently owns — the already-running
/// containers, without restarting a single one.
///
/// This exists because the refusal is applied at `attach` time, which closes the hole
/// for containers created from now on and does NOTHING for the ones already up. Telling
/// the operator to restart them would be the wrong answer in this engine: hot
/// reconfiguration is the whole point (`container update` changes ports, volumes and
/// networks with the PID unchanged), and the dataplane does not belong to the
/// container's process lifecycle. A netns is entered and its sysctls written whenever
/// the holder feels like it — the container never notices.
///
/// Idempotent and best-effort per netns: one that disappears mid-sweep (a container
/// stopping concurrently) must not abort the rest. Returns how many were hardened.
///
/// Deliberately NOT a control-socket verb, which was the first shape tried. The case
/// this exists for is an in-place upgrade: the new binary is installed and the OLD
/// holder is still running (see `stale_holder_message`) with every container attached
/// to it. An old holder does not know a verb added today, so a control command would
/// fail in exactly the scenario that matters. Entering its namespaces from the host
/// works whatever binary the holder came from — the same `nsenter` the L7 proxy
/// already uses (`infra_join_argv`), and the same one that was used by hand to prove
/// this is possible at all.
pub fn disable_ipv6_live() -> Result<usize> {
    // With the v6 dataplane ON (the default since ADR-0082), every container's
    // address and the `dlxing` v6 chains are the INTENDED state: this sweep would
    // strip the addresses the attach just gave them and that the firewall
    // governs, leaving every dual-stack workload v4-only after a routine
    // `net netns up` (2026-12-02 production review). It only has a job when an
    // operator turned the v6 path off.
    if ipv6_enabled() {
        return Ok(0);
    }
    let Some(holder) = read_pid_verified(PidKind::Pin, &holder_pid_path()) else {
        return Ok(0); // holder down: nothing is running to protect
    };
    // `-m` as well as `-U -n`: `ip netns exec` reads `/run/netns`, which lives in the
    // holder's MOUNT namespace.
    let join = |args: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = [
            "-t",
            &holder.to_string(),
            "-U",
            "-m",
            "-n",
            "--preserve-credentials",
            "--",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        v.extend(args.iter().map(|s| s.to_string()));
        v
    };
    let listed = {
        let a = join(&["ip", "netns", "list"]);
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        crate::capture("nsenter", &refs).unwrap_or_default()
    };
    let mut n = 0;
    for line in listed.lines() {
        // `ip netns list` prints `<name>` or `<name> (id: N)`.
        let Some(ns) = line.split_whitespace().next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let ns = sanitize(ns);
        if ns.is_empty() {
            continue;
        }
        for argv in disable_ipv6_argv(&ns) {
            let mut a = vec!["ip".to_string()];
            a.extend(argv);
            let full = join(&a.iter().map(String::as_str).collect::<Vec<_>>());
            let refs: Vec<&str> = full.iter().map(String::as_str).collect();
            run_ok("nsenter", &refs);
        }
        n += 1;
    }
    Ok(n)
}

/// `ip` args that turn IPv6 off inside a container's netns. Pure, so the exact
/// invocation is testable without a kernel.
///
/// `all` alone is not enough: the per-interface knob wins for an interface that
/// already exists, and `eth0` is moved in before this runs. Setting `default` too
/// means an interface created later (an additional network) starts off as well.
pub fn disable_ipv6_argv(netns: &str) -> Vec<Vec<String>> {
    ["all", "default", "eth0"]
        .iter()
        .map(|k| {
            vec![
                "netns".to_string(),
                "exec".to_string(),
                netns.to_string(),
                "sysctl".to_string(),
                "-q".to_string(),
                "-w".to_string(),
                format!("net.ipv6.conf.{k}.disable_ipv6=1"),
            ]
        })
        .collect()
}

/// A network's IPv6 group from the `/16` prefix (`10.201` → `201`).
fn v6_group(v4prefix: &str) -> String {
    v4prefix.rsplit('.').next().unwrap_or("200").to_string()
}
/// A network's IPv6 gateway (= ingress): `fd00:<group>::1`.
fn v6_gw(v4prefix: &str) -> String {
    format!("fd00:{}::1", v6_group(v4prefix))
}
/// The smallest IPv6 prefix that holds the [`v6_of`] ULA of EVERY address in
/// the IPv4 prefix `c` — what a v4 peer of a DENY rule becomes in the v6 body.
///
/// `v6_of` writes the decimal octets into hex groups, so a v4 prefix has no
/// exact v6 image; this cover is a superset and can only deny MORE than the v4
/// rule (2026-12-02 production review, H8):
///
/// | v4 prefix | cover |
/// |---|---|
/// | `/32` | the one ULA, bare (as the kernel lists a host) |
/// | `/24`–`/31` | `fd00:<o2>::<o3>:0/112` |
/// | `/16`–`/23` | `fd00:<o2>::/96` |
/// | shorter | `fd00::/16` — every container ULA |
///
/// Only a deny may be widened like this; an allow rule widened would let in
/// more than it named, which is why allow rules stay v4-only.
pub(crate) fn v6_cover_of(c: &crate::Cidr) -> String {
    let [_, o2, o3, o4] = c.base.to_be_bytes();
    match c.len {
        32 => format!("fd00:{o2}::{o3}:{o4}"),
        24..=31 => format!("fd00:{o2}::{o3}:0/112"),
        16..=23 => format!("fd00:{o2}::/96"),
        _ => "fd00::/16".to_string(),
    }
}

/// Deterministic IPv6 ULA of an ingress v4 IP: `fd00:<o2>::<o3>:<o4>`.
fn v6_of(ip4: &str) -> Option<String> {
    let o: Vec<&str> = ip4.split('.').collect();
    if o.len() != 4 {
        return None;
    }
    Some(format!("fd00:{}::{}:{}", o[1], o[2], o[3]))
}

/// The IPv6 "groups" (`fd00:<g>::/64`, one per second IPv4 octet) a network's
/// addresses fall in. A `/16` or longer prefix is one group; a shorter one spans
/// several. PURE.
fn v6_groups(c: &crate::Cidr) -> std::ops::RangeInclusive<u32> {
    ((c.base >> 16) & 0xff)..=((c.last() >> 16) & 0xff)
}

/// The infra network's prefix (`delonix0`, `10.200.0.0/16`).
fn infra_cidr() -> crate::Cidr {
    crate::Cidr::parse(INFRA_CIDR)
        .map(|c| crate::Cidr {
            base: c.base & 0xffff_0000,
            len: 16,
        })
        .unwrap_or(crate::Cidr {
            base: 0x0ac8_0000,
            len: 16,
        })
}

/// May a network created NOW have IPv6? Not when one of its groups is `0`
/// (`fd00::/64` is the slirp's own IPv6 network), is the infra's, or is already
/// held by a network that has IPv6. PURE.
fn v6_group_is_free(new: &NetDef, existing: &[NetDef]) -> bool {
    let Some(c) = crate::Cidr::parse(&new.prefix) else {
        return true;
    };
    let mine = v6_groups(&c);
    if mine.contains(&0) || v6_groups(&infra_cidr()).any(|g| mine.contains(&g)) {
        return false;
    }
    !existing.iter().any(|d| {
        d.name != new.name
            && d.ipv6 != Some(false)
            && crate::Cidr::parse(&d.prefix)
                .is_some_and(|o| v6_groups(&o).any(|g| mine.contains(&g)))
    })
}

/// Does `ip` get an IPv6 address — is its network the one that holds the
/// `fd00:<group>::/64` its ULA ([`v6_of`]) falls in?
///
/// The ULA is derived from the 2nd, 3rd and 4th IPv4 octets only, so two
/// networks with the same 2nd octet (`172.20.0.0/24` and `10.20.5.0/24`) share
/// a `/64` and can hand out the SAME IPv6: one container then inherits
/// another's firewall chain and drops out of the v6 namespace sets, and the two
/// bridges route the same prefix (2026-12-02 production review). Until the
/// per-network RFC 4193 prefixes of ADR-0112, exactly ONE network keeps IPv6 in
/// a group and the others are IPv4-only:
/// - group `0` never (`fd00::/64` is the slirp's own network);
/// - the infra network (`delonix0`) always holds its group;
/// - a network created into a held group is recorded `ipv6: false`;
/// - among records from before that decision, the first by name holds it.
///
/// An address in no known network keeps the old behaviour. PURE.
fn v6_allowed_in(ip: &str, nets: &[NetDef]) -> bool {
    let Some(addr) = crate::Cidr::parse_addr(ip) else {
        return false;
    };
    let group = (addr >> 16) & 0xff;
    if group == 0 {
        return false;
    }
    let infra = infra_cidr();
    if infra.contains(addr) {
        return true;
    }
    if v6_groups(&infra).any(|g| g == group) {
        return false;
    }
    let parsed: Vec<(&NetDef, crate::Cidr)> = nets
        .iter()
        .filter_map(|d| crate::Cidr::parse(&d.prefix).map(|c| (d, c)))
        .collect();
    let Some((mine, _)) = parsed.iter().find(|(_, c)| c.contains(addr)) else {
        return true;
    };
    if mine.ipv6 == Some(false) {
        return false;
    }
    let owner = parsed
        .iter()
        .filter(|(d, c)| d.ipv6 != Some(false) && v6_groups(c).any(|g| g == group))
        .map(|(d, _)| d.name.as_str())
        .min();
    owner == Some(mine.name.as_str())
}

/// Whether the network `name` gives its new workloads IPv6 on this node: `None`
/// when it has no physical definition here. A network with its own `/64`
/// (ADR-0112 step 2) always does while IPv6 is on — its addresses come from
/// that `/64` (step 3). Only one without (created before step 2 and not
/// backfilled) falls under the step-1 rule ([`v6_allowed_in`]), and is
/// IPv4-only when its derived `/64` is another network's.
pub fn network_has_ipv6(name: &str) -> Option<bool> {
    let def = network_get(name)?;
    let gw = crate::Cidr::parse(&def.prefix)?.gateway()?;
    if !ipv6_enabled() {
        return Some(false);
    }
    if network_subnet6_of(&gw).is_some() {
        return Some(true);
    }
    Some(v6_allowed_in(&gw, &network_list()))
}

/// The IPv6 `ip` has — `None` when IPv6 is off on the node. The address its
/// attach recorded (ADR-0112 step 3, [`record_v6`]); for an attach from before
/// that, the derived ULA ([`v6_of`]) under the step-1 rule ([`v6_allowed_in`]).
/// The one door every site that FILTERS or reports a container's IPv6 goes
/// through; the attach decides with [`v6_planned`], and the cleanup on detach
/// takes back both the record and the derived address.
fn v6_for(ip: &str) -> Option<String> {
    if !ipv6_enabled() {
        return None;
    }
    if let Some(v6) = recorded_v6(ip) {
        return Some(v6);
    }
    if !v6_allowed_in(ip, &network_list()) {
        return None;
    }
    v6_of(ip)
}

/// Where the IPv6 an attach configured for `ip4` is recorded (ADR-0112 step 3).
///
/// The address of a workload is decided ONCE, when it is attached, and every
/// later reader — the firewall's v6 body and `@fwmap6`, the namespace sets, the
/// anti-spoof pin, DNS — reads the record instead of recomputing it. That is what
/// makes the move to per-network prefixes safe on a live node: a workload
/// attached before it keeps the derived ULA it was given until it is attached
/// again (a restart), and nothing ever filters an address it does not have —
/// recomputing would have moved `@fwmap6` off the address the workload really
/// uses, and its IPv6 would have gone out unfiltered.
fn v6_record_path(ip4: &str) -> PathBuf {
    ingress_dir().join("v6").join(sanitize_ip(ip4))
}

/// `ip4` as a file name (digits and dots only).
fn sanitize_ip(ip4: &str) -> String {
    ip4.chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect()
}

fn recorded_v6(ip4: &str) -> Option<String> {
    let raw = std::fs::read_to_string(v6_record_path(ip4)).ok()?;
    let v6 = raw.trim();
    v6.parse::<std::net::Ipv6Addr>()
        .ok()
        .map(|_| v6.to_string())
}

/// Records `v6` as the address of `ip4`; `false` when it could not be written.
/// An attach that cannot record gives NO IPv6: the readers would otherwise fall
/// back to the derived address and key the firewall on an address the workload
/// does not have.
fn record_v6(ip4: &str, v6: &str) -> bool {
    let path = v6_record_path(ip4);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match delonix_state::write_atomic(&path, format!("{v6}\n").as_bytes()) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                ip = ip4,
                error = %e,
                "could not record the workload's IPv6 address; it gets IPv4 only"
            );
            forget_v6(ip4);
            false
        }
    }
}

fn forget_v6(ip4: &str) {
    let _ = std::fs::remove_file(v6_record_path(ip4));
}

/// The address `host` takes inside the `/64` `subnet6`: the host's offset in its
/// IPv4 network, in the low 32 bits. Unique per network (each has its own `/64`)
/// and per host (the IPv4 lease is unique in its network), with no second lease
/// to keep: the IPv4 IPAM already serialises it. The gateway (offset 1) gets
/// `::1`, as the derived scheme did. PURE.
fn v6_in_prefix(subnet6: &str, net: &crate::Cidr, host: u32) -> Option<String> {
    let base: std::net::Ipv6Addr = subnet6.split_once('/')?.0.parse().ok()?;
    if !net.contains(host) {
        return None;
    }
    let off = host - net.base;
    let seg = base.segments();
    let a = std::net::Ipv6Addr::new(
        seg[0],
        seg[1],
        seg[2],
        seg[3],
        0,
        0,
        (off >> 16) as u16,
        (off & 0xffff) as u16,
    );
    Some(a.to_string())
}

/// The `/64` the network holding `ip4` was given (ADR-0112 step 2), with that
/// network's IPv4 prefix: the infra network's is subnet ID 0 of the node's
/// `/48`; a user network's is its recorded `subnet6`. `None` for a network
/// without one (created before step 2 and not backfilled yet).
fn network_subnet6_of(ip4: &str) -> Option<(String, crate::Cidr)> {
    let addr = crate::Cidr::parse_addr(ip4)?;
    let infra = infra_cidr();
    if infra.contains(addr) {
        let node = crate::node_ula_prefix(&base_root()).ok()?;
        let p = node.split_once('/')?.0.parse::<std::net::Ipv6Addr>().ok()?;
        let s = p.segments();
        let id0 = std::net::Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0);
        return Some((format!("{id0}/64"), infra));
    }
    let store = crate::NetworkStore::open(base_root()).ok()?;
    store.list().ok()?.into_iter().find_map(|n| {
        let c = crate::Cidr::parse(&n.subnet)?;
        (c.contains(addr)).then_some(())?;
        Some((n.subnet6?, c))
    })
}

/// The IPv6 address — and its gateway — a NEW attach of `ip4` on the network
/// whose IPv4 gateway is `gateway4` gets: inside the network's own `/64` when
/// it has one (ADR-0112 step 3), otherwise the derived ULA under the step-1
/// rule. `None` when the workload gets no IPv6.
fn v6_planned(ip4: &str, gateway4: &str) -> Option<(String, String)> {
    if !ipv6_enabled() {
        return None;
    }
    if let Some((subnet6, net)) = network_subnet6_of(ip4) {
        let host = crate::Cidr::parse_addr(ip4)?;
        let gw = crate::Cidr::parse_addr(gateway4)?;
        return Some((
            v6_in_prefix(&subnet6, &net, host)?,
            v6_in_prefix(&subnet6, &net, gw)?,
        ));
    }
    if !v6_allowed_in(ip4, &network_list()) {
        return None;
    }
    Some((v6_of(ip4)?, v6_gw(&prefix_of(gateway4))))
}

/// The IPv6 link-local address a port's interface autoconfigures from its MAC, i.e.
/// the modified-EUI-64 derivation (RFC 4291 §2.5.1): flip the U/L bit of the first
/// octet, insert `ff:fe` in the middle, prefix `fe80::`. Returns `None` for a MAC
/// that is not the strict `aa:bb:cc:dd:ee:ff`.
///
/// This is what lets the anti-spoof pin a port's link-local as tightly as it pins its
/// v4 source (`@src`): the MAC is already pinned (`@macs`), the kernel's default
/// `addr_gen_mode` (EUI-64) derives the link-local from that MAC deterministically, so
/// a port's ONLY legitimate link-local source is this one address — not all of
/// `fe80::/10`, which would let it forge a neighbour's link-local for ND/ICMPv6 MITM
/// (S4). Pure, so the derivation is tested without a kernel.
fn link_local_of_mac(mac: &str) -> Option<String> {
    if !control_mac_ok(mac) {
        return None;
    }
    let mut b = [0u8; 6];
    for (i, part) in mac.split(':').enumerate() {
        b[i] = u8::from_str_radix(part, 16).ok()?;
    }
    // Modified EUI-64: flip the universal/local bit of the first octet, insert
    // `ff:fe` between OUI and NIC. `Ipv6Addr::to_string` then renders RFC 5952
    // canonical form (lowercase, longest zero-run compressed) — the SAME form nft
    // stores, so the set element and the packet's source compare equal.
    let seg = |hi: u8, lo: u8| u16::from(hi) << 8 | u16::from(lo);
    let addr = std::net::Ipv6Addr::new(
        0xfe80,
        0,
        0,
        0,
        seg(b[0] ^ 0x02, b[1]),
        seg(b[2], 0xff),
        seg(0xfe, b[3]),
        seg(b[4], b[5]),
    );
    Some(addr.to_string())
}

/// `/16` prefix (`10.x`) from an IP/gateway (`10.x.y.z`).
fn prefix_of(ip: &str) -> String {
    let o: Vec<&str> = ip.split('.').collect();
    if o.len() >= 2 {
        format!("{}.{}", o[0], o[1])
    } else {
        INFRA_PREFIX.to_string()
    }
}

/// Rootless CNI (holder): creates an EMPTY netns and delegates its configuration to the
/// CNI plugins (`crate::cni::add`) — the bridge/veth/IPAM are the plugin's, not the native
/// SDN's. Runs in the holder (mapped-root, owner of the netns → CAP_NET_ADMIN). Returns the
/// IP (CIDR) assigned by the CNI's IPAM. `hex` = the conflist JSON in hex.
/// The `cni-add` control line the host sends the holder. The conflist is a hex
/// token (opaque to the line); the optional pod-identity `CNI_ARGS` is a FIFTH
/// hex token, for the same reason — its `;`/`=` must not split on the space.
/// Pure, so the round-trip with [`parse_cni_add`] is tested.
fn build_cni_add_cmd(netns: &str, ifname: &str, conf_hex: &str, cni_args: Option<&str>) -> String {
    let mut cmd = format!("cni-add {netns} {netns} {ifname} {conf_hex}");
    if let Some(args) = cni_args.filter(|a| !a.is_empty()) {
        cmd.push(' ');
        cmd.push_str(&hex_encode(args.as_bytes()));
    }
    cmd
}

/// Parses a `cni-add` control line into `(netns, id, ifname, conf_hex, args)`.
/// Four tokens (no identity) OR five (the `CNI_ARGS` hex) — both accepted so the
/// host and holder may differ in age. Returns `None` for anything else.
#[allow(clippy::type_complexity)]
fn parse_cni_add<'a>(
    parts: &[&'a str],
) -> Option<(&'a str, &'a str, &'a str, &'a str, Option<String>)> {
    match parts {
        ["cni-add", netns, id, ifname, hex] => Some((netns, id, ifname, hex, None)),
        ["cni-add", netns, id, ifname, hex, args_hex] => {
            let args = hex_decode(args_hex).and_then(|b| String::from_utf8(b).ok());
            Some((netns, id, ifname, hex, args))
        }
        _ => None,
    }
}

fn do_cni_add(
    netns: &str,
    id: &str,
    ifname: &str,
    hex: &str,
    cni_args: Option<&str>,
) -> Result<String> {
    let netns = sanitize(netns);
    let bytes = hex_decode(hex).ok_or_else(|| Error::InvalidHex("invalid conflist hex".into()))?;
    let conf = crate::cni::parse_config(&String::from_utf8_lossy(&bytes))?;
    // Same body as a root CRI's host netns — see `cni::attach_named_netns`.
    // `cni_args` carries the pod-identity keys (`K8S_POD_NAMESPACE`/…) when the
    // host sent them (fifth control-line token); a pod-aware plugin (Cilium)
    // needs them to resolve the endpoint's identity, exactly as on the ROOT
    // path. `None` when the sender omitted them (older host, or a conflist that
    // does not read identity).
    crate::cni::attach_named_netns(&conf, &netns, id, ifname, cni_args)
}

/// Rootless CNI (holder): runs the plugins' `DEL` and removes the netns. Best-effort.
fn do_cni_del(netns: &str, id: &str, ifname: &str, hex: &str) -> Result<()> {
    let netns = sanitize(netns);
    let conf = hex_decode(hex)
        .and_then(|bytes| crate::cni::parse_config(&String::from_utf8_lossy(&bytes)).ok());
    crate::cni::detach_named_netns(conf.as_ref(), &netns, id, ifname)
}

/// Creates a container's netns and attaches it to its network's BRIDGE via `veth`: pair
/// `<vh>`↔`eth0`, `vh` on the bridge, `eth0` in the netns with `<ip>/16` and default route
/// through `<gateway>` (= the ingress). Creates the network's bridge if missing. Runs in the holder.
/// Registers a container's IP in the namespace sets: `@dlxall` (all container
/// IPs) + `@dlxns_<ns>` (the container's namespace). Beforehand, **removes it from
/// any previous `@dlxns_*`** — so a re-attach (or namespace change)
/// stays correct without needing cleanup on detach. Best-effort/idempotent.
/// The `delete element` lines that take `addrs` out of every `@dlxns_*` set that
/// holds one, and out of `@dlxall` too with `all_too`. Shared by join (which moves
/// an IP between namespaces) and leave (which takes it out for good) — two copies of
/// this scan would drift the day the naming changes.
///
/// PURE, from one `nft -j list sets`: only an element that is there is deleted, so
/// the lines can go in one transaction. A process per set cost a detach 9 of its 25
/// (#1805).
fn leave_ns_sets_script(listed: &str, addrs: &[String], all_too: bool) -> String {
    let parse = |a: &str| a.parse::<std::net::IpAddr>().ok();
    let gone: Vec<_> = addrs.iter().filter_map(|a| parse(a)).collect();
    let sets: serde_json::Value = serde_json::from_str(listed).unwrap_or_default();
    let mut script = String::new();
    for set in sets["nftables"].as_array().into_iter().flatten() {
        let set = &set["set"];
        let name = set["name"].as_str().unwrap_or_default();
        let all = name == DLXALL_SET || name == DLXALL6_SET;
        if !(name.starts_with("dlxns") || (all && all_too)) {
            continue;
        }
        for el in set["elem"].as_array().into_iter().flatten() {
            let addr = el.as_str().unwrap_or_default();
            if parse(addr).is_some_and(|a| gone.contains(&a)) {
                script.push_str(&format!(
                    "delete element {INGRESS_FAMILY} {INGRESS_TABLE} {name} {{ {addr} }}\n"
                ));
            }
        }
    }
    script
}

fn list_ns_sets() -> String {
    let args = ["-j", "list", "sets", INGRESS_FAMILY, INGRESS_TABLE];
    crate::capture("nft", &args).unwrap_or_default()
}

/// Takes an IP OUT of the namespace sets, on detach. The counterpart `ns_set_join` existed
/// from the start and this did not, so `@dlxall` only ever grew: measured at **49 elements
/// for 8 live veths and 5 registered containers** on a development host
/// (`docs/discovery/46_GAPS_ENCONTRADOS.md` §4.3).
///
/// Not a policy leak — `@dlxall` is only ever read to *drop*
/// (`ip saddr @dlxall ct state new drop`), so a stale element never opens anything. It is
/// unbounded kernel state and, worse for whoever is debugging, a set that cannot answer the
/// question it exists to answer: which addresses on this node belong to containers.
fn ns_set_leave(ip: &str) {
    if !is_sdn_workload_ip(ip) {
        return; // only SDN IPs
    }
    // The container's IPv6 leaves the v6 namespace sets too (ADR-0082 phase 4) —
    // UNCONDITIONALLY, so toggling v6 off later does not strand v6 elements: the
    // address the attach recorded (ADR-0112 step 3) and the derived ULA an attach
    // from before it used. The record goes with it.
    let recorded = recorded_v6(ip);
    forget_v6(ip);
    let mut addrs = vec![ip.to_string()];
    addrs.extend(recorded.into_iter().chain(v6_of(ip)));
    let script = leave_ns_sets_script(&list_ns_sets(), &addrs, true);
    if !script.is_empty() {
        if let Err(e) = apply_nft_stdin(&script) {
            tracing::warn!("{ip} stays in the namespace sets: {e}");
        }
    }
}

fn ns_set_join(ip: &str, ns: &str) {
    if !is_sdn_workload_ip(ip) {
        return; // only SDN IPs
    }
    let join = |addr: &str, all: &str, set: &str, kind: &str| {
        format!(
            "add element {INGRESS_FAMILY} {INGRESS_TABLE} {all} {{ {addr} }}\n\
             add set {INGRESS_FAMILY} {INGRESS_TABLE} {set} {{ type {kind}; }}\n\
             add element {INGRESS_FAMILY} {INGRESS_TABLE} {set} {{ {addr} }}\n"
        )
    };
    let listed = list_ns_sets();
    let enter = |addr: &str, all: &str, set: &str, kind: &str| {
        let script =
            leave_ns_sets_script(&listed, &[addr.to_string()], false) + &join(addr, all, set, kind);
        if let Err(e) = apply_nft_stdin(&script) {
            tracing::warn!("{addr} did not join the sets of namespace {ns}: {e}");
        }
    };
    enter(ip, DLXALL_SET, &dlxns_set(ns), "ipv4_addr");
    // The container's ULA joins the matching v6 namespace sets, so namespace
    // isolation governs v6 exactly as v4 (ADR-0082 phase 4). Only while v6 is on; the
    // ULA address itself is assigned in `do_attach` under the same gate.
    if ipv6_enabled() {
        if let Some(ula) = v6_for(ip) {
            enter(&ula.to_string(), DLXALL6_SET, &dlxns6_set(ns), "ipv6_addr");
        }
    }
}

/// The MAC of the container that holds `ip`: `02:42:` and the four octets, as
/// Docker does. The kernel would invent another one on every attach, and a peer
/// keeps sending to the MAC it knows: measured, restarting a container cut it off
/// from whoever was talking to it for 12 to 25 s. From the address and not from
/// the container, so that one which inherits an address is reachable too.
fn mac_of_ip(ip: &str) -> Option<String> {
    let [a, b, c, d] = ip.parse::<std::net::Ipv4Addr>().ok()?.octets();
    Some(format!("02:42:{a:02x}:{b:02x}:{c:02x}:{d:02x}"))
}

/// The veth of a container: `vh` stays with `bridge`, `peer` goes inside.
fn add_port(vh: &str, peer: &str, ip: &str, bridge: &str) -> Result<()> {
    let mac = mac_of_ip(ip);
    let mut args = vec!["link", "add", vh, "type", "veth", "peer", "name", peer];
    if let Some(mac) = &mac {
        args.extend(["address", mac]);
    }
    run("ip", &args)?;
    if let Some(mtu) = overlay_mtus().get(bridge) {
        for end in [vh, peer] {
            run("ip", &["link", "set", end, "mtu", &mtu.to_string()])?;
        }
    }
    Ok(())
}

fn do_attach(netns: &str, ip: &str, bridge: &str, gateway: &str, namespace: &str) -> Result<()> {
    let netns = sanitize(netns);
    let bridge = sanitize(bridge);
    ensure_net_bridge(&bridge, gateway)?;
    let vh = vh_name(&netns);
    // clears leftovers of a previous attempt (best-effort).
    run_ok("ip", &["netns", "del", &netns]);
    run_ok("ip", &["link", "del", &vh]);
    run("ip", &["netns", "add", &netns])?;
    add_port(&vh, "eth0", ip, &bridge)?;
    run("ip", &["link", "set", &vh, "master", &bridge])?;
    crate::netlink::link_set_up(&vh)?; // KRN-0001: native netlink
    run("ip", &["link", "set", "eth0", "netns", &netns])?;
    let cidr = format!("{ip}/{}", plen_of_bridge(&bridge));
    // KRN-0001 fatia 4: lo/eth0 up + eth0 address + default route via native
    // netlink INSIDE the container netns (a `setns` on a throwaway thread),
    // instead of `ip netns exec`.
    let netns_path = crate::cni::named_netns_path(&netns);
    let cidr_cl = cidr.clone();
    let gw_cl = gateway.to_string();
    crate::netlink::with_netns(&netns_path, move || {
        crate::netlink::link_set_up("lo")?;
        crate::netlink::addr_add("eth0", &cidr_cl)?;
        crate::netlink::link_set_up("eth0")?;
        crate::netlink::route_add_default(&gw_cl)?;
        Ok::<(), crate::error::Error>(())
    })?;
    // IPv6: GOVERNED and ON by default (ADR-0082 phase 4). The container gets its
    // ULA statically, exactly as it gets its v4 address: inside its network's own
    // `/64` (ADR-0112 step 3, `v6_planned`), recorded so every reader below finds
    // the same address — which is what the firewall (`@fwmap6`, the per-container v6 chain), the
    // namespace sets (`@dlxall6`/`@dlxns6…`) and the anti-spoof (`@src6`) are all
    // keyed on. SLAAC is turned OFF on `eth0` (`accept_ra`/`autoconf` = 0): the RA
    // emitter announces the `/64` for the VMs that need it, but if a container
    // autoconfigured an EUI-64 address from that prefix it would use THAT as its
    // source — an address nothing on the node knows — and both the anti-spoof and
    // the policy chains, keyed on the static ULA, would miss it. Set BEFORE the ULA
    // is added so no SLAAC address ever forms. `DELONIX_DISABLE_IPV6=1` takes the
    // other branch and removes v6 entirely (the refusal returns).
    if ipv6_enabled() {
        // Recorded FIRST: the anti-spoof pin, the namespace sets and the firewall
        // below read the record, never a recomputation.
        if let Some((v6, gw6)) = v6_planned(ip, gateway).filter(|(v6, _)| record_v6(ip, v6)) {
            // The bridge carries this network's gateway in the `/64` the address is
            // in — a bridge created before ADR-0112 step 2 has only the derived one.
            run_ok(
                "ip",
                &["-6", "addr", "add", &format!("{gw6}/64"), "dev", &bridge],
            );
            for k in ["accept_ra", "autoconf"] {
                run_ok(
                    "ip",
                    &[
                        "netns",
                        "exec",
                        &netns,
                        "sysctl",
                        "-q",
                        "-w",
                        &format!("net.ipv6.conf.eth0.{k}=0"),
                    ],
                );
            }
            // KRN-0001 fatia 4: v6 ULA (nodad) + default route via netlink in the
            // container netns. Best-effort, as the CLI form was.
            let cidr6 = format!("{v6}/64");
            let gw6_cl = gw6.clone();
            let _ = crate::netlink::with_netns(&netns_path, move || {
                crate::netlink::addr_add_flags("eth0", &cidr6, true)?;
                crate::netlink::route_add_default(&gw6_cl)?;
                Ok::<(), crate::error::Error>(())
            });
        } else {
            // No IPv6 on this network: a record left by an earlier attach of the
            // same address must not reach the pin, the sets or the firewall.
            forget_v6(ip);
        }
    } else {
        for argv in disable_ipv6_argv(&netns) {
            let args: Vec<&str> = argv.iter().map(String::as_str).collect();
            run_ok("ip", &args);
        }
    }
    // ANTI-SPOOFING: traffic entering from this veth MUST have the assigned IP as
    // source — otherwise a container could forge the source-IP and bypass the per-IP
    // firewall / the isolation / the flow assignment. `insert` puts the rule at the top
    // of the `forward`, before the per-container jumps. Idempotent (clears first).
    //
    // NET-06 (known limitation): for a PRIVILEGED Kind node, pod→pod traffic
    // stays inside the node's netns (never crosses this veth) and pod→outside leaves with
    // `saddr`=node-IP (kindnet masquerades), so single-node works. A
    // MULTI-NODE scenario with pod-CIDR routing (10.244/16) BETWEEN nodes would be DROPped
    // here (pod's saddr ≠ node-IP). While multi-node isn't supported, this is
    // latent; the fix will be an anti-spoof exception for the pod-CIDR when the
    // container is a cluster node (alongside the inter-node routing work).
    clear_antispoof(&vh);
    spoof_bind(&vh, ip, mac_in_netns(&netns, "eth0").as_deref())?;
    // Namespace isolation: registers the IP in @dlxall + @dlxns_<ns> (the
    // container's fw_chain_body references these sets). Behavior unchanged
    // for everything in `default` (the same namespace contains all = open SDN).
    ns_set_join(ip, namespace);
    // An address that left the wire may serve a VIP again (ADR-0066 D7).
    crate::service_lb::address_back(ip);
    Ok(())
}

/// Removes a container's netns (and, with it, the `eth0`; the orphan `vh` is cleaned up
/// next). Best-effort.
fn do_detach(netns: &str) -> Result<()> {
    let netns = sanitize(netns);
    let vh = vh_name(&netns);
    clear_antispoof(&vh);
    spoof_forget(&vh);
    run_ok("ip", &["netns", "del", &netns]);
    run_ok("ip", &["link", "del", &vh]);
    Ok(())
}

/// Attaches an ADDITIONAL network to an ALREADY-RUNNING container (live multi-homing): a
/// second `veth` from the existing netns to the private network's bridge. Does not create the
/// netns (it already exists) and does NOT touch the default route (the primary network keeps it).
fn do_attach_extra(
    netns: &str,
    ifname: &str,
    ip: &str,
    bridge: &str,
    gateway: &str,
    namespace: &str,
) -> Result<()> {
    let netns = sanitize(netns);
    let ifname = sanitize(ifname);
    let bridge = sanitize(bridge);
    ensure_net_bridge(&bridge, gateway)?;
    let vh = vh_name_extra(&netns, &ifname);
    run_ok("ip", &["link", "del", &vh]); // clears leftovers
    add_port(&vh, &ifname, ip, &bridge)?;
    run("ip", &["link", "set", &vh, "master", &bridge])?;
    crate::netlink::link_set_up(&vh)?; // KRN-0001: native netlink
    run("ip", &["link", "set", &ifname, "netns", &netns])?;
    let cidr = format!("{ip}/{}", plen_of_bridge(&bridge));
    // KRN-0001 fatia 4: secondary interface address + up via native netlink in
    // the container netns (no default route — this is an extra network).
    let netns_path = crate::cni::named_netns_path(&netns);
    let cidr_cl = cidr.clone();
    let ifname_cl = ifname.clone();
    crate::netlink::with_netns(&netns_path, move || {
        crate::netlink::addr_add(&ifname_cl, &cidr_cl)?;
        crate::netlink::link_set_up(&ifname_cl)?;
        Ok::<(), crate::error::Error>(())
    })?;
    // IPv6: GOVERNED, same as the primary interface (ADR-0082 phase 4). The second
    // network's address is in that network's own `/64` (`v6_planned`), assigned
    // statically and recorded, with
    // SLAAC off on this interface so the container cannot pick an autoconfigured
    // source the firewall/anti-spoof (keyed on the static ULA) would miss. An
    // additional network is exactly where the v6 bypass mattered most — a multi-homed
    // container used to carry a second UNFILTERED v6 address on a second bridge.
    if ipv6_enabled() {
        if let Some((v6, gw6)) = v6_planned(ip, gateway).filter(|(v6, _)| record_v6(ip, v6)) {
            run_ok(
                "ip",
                &["-6", "addr", "add", &format!("{gw6}/64"), "dev", &bridge],
            );
            for k in ["accept_ra", "autoconf"] {
                run_ok(
                    "ip",
                    &[
                        "netns",
                        "exec",
                        &netns,
                        "sysctl",
                        "-q",
                        "-w",
                        &format!("net.ipv6.conf.{ifname}.{k}=0"),
                    ],
                );
            }
            // KRN-0001 fatia 4: v6 ULA (nodad) via netlink in the container netns.
            // Best-effort, as the CLI form was.
            let cidr6 = format!("{v6}/64");
            let netns_path6 = crate::cni::named_netns_path(&netns);
            let ifname6 = ifname.clone();
            let _ = crate::netlink::with_netns(&netns_path6, move || {
                crate::netlink::addr_add_flags(&ifname6, &cidr6, true)
            });
        } else {
            forget_v6(ip);
        }
    } else {
        run_ok(
            "ip",
            &[
                "netns",
                "exec",
                &netns,
                "sysctl",
                "-q",
                "-w",
                &format!("net.ipv6.conf.{ifname}.disable_ipv6=1"),
            ],
        );
    }
    // ANTI-SPOOFING also on the additional interface (same per-IP guarantee as eth0).
    clear_antispoof(&vh);
    spoof_bind(&vh, ip, mac_in_netns(&netns, &ifname).as_deref())?;
    // Namespace isolation on the ADDITIONAL IP too. Its absence here was a real
    // bypass, not a theoretical one: the cross-namespace drop only fires for sources in
    // `@dlxall`, so two containers in different namespaces, both connected to a shared
    // second network, reached each other freely over it — reproduced live (teamA ↔ teamB
    // blocked on the primary IPs, REACHABLE on the extra ones). `do_attach` has always
    // done this for the primary; the extra path simply never did.
    ns_set_join(ip, namespace);
    Ok(())
}

/// Detaches an additional network: removes the extra `veth` (takes the container's netns
/// `<ifname>` with it). Best-effort.
fn do_detach_extra(netns: &str, ifname: &str) -> Result<()> {
    let netns = sanitize(netns);
    let ifname = sanitize(ifname);
    let vh = vh_name_extra(&netns, &ifname);
    clear_antispoof(&vh);
    spoof_forget(&vh);
    run_ok("ip", &["link", "del", &vh]);
    Ok(())
}

/// Applies bandwidth shaping on the veth `vh` (infra side), INSIDE the
/// infra netns (runs in the holder). Same rate in both directions:
/// DOWNLOAD (host→container) = tbf at the root; UPLOAD (container→host) = ingress
/// `police`+`drop`. `rate`/`burst` already come in bit/s and bytes. Idempotent.
fn do_netrate(vh: &str, rate: &str, burst: &str) -> Result<()> {
    let vh = sanitize(vh);
    let r = format!("{}bit", rate.parse::<u64>().unwrap_or(0).max(8000));
    let b = burst.to_string();
    do_netrate_clear(&vh); // clean reapplication
    run(
        "tc",
        &[
            "qdisc", "add", "dev", &vh, "root", "tbf", "rate", &r, "burst", &b, "latency", "50ms",
        ],
    )?;
    run(
        "tc",
        &["qdisc", "add", "dev", &vh, "handle", "ffff:", "ingress"],
    )?;
    run(
        "tc",
        &[
            "filter", "add", "dev", &vh, "parent", "ffff:", "protocol", "all", "prio", "1", "u32",
            "match", "u32", "0", "0", "police", "rate", &r, "burst", &b, "drop",
        ],
    )?;
    Ok(())
}

/// Removes the shaping from the veth `vh` (best-effort). Deleting the veth already takes the qdiscs;
/// we clear by hand for reapplication and orphans.
fn do_netrate_clear(vh: &str) {
    let vh = sanitize(vh);
    run_ok("tc", &["qdisc", "del", "dev", &vh, "root"]);
    run_ok(
        "tc",
        &["qdisc", "del", "dev", &vh, "handle", "ffff:", "ingress"],
    );
}

/// The table that holds the anti-spoofing rules, family `bridge`.
///
/// # Why a bridge table, and why the `ip` rule it replaces never matched
///
/// Until 2026-10-02 anti-spoofing was one `inet dlxing fwdeny` rule per port —
/// `iifname <veth> ip saddr != <ip> drop` — and it never dropped a packet.
/// Traffic between two ports of the same bridge reaches the IP layer only
/// through `br_netfilter`, and there `iifname` is the BRIDGE, never the port,
/// so a rule naming the port cannot match. Measured against the engine: a
/// container with `NET_ADMIN` forged a source and reached its neighbour (3/3),
/// and by forging the address of a member of another namespace it walked
/// through namespace isolation (0 packets with its own address, 3 with the
/// forged one). Every policy in this engine keys off the source address.
///
/// In a `bridge` table at `prerouting` the input interface IS the port, the
/// frame is seen before the bridge forwards it (to a neighbour or up to the
/// holder), and nothing depends on `br_netfilter`. Per port it pins:
///
/// - the MAC (`macs`) — a forged source MAC poisons the bridge's forwarding
///   table and steals the frames meant for another workload;
/// - the IPv4 source, exact (`src`) or an administrator-authorised prefix
///   (`srcpfx`, a Kind node's own PodCIDR, a router's declared prefixes);
/// - the ARP sender IP and sender MAC, the same two facts;
/// - the IPv6 source: the ULA exact (`src6`) or an authorised prefix
///   (`srcpfx6`), AND the link-local (`srcll6`) — the ONE `fe80::` the port's
///   MAC autoconfigures (modified EUI-64, see `link_local_of_mac`). The link-
///   local pin is why a MAC-pinned port can no longer forge a neighbour's
///   `fe80::` for ND/ICMPv6 MITM: before `srcll6` the chain accepted all of
///   `fe80::/10` from any pinned port (S4). A port with no known MAC (legacy
///   `spoofbind … -`) has no derivable link-local and keeps the open fe80 ND
///   rule — it has no MAC pin to anchor the derivation to anyway.
///
/// DHCP from `0.0.0.0` and ARP probes from `0.0.0.0` stay allowed: a VM has
/// no address until our DHCP server gives it one. VLAN-tagged frames from a
/// pinned port are dropped, so a spoofed source cannot ride inside a tag.
/// IPv6 DAD from `::` stays allowed, for the same reason as v4 DHCP.
///
/// # A kernel without the `bridge` family
///
/// WSL2's has none (`CONFIG_NF_TABLES_BRIDGE is not set`, measured on 6.18), and
/// no user network could be created there. The `netdev` family sees the same frame
/// on the same port, one hook earlier: the rules are the same, in a chain that a
/// small one per port jumps to ([`port_hook_script`]). It is only the second
/// choice because that hook is tied to a device and has to be made with it.
pub const SPOOF_TABLE: &str = "dlxspoof";

/// The family of this holder's anti-spoofing table, fixed when it is made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SpoofFamily {
    Bridge,
    Netdev,
}

impl SpoofFamily {
    fn nft(self) -> &'static str {
        match self {
            Self::Bridge => "bridge",
            Self::Netdev => "netdev",
        }
    }
}

/// The family in use: the one whose table exists. A control plane that restarts
/// finds the table its predecessor made.
fn spoof_family() -> SpoofFamily {
    if run("nft", &["list", "table", "netdev", SPOOF_TABLE]).is_ok() {
        SpoofFamily::Netdev
    } else {
        SpoofFamily::Bridge
    }
}

/// The `dlxspoof` table as JSON, sets and elements included.
fn list_spoof_table(family: SpoofFamily) -> String {
    let args = ["-j", "list", "table", family.nft(), SPOOF_TABLE];
    crate::capture("nft", &args).unwrap_or_default()
}

/// [`spoof_family`] and its table, in one read for the usual `bridge`.
fn spoof_listing() -> (SpoofFamily, String) {
    let listed = list_spoof_table(SpoofFamily::Bridge);
    if listed.contains(SPOOF_TABLE) {
        return (SpoofFamily::Bridge, listed);
    }
    let family = spoof_family();
    (family, list_spoof_table(family))
}

/// In the `netdev` family: the lines that hook `port` into the shared chain, or
/// with `on: false` only take the hook out. The old one goes first, because one
/// whose device is gone stays behind, tied to nothing, and a port name is reused.
/// Empty for `bridge`, whose single hook sees every port.
fn port_hook_script(family: SpoofFamily, port: &str, on: bool) -> String {
    if family == SpoofFamily::Bridge {
        return String::new();
    }
    let chain = format!(
        "netdev {SPOOF_TABLE} in_{}",
        port.replace(|c: char| !c.is_ascii_alphanumeric(), "_")
    );
    let mut script = format!("add chain {chain}\nflush chain {chain}\ndelete chain {chain}\n");
    if on {
        script.push_str(&format!(
            "add chain {chain} {{ type filter hook ingress device \"{port}\" priority -300; \
             policy accept; }}\nadd rule {chain} jump pre\n"
        ));
    }
    script
}

/// Neighbour Discovery guard (RFC 6620/7513 SAVI, the OpenStack port-security
/// rule): a pinned port may only ADVERTISE its own addresses. Without it a
/// container with `NET_ADMIN` sent an unsolicited Neighbour Advertisement
/// claiming a neighbour's ULA with its own MAC and became a man in the middle
/// of the network's IPv6 (2026-12-02 production review). Solicitations are not
/// filtered by target — asking for someone else's address is what they are
/// for. Redirects never come from a workload. Only for MAC-pinned ports, the
/// ones whose link-local is pinned too (`srcll6`).
///
/// Measured before writing it (nft 1.0.9, two ports on one bridge): a NA for the
/// port's own ULA passes, a forged one for the neighbour's is counted dropped.
const ND_GUARD_RULES: [&str; 2] = [
    "iifname @macports icmpv6 type nd-neighbor-advert iifname . icmpv6 taddr != @src6 iifname . icmpv6 taddr != @srcll6 iifname . icmpv6 taddr != @srcpfx6 counter drop",
    "iifname @ports icmpv6 type nd-redirect counter drop",
];

/// The whole `dlxspoof` table, created once per holder (see
/// [`ensure_spoof_table`]). A set lookup with `accept` ends only THIS chain,
/// which is exactly the scope wanted: every other hook still runs.
fn spoof_table_script(family: SpoofFamily) -> String {
    let hook = match family {
        SpoofFamily::Bridge => "type filter hook prerouting priority -300; policy accept;\n    ",
        SpoofFamily::Netdev => "", // each port's own chain jumps here
    };
    let family = family.nft();
    let nd = ND_GUARD_RULES
        .iter()
        .map(|r| format!("    {r}\n"))
        .collect::<String>();
    format!(
        "table {family} {SPOOF_TABLE} {{
  set ports {{ type ifname; }}
  set macports {{ type ifname; }}
  set macs {{ type ifname . ether_addr; }}
  set src {{ type ifname . ipv4_addr; }}
  set srcpfx {{ type ifname . ipv4_addr; flags interval; }}
  set src6 {{ type ifname . ipv6_addr; }}
  set srcpfx6 {{ type ifname . ipv6_addr; flags interval; }}
  set srcll6 {{ type ifname . ipv6_addr; }}
  chain pre {{
    {hook}iifname @macports iifname . ether saddr != @macs counter drop
    iifname @macports ether type arp iifname . arp saddr ether != @macs counter drop
    iifname @ports ether type {{ 8021q, 8021ad }} counter drop
{nd}    iifname @ports ip saddr 0.0.0.0 udp dport 67 accept
    iifname @ports ether type arp arp saddr ip 0.0.0.0 accept
    iifname @ports ether type ip iifname . ip saddr @src accept
    iifname @ports ether type ip iifname . ip saddr @srcpfx accept
    iifname @ports ether type ip counter drop
    iifname @ports ether type arp iifname . arp saddr ip @src accept
    iifname @ports ether type arp iifname . arp saddr ip @srcpfx accept
    iifname @ports ether type arp counter drop
    iifname @ports ether type ip6 ip6 saddr :: accept
    iifname @ports ether type ip6 iifname . ip6 saddr @srcll6 icmpv6 type != nd-router-advert accept
    iifname @macports ether type ip6 ip6 saddr fe80::/10 counter drop
    iifname @ports ether type ip6 ip6 saddr fe80::/10 icmpv6 type != nd-router-advert accept
    iifname @ports ether type ip6 iifname . ip6 saddr @src6 accept
    iifname @ports ether type ip6 iifname . ip6 saddr @srcpfx6 accept
    iifname @ports ether type ip6 counter drop
  }}
}}
"
    )
}

/// Creates the anti-spoofing table if this holder does not have it yet. A
/// table block re-applied would APPEND its rules a second time, so this checks
/// first and creates the whole thing in one `nft -f` transaction.
fn ensure_spoof_table() -> Result<SpoofFamily> {
    use SpoofFamily::{Bridge, Netdev};
    if run("nft", &["list", "table", "bridge", SPOOF_TABLE]).is_ok() {
        ensure_nd_guard();
        return Ok(Bridge);
    }
    if spoof_family() == Netdev {
        return Ok(Netdev);
    }
    let Err(e) = apply_nft_stdin(&spoof_table_script(Bridge)) else {
        return Ok(Bridge);
    };
    // Never without a table: a kernel that takes neither refuses the port.
    apply_nft_stdin(&spoof_table_script(Netdev)).map_err(|_| e)?;
    tracing::info!("this kernel has no nftables bridge family; anti-spoofing uses netdev");
    Ok(Netdev)
}

/// A spoof table built before [`ND_GUARD_RULES`] existed gets them inserted at
/// the top of its chain, in one transaction — the table is created once per
/// holder, so without this a node would only get the guard on its next
/// rebuild. Best effort: a table from before `srcll6` cannot take the rule
/// (it names that set) and keeps the open behaviour it always had.
fn ensure_nd_guard() {
    let listed =
        crate::capture("nft", &["list", "table", "bridge", SPOOF_TABLE]).unwrap_or_default();
    if let Some(script) = nd_guard_migration(&listed) {
        if let Err(e) = apply_nft_stdin(&script) {
            tracing::warn!(error = %e, "could not add the Neighbour Discovery guard to the anti-spoof table");
        }
    }
}

/// The migration script for a spoof table as `nft list table` printed it, or
/// `None` when it already has the guard or cannot take it. PURE.
fn nd_guard_migration(listed: &str) -> Option<String> {
    if listed.contains("icmpv6 taddr") || !listed.contains("set srcll6") {
        return None;
    }
    // `insert` prepends: in reverse, so the rules end up in their written order.
    Some(
        ND_GUARD_RULES
            .iter()
            .rev()
            .map(|r| format!("insert rule bridge {SPOOF_TABLE} pre {r}\n"))
            .collect(),
    )
}

/// The elements of `set` (as `nft -j list table` prints them) that belong to
/// `port`, rendered back in the form `nft delete element` accepts. Pure, so
/// the parsing is tested against the real JSON shape.
fn spoof_elements_of(json: &str, set: &str, port: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Some(items) = v.get("nftables").and_then(|n| n.as_array()) else {
        return out;
    };
    for item in items {
        let Some(elems) = item
            .get("set")
            .filter(|s| s["name"] == set)
            .and_then(|s| s.get("elem"))
            .and_then(|e| e.as_array())
        else {
            continue;
        };
        for e in elems {
            // A counter or comment wraps the value in `{"elem": {"val": …}}`.
            let val = e.get("elem").and_then(|x| x.get("val")).unwrap_or(e);
            match val {
                serde_json::Value::String(name) if name == port => {
                    out.push(format!("\"{name}\""));
                }
                serde_json::Value::Object(o) => {
                    let Some(parts) = o.get("concat").and_then(|c| c.as_array()) else {
                        continue;
                    };
                    if parts.first().and_then(|p| p.as_str()) != Some(port) {
                        continue;
                    }
                    let rest = match parts.get(1) {
                        Some(serde_json::Value::String(a)) => a.clone(),
                        Some(serde_json::Value::Object(p)) => {
                            let pfx = p.get("prefix");
                            match (
                                pfx.and_then(|x| x.get("addr")).and_then(|a| a.as_str()),
                                pfx.and_then(|x| x.get("len")).and_then(|l| l.as_u64()),
                            ) {
                                (Some(a), Some(l)) => format!("{a}/{l}"),
                                _ => continue,
                            }
                        }
                        _ => continue,
                    };
                    out.push(format!("\"{port}\" . {rest}"));
                }
                _ => {}
            }
        }
    }
    out
}

/// Every anti-spoofing set, in the order [`spoof_forget`] sweeps them. A table
/// built before the v6 upgrade (ADR-0082 phase 4) has no `src6`/`srcpfx6`/
/// `srcll6`; listing a set that is not there yields nothing, so no delete line
/// ever references a missing set and the transaction stays valid.
const SPOOF_SETS: &[&str] = &[
    "ports", "macports", "macs", "src", "srcpfx", "src6", "srcpfx6", "srcll6",
];

/// The `delete element` lines that remove every element naming `port` from
/// [`SPOOF_SETS`], as one nft script fragment (empty when the port is pinned
/// nowhere), from one listing of the table.
/// Split out of [`spoof_forget`] so a (re)bind can run the deletes and the
/// matching adds in a SINGLE transaction — see [`spoof_bind`]. Each line targets
/// only an element that was just LISTED, so applying the fragment never fails on
/// a missing element.
fn spoof_forget_script(family: SpoofFamily, listed: &str, port: &str) -> String {
    let family = family.nft();
    let mut script = String::new();
    for set in SPOOF_SETS {
        for el in spoof_elements_of(listed, set, port) {
            script.push_str(&format!(
                "delete element {family} {SPOOF_TABLE} {set} {{ {el} }}\n"
            ));
        }
    }
    script
}

/// Every element of the anti-spoofing sets that names `port` is removed. Used
/// before a (re)bind and on detach: port names are reused (a VM's tap across
/// restarts, a netns hash), and an element left behind would pin the NEXT
/// workload on that name to the previous one's address.
fn spoof_forget(port: &str) {
    let (family, listed) = spoof_listing();
    let mut script = spoof_forget_script(family, &listed, port);
    script.push_str(&port_hook_script(family, port, false));
    if !script.is_empty() {
        // One transaction; the deletes only reference just-listed elements.
        let _ = apply_nft_stdin(&script);
    }
}

/// Assembles the single-transaction (re)bind script: the `forget` deletes first,
/// then the v4 and MAC adds. Pure (no nft), so the fail-open fix — deletes and
/// adds fused into ONE script — is covered by a unit test. The order matters: a
/// `delete element` of the port's old pin followed by the `add` of the new one,
/// applied atomically, keeps the port continuously present in `@ports`.
fn spoof_rebind_script(
    family: SpoofFamily,
    port: &str,
    ip: &str,
    mac: Option<&str>,
    forget: &str,
) -> String {
    let mut script = String::from(forget);
    script.push_str(&port_hook_script(family, port, true));
    let family = family.nft();
    script.push_str(&format!(
        "add element {family} {SPOOF_TABLE} src {{ \"{port}\" . {ip} }}\n\
         add element {family} {SPOOF_TABLE} ports {{ \"{port}\" }}\n"
    ));
    if let Some(mac) = mac {
        script.push_str(&format!(
            "add element {family} {SPOOF_TABLE} macs {{ \"{port}\" . {mac} }}\n\
             add element {family} {SPOOF_TABLE} macports {{ \"{port}\" }}\n"
        ));
    }
    script
}

/// Pins `port` to `ip` (and to `mac`, when known): from now on a frame
/// arriving on it with another source is dropped. Replaces whatever the port
/// was pinned to before; authorised prefixes ([`spoof_allow_port`]) are set
/// separately and survive only through their own call.
fn spoof_bind(port: &str, ip: &str, mac: Option<&str>) -> Result<()> {
    let family = ensure_spoof_table()?;
    // Forget + v4/MAC rebind fused into a SINGLE nft transaction. `spoof_bind`
    // used to call `spoof_forget` (its own deletes) and THEN apply the adds in a
    // separate transaction; between the two, a reused port left `@ports` while
    // the bridge policy is `accept`, so a frame with a forged source passed in
    // that window (fail-open). Building one script with the deletes before the
    // adds closes it: the port is never absent from `@ports`. The deletes also
    // clear any stale v6 pins (`src6`/`srcll6`); their re-add below is best-effort
    // and `drop`-policy, so that gap is fail-CLOSED.
    let forget = spoof_forget_script(family, &list_spoof_table(family), port);
    let script = spoof_rebind_script(family, port, ip, mac, &forget);
    // One transaction: a port must never be in `ports` without its address
    // (would drop all of its traffic), nor out of `ports` under policy accept
    // (would pass a forged one).
    apply_nft_stdin(&script)?;
    // The container's ULA is pinned to the same port, so the v6 anti-spoof `drop`
    // lets its own v6 source through and nothing else (ADR-0082 phase 4). A SEPARATE,
    // best-effort transaction on purpose: a `dlxspoof` table built before phase 4 has
    // no `src6`, and this must fail harmlessly there rather than abort the v4 bind
    // above — such a holder has v6 off anyway, so nothing passes the v6 `drop`.
    //
    // The port's OWN link-local is pinned too (S4): derived from the pinned MAC via
    // modified EUI-64 (`link_local_of_mac`), it is the single `fe80::` source the
    // anti-spoof then accepts for this port — the v6 analogue of `@src`. Without it the
    // chain accepted all of `fe80::/10` from any pinned port, so a container could forge
    // a neighbour's link-local and MITM east-west v6 (ND/ICMPv6) while keeping its own
    // (pinned) MAC. Same best-effort reasoning as `src6`: a pre-upgrade table has no
    // `srcll6` and must not abort the v4 bind; such a holder keeps the older (open)
    // fe80 rule, which this closes only for tables built with the new script.
    if ipv6_enabled() {
        if let Some(ula) = v6_for(ip) {
            run_ok(
                "nft",
                &[
                    "add",
                    "element",
                    family.nft(),
                    SPOOF_TABLE,
                    "src6",
                    &format!("{{ \"{port}\" . {ula} }}"),
                ],
            );
        }
        if let Some(ll) = mac.and_then(link_local_of_mac) {
            run_ok(
                "nft",
                &[
                    "add",
                    "element",
                    family.nft(),
                    SPOOF_TABLE,
                    "srcll6",
                    &format!("{{ \"{port}\" . {ll} }}"),
                ],
            );
        }
    }
    Ok(())
}

/// Replaces the authorised source PREFIXES of `port` (none = `-`). The exact
/// address and the MAC pinned by [`spoof_bind`] are left alone.
fn spoof_allow_port(port: &str, cidrs: &[&str]) -> Result<()> {
    let family = ensure_spoof_table()?.nft();
    let listed = crate::capture("nft", &["-j", "list", "set", family, SPOOF_TABLE, "srcpfx"])
        .unwrap_or_default();
    let mut script = String::new();
    for el in spoof_elements_of(&listed, "srcpfx", port) {
        script.push_str(&format!(
            "delete element {family} {SPOOF_TABLE} srcpfx {{ {el} }}\n"
        ));
    }
    for c in cidrs {
        script.push_str(&format!(
            "add element {family} {SPOOF_TABLE} srcpfx {{ \"{port}\" . {c} }}\n"
        ));
    }
    if script.is_empty() {
        return Ok(());
    }
    apply_nft_stdin(&script)
}

/// Takes `port` out of the pinned sets (`ports`, `macports`): nothing it sends
/// is checked any more. Its address elements stay, harmless without the port in
/// `ports`, and are cleared with the rest on detach.
fn spoof_off_port(port: &str) {
    let family = spoof_family().nft();
    for set in ["ports", "macports"] {
        run_ok(
            "nft",
            &[
                "delete",
                "element",
                family,
                SPOOF_TABLE,
                set,
                &format!("{{ \"{port}\" }}"),
            ],
        );
    }
}

/// The MAC of `ifname` inside `netns`, as `ip -o link` prints it.
fn mac_in_netns(netns: &str, ifname: &str) -> Option<String> {
    let out = crate::capture("ip", &["-n", netns, "-o", "link", "show", "dev", ifname]).ok()?;
    let mut it = out.split_whitespace();
    while let Some(t) = it.next() {
        if t == "link/ether" {
            return it.next().map(str::to_string).filter(|m| control_mac_ok(m));
        }
    }
    None
}

/// A strict `aa:bb:cc:dd:ee:ff`.
fn control_mac_ok(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Removes the legacy `inet dlxing fwdeny` anti-spoofing rule of a port, the one
/// that never matched (see [`SPOOF_TABLE`]). Kept so a holder that ran an older
/// binary sheds the dead rule the next time the port is attached or detached.
fn clear_antispoof(vh: &str) {
    // Nothing writes that rule any more, so a chain seen without one stays without.
    static NONE_LEFT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if NONE_LEFT.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let listed = crate::capture(
        "nft",
        &[
            "-a",
            "list",
            "chain",
            INGRESS_FAMILY,
            INGRESS_TABLE,
            "fwdeny",
        ],
    )
    .unwrap_or_default();
    let needle = format!("iifname \"{vh}\"");
    let legacy = |l: &str| l.contains("iifname \"") && l.contains("saddr !=") && l.contains("drop");
    if listed.contains("chain fwdeny") && !listed.lines().any(legacy) {
        NONE_LEFT.store(true, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    for line in listed.lines() {
        if line.contains(&needle) && line.contains("saddr") && line.contains("drop") {
            if let Some(h) = line
                .rsplit("# handle ")
                .next()
                .and_then(|x| x.trim().parse::<u32>().ok())
            {
                run_ok(
                    "nft",
                    &[
                        "delete",
                        "rule",
                        INGRESS_FAMILY,
                        INGRESS_TABLE,
                        "fwdeny",
                        "handle",
                        &h.to_string(),
                    ],
                );
            }
        }
    }
}

/// Creates a `tap` for a VM, attached to its network's BRIDGE (creates the bridge + DHCP if
/// missing). QEMU (running in the infra netns) uses this tap; the guest gets an IP from the
/// network's udhcpd (gateway = ingress). Runs in the holder.
/// `ip`/`namespace` are `None` for the legacy 4-token control line (a VM in the
/// `default` namespace, and any caller running an older binary): the tap is
/// created exactly as before and nothing joins the namespace sets. With them,
/// the VM's future DHCP address is registered in `@dlxall`/`@dlxns_<ns>` — the
/// same membership `do_attach` gives a container, which is half of what makes
/// the isolation hold (the other half is the chain, installed host-side by
/// `apply_firewall`).
fn do_vmtap(
    tap: &str,
    bridge: &str,
    gateway: &str,
    ip: Option<&str>,
    namespace: Option<&str>,
) -> Result<()> {
    let tap = sanitize(tap);
    let bridge = sanitize(bridge);
    ensure_net_bridge(&bridge, gateway)?;
    run_ok("ip", &["link", "del", &tap]); // clears leftovers
    run("ip", &["tuntap", "add", "dev", &tap, "mode", "tap"])?;
    if let Some(mtu) = overlay_mtus().get(&bridge) {
        run("ip", &["link", "set", &tap, "mtu", &mtu.to_string()])?;
    }
    run("ip", &["link", "set", &tap, "master", &bridge])?;
    crate::netlink::link_set_up(&tap)?; // KRN-0001: native netlink
    if let (Some(ip), Some(ns)) = (ip, namespace) {
        // ANTI-SPOOFING on the VM's tap, for the same reason `do_attach`/
        // `do_attach_extra` have it on a container's veth — and it matters MORE
        // here: a VM runs a guest kernel we do not control, so nothing inside it
        // stops it from putting an arbitrary source address on the wire. Every
        // policy this engine enforces keys off the source IP (the cross-namespace
        // drop matches `@dlxall`, a `kind: Dependency` allows a specific peer
        // address), so without this rule a guest forges a saddr outside `@dlxall`
        // — or one belonging to a peer of the target namespace — and walks
        // straight through the isolation. The bridge forwards on MAC and does not
        // look at the IP, so this is the only place it can be caught.
        // The anti-spoofing binding itself is the `spoofbind` line `vm_attach`
        // sends right after this one, for EVERY VM with a lease — the default
        // namespace included, which this namespaced form never reaches.
        clear_antispoof(&tap);
        ns_set_join(ip, ns);
    }
    Ok(())
}

/// Removes a VM's `tap` (on `vm rm`/stop). Best-effort.
fn do_vmtapdel(tap: &str) -> Result<()> {
    let tap = sanitize(tap);
    // Drop the anti-spoof rule with the tap, exactly as `do_detach_extra` does
    // for a veth: tap names are reused across VM restarts, and a leftover rule
    // pinned to the previous VM's address would silently blackhole the next one.
    clear_antispoof(&tap);
    spoof_forget(&tap);
    run_ok("ip", &["link", "del", &tap]);
    Ok(())
}

/// An FDB destination can only be an IP (v4/v6): hex digits, `.`, `:`. Rejects
/// everything else BEFORE passing it to `bridge`/`ip`. It goes via argv (not shell), but
/// we keep the audit's `valid_*` discipline — a destination with a space/`;`/`|`
/// never reaches a command. (An empty value was already filtered by the caller.)
fn valid_fdb_dst(dst: &str) -> bool {
    !dst.is_empty()
        && dst.len() <= 45 // cap of a textual IPv6
        && dst.chars().all(|c| c.is_ascii_hexdigit() || c == '.' || c == ':')
}

/// **Brings up an overlay network's VXLAN uplink** in the infra netns (port of
/// `crate::Net::ensure_vxlan` to the rootless holder model): ensures the network's
/// `<bridge>`, creates the device `<dev>` (id `<vni>`, port 4789, `nolearning`)
/// mastering it, and seeds the FDB with a "broadcast" entry (`00:…:00`) for each
/// peer destination (`dsts_csv` = `wg_ip` if the overlay is encrypted, otherwise `node_ip`;
/// `-` = still no peers). Idempotent: only creates what's missing, only seeds new FDB.
fn do_vxlan(dev: &str, vni: &str, bridge: &str, gateway: &str, dsts_csv: &str) -> Result<()> {
    let dev = sanitize(dev);
    let bridge = sanitize(bridge);
    let vni: u32 = vni
        .parse()
        .map_err(|_| Error::InvalidVni(format!("invalid vni: {vni}")))?;
    // The overlay's bridge is a normal holder network bridge — the same function that
    // `attach`/`vmtap` use, so containers and VXLAN share the same L2.
    ensure_net_bridge(&bridge, gateway)?;
    let exists = crate::capture("ip", &["link", "show", &dev])
        .map(|o| o.contains(dev.as_str()))
        .unwrap_or(false);
    if !exists {
        run(
            "ip",
            &[
                "link",
                "add",
                &dev,
                "type",
                "vxlan",
                "id",
                &vni.to_string(),
                "dstport",
                crate::VXLAN_PORT,
                "nolearning",
            ],
        )?;
    }
    // Before it joins the bridge, or the first frames would cross unfiltered.
    // On one that is there already too: an older version left it without.
    filter_uplink(&dev, &bridge, gateway)?;
    if let Some(mtu) = overlay_mtus().get(&bridge) {
        set_bridge_mtu(&bridge, &dev, *mtu)?;
    }
    if !exists {
        run_ok("ip", &["link", "set", &dev, "master", &bridge]);
        let _ = crate::netlink::link_set_up(&dev); // KRN-0001: native netlink (best-effort)
    }
    if dsts_csv != "-" {
        let have = crate::capture("bridge", &["fdb", "show", "dev", &dev]).unwrap_or_default();
        for dst in dsts_csv
            .split(',')
            .map(str::trim)
            .filter(|d| valid_fdb_dst(d))
        {
            // EXACT match by token (not `contains`): otherwise 10.0.0.5 would be "already
            // present" for being a substring of a 10.0.0.50 in the FDB → never seeded.
            let present = have.lines().any(|l| l.split_whitespace().any(|t| t == dst));
            if !present {
                run_ok(
                    "bridge",
                    &[
                        "fdb",
                        "append",
                        "00:00:00:00:00:00",
                        "dev",
                        &dev,
                        "dst",
                        dst,
                    ],
                );
            }
        }
    }
    Ok(())
}

/// The table that keeps each node's own services on that node.
const UPLINK_TABLE: &str = "dlxuplink";

/// What must not cross between the nodes of an overlay (ADR-0154 D5). Every node
/// has the gateway address, a DHCP server and router advertisements of its own:
/// crossing, they answer the workloads of another node, and whichever answer
/// comes last takes their traffic.
const UPLINK_RULES: [&str; 4] = [
    "ether type arp arp daddr ip @gateways counter drop",
    "ether type arp arp saddr ip @gateways counter drop",
    "udp dport { 67, 68, 546, 547 } counter drop",
    "icmpv6 type nd-router-advert counter drop",
];

/// One transaction that puts [`UPLINK_RULES`] on the uplink `dev`, whatever was
/// there. Pure.
///
/// Both directions, so that a node also protects a peer of an older version.
/// The `netdev` family, for a kernel with no `bridge` one, has the way in only:
/// its hook on the way out needs Linux 5.16. There each node still filters all
/// that reaches it.
fn uplink_filter_script(family: SpoofFamily, dev: &str, gateway: Ipv4Addr) -> String {
    let t = format!("{} {UPLINK_TABLE}", family.nft());
    let mut s = format!(
        "add table {t}\nadd set {t} gateways {{ type ipv4_addr; }}\n\
         add element {t} gateways {{ {gateway} }}\n\
         add chain {t} uplink\nflush chain {t} uplink\n"
    );
    for r in UPLINK_RULES {
        s.push_str(&format!("add rule {t} uplink {r}\n"));
    }
    match family {
        SpoofFamily::Bridge => {
            for (chain, hook, side) in [
                ("in", "prerouting", "iifname"),
                ("out", "postrouting", "oifname"),
            ] {
                s.push_str(&format!(
                    "add chain {t} {chain} {{ type filter hook {hook} priority 0; policy accept; }}\n\
                     flush chain {t} {chain}\n\
                     add rule {t} {chain} {side} \"dlxvx*\" jump uplink\n"
                ));
            }
        }
        // Tied to a device: remade, because one whose device is gone stays.
        SpoofFamily::Netdev => s.push_str(&format!(
            "add chain {t} in_{dev}\nflush chain {t} in_{dev}\ndelete chain {t} in_{dev}\n\
             add chain {t} in_{dev} {{ type filter hook ingress device \"{dev}\" priority 0; policy accept; }}\n\
             add rule {t} in_{dev} jump uplink\n"
        )),
    }
    s
}

/// Refuses the uplink when the kernel takes neither form: without the filter a
/// workload can lose its gateway to another node, at random.
fn filter_uplink(dev: &str, bridge: &str, fallback: &str) -> Result<()> {
    let gateway = cidr_of_bridge(bridge)
        .and_then(|c| c.gateway())
        .unwrap_or_else(|| fallback.to_string());
    let gateway = gateway
        .parse()
        .map_err(|_| Error::InvalidControlCommand(format!("not a gateway: {gateway:?}")))?;
    let apply = |family| apply_nft_stdin(&uplink_filter_script(family, dev, gateway));
    apply(SpoofFamily::Bridge).or_else(|e| apply(SpoofFamily::Netdev).map_err(|_| e))
}

/// Gives `bridge`, its uplink and every port already on it one MTU, both ends of
/// each veth included: a workload left with a larger one would send frames that
/// the uplink drops without a word.
fn set_bridge_mtu(bridge: &str, uplink: &str, mtu: u32) -> Result<()> {
    let mtu = mtu.to_string();
    run("ip", &["link", "set", uplink, "mtu", &mtu])?;
    let shown = crate::capture("ip", &["-o", "link", "show", "master", bridge])?;
    for port in shown.lines().filter_map(BridgePort::parse) {
        if port.mtu == mtu {
            continue;
        }
        if let Some((netns, end)) = port.inside {
            run_ok(
                "ip",
                &["-n", netns, "link", "set", "dev", &end, "mtu", &mtu],
            );
        }
        run_ok("ip", &["link", "set", port.name, "mtu", &mtu]);
    }
    run("ip", &["link", "set", bridge, "mtu", &mtu])
}

/// One line of `ip -o link show master <bridge>`.
struct BridgePort<'a> {
    name: &'a str,
    mtu: &'a str,
    /// The other end of a veth: its named netns, and `if<index>` there.
    inside: Option<(&'a str, String)>,
}

impl<'a> BridgePort<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let mut words = line.split_whitespace();
        let (name, peer) = match words.nth(1)?.trim_end_matches(':').split_once('@') {
            Some((name, peer)) => (name, Some(peer)),
            None => (line.split_whitespace().nth(1)?.trim_end_matches(':'), None),
        };
        let after = |key: &str| line.split_whitespace().skip_while(|w| *w != key).nth(1);
        Some(Self {
            name,
            mtu: after("mtu")?,
            inside: after("link-netns").zip(peer.map(String::from)),
        })
    }
}

/// Removes ONE peer's FDB entry from a VXLAN uplink (runs in the holder).
///
/// The inverse of the seeding `do_vxlan` does. Without it a node dropped from the
/// manifest kept receiving this node's broadcast/unknown-unicast traffic, because
/// the `00:00:00:00:00:00 dst <ip>` entry is what makes the VXLAN flood to it.
///
/// **Reads the FDB first, with the same EXACT token match** the seeding uses, and
/// for the same reason: `contains` would let `10.0.0.5` match a listed
/// `10.0.0.50`. Here that trap cuts the other way and is worse — a substring hit
/// would delete a peer that was never asked for.
///
/// Absent is `Ok`: the caller re-runs this on every converge, and a peer already
/// gone is the normal state, not a failure.
fn do_vxlan_peer_del(dev: &str, dst: &str) -> Result<()> {
    let dev = sanitize(dev);
    if !valid_fdb_dst(dst) {
        return Err(Error::InvalidFdbDst(format!("invalid FDB dst: '{dst}'")));
    }
    let have = crate::capture("bridge", &["fdb", "show", "dev", &dev]).unwrap_or_default();
    if !have.lines().any(|l| l.split_whitespace().any(|t| t == dst)) {
        return Ok(());
    }
    run(
        "bridge",
        &["fdb", "del", "00:00:00:00:00:00", "dev", &dev, "dst", dst],
    )
}

/// Removes a private network's bridge from the infra netns (on `network rm`), and
/// everything the holder built AROUND it.
///
/// **It used to delete the link and nothing else.** Measured on `network rm` of a
/// network with an egress policy: the bridge went, and `@dlxbr` still listed it,
/// `@netpair` still held its self-pair, `fwdeny` still carried its `deny` rule and
/// its DHCP thread kept running. Recreating the network under the same name (same
/// bridge name) then came up with no DHCP server and with the OLD `deny` in force
/// while `net egress show` answered `allow` — the record and the dataplane
/// disagreeing, in the direction nobody asked for.
///
/// Also the teardown of a VXLAN uplink (`vxlan_remove`): that device is not a
/// network bridge and owns none of this, so only the link goes.
fn do_netdel(bridge: &str) -> Result<()> {
    let bridge = sanitize(bridge);
    if bridge == INFRA_BRIDGE {
        return Err(Error::IngressBridgeProtected(
            "the default ingress bridge cannot be removed".into(),
        ));
    }
    if bridge.starts_with("dlxn") {
        DHCP_SERVERS.release(&bridge);
        // The default state is "allow, no hosts": it removes this bridge's rules and
        // inserts none — the same function that wrote them, so the two cannot
        // disagree about what a rule of this bridge looks like.
        let _ = apply_egress_from_state(&bridge, &EgressState::default());
        fqdn_forget(&bridge);
        let pairs = crate::capture(
            "nft",
            &["list", "map", INGRESS_FAMILY, INGRESS_TABLE, NETPAIR_MAP],
        )
        .unwrap_or_default();
        for spec in netdel_nft_deletes(&bridge, &pairs) {
            let args: Vec<&str> = spec.iter().map(String::as_str).collect();
            run_ok("nft", &args);
        }
    }
    run_ok("ip", &["link", "del", &bridge]);
    Ok(())
}

/// The `nft delete element` argument vectors that take `bridge` out of the
/// isolation model: its `@dlxbr` member, and EVERY `@netpair` key that names it —
/// the self-pair [`isolation_elements`] installed, and any route pair whose record
/// was already gone (a pair naming a bridge that no longer exists would silently
/// open a path to whatever network gets that bridge name next).
///
/// PURE: `netpair_listing` is the output of `nft list map`, so what gets deleted is
/// checkable without a holder. The self-pair is always included, even when the
/// listing came back empty — a failed read must not turn into "nothing to delete".
fn netdel_nft_deletes(bridge: &str, netpair_listing: &str) -> Vec<Vec<String>> {
    let del = |set: &str, element: String| -> Vec<String> {
        ["delete", "element", INGRESS_FAMILY, INGRESS_TABLE, set]
            .iter()
            .map(|s| s.to_string())
            .chain(std::iter::once(element))
            .collect()
    };
    let mut pairs: Vec<(String, String)> = vec![(bridge.to_string(), bridge.to_string())];
    // Quoted strings are the odd fields of a split on `"`; two of them joined by a
    // bare `.` are one `ifname . ifname` key.
    let fields: Vec<&str> = netpair_listing.split('"').collect();
    let mut i = 1;
    while i + 2 < fields.len() {
        if fields[i + 1].trim() == "." {
            let (a, b) = (fields[i], fields[i + 2]);
            if (a == bridge || b == bridge) && !pairs.iter().any(|(x, y)| x == a && y == b) {
                pairs.push((a.to_string(), b.to_string()));
            }
            i += 4;
        } else {
            i += 2;
        }
    }
    let mut out = vec![del(DLXBR_SET, format!("{{ \"{bridge}\" }}"))];
    out.extend(
        pairs
            .into_iter()
            .map(|(a, b)| del(NETPAIR_MAP, format!("{{ \"{a}\" . \"{b}\" }}"))),
    );
    out
}

/// Installs the DNAT of a published port in the `dlxing`'s `pre` chain (runs in the
/// holder): traffic that arrived via the slirp (the tap's `daddr`) on `host_port` is
/// rewritten to `<cip>:<cport>`. Defensive validations against injection in `nft`.
fn do_publish(proto: &str, host_port: &str, cip: &str, cport: &str) -> Result<()> {
    validate_publish(proto, host_port, cip, cport)?;
    run(
        "nft",
        &[
            "add",
            "rule",
            INGRESS_FAMILY,
            INGRESS_TABLE,
            "pre",
            "ip",
            "daddr",
            SLIRP_IP,
            proto,
            "dport",
            host_port,
            "dnat",
            "to",
            &format!("{cip}:{cport}"),
        ],
    )
}

/// Removes a `host_port`'s DNAT (by handle) from the `pre` chain. Best-effort.
/// `proto` narrows it to one protocol; `None` removes every proto on that port.
/// The `dport <n>` needle alone matched a `tcp dport n` rule and a `udp dport n` rule
/// alike, so unpublishing one protocol tore down the other's DNAT too.
fn do_unpublish(host_port: &str, proto: Option<&str>) -> Result<()> {
    if !is_port(host_port) {
        return Err(Error::InvalidPort(format!("invalid port: {host_port}")));
    }
    if let Some(p) = proto {
        if p != "tcp" && p != "udp" {
            return Err(Error::InvalidProto(format!("invalid proto: {p}")));
        }
    }
    // lists the chain with handles and deletes the rule(s) matching the dport.
    let listed = crate::capture(
        "nft",
        &["-a", "list", "chain", INGRESS_FAMILY, INGRESS_TABLE, "pre"],
    )
    .unwrap_or_default();
    let needle = match proto {
        Some(p) => format!("{p} dport {host_port} "),
        None => format!("dport {host_port} "),
    };
    for line in listed.lines() {
        if line.contains(&needle) {
            if let Some(handle) = line
                .rsplit("# handle ")
                .next()
                .and_then(|h| h.trim().parse::<u32>().ok())
            {
                run_ok(
                    "nft",
                    &[
                        "delete",
                        "rule",
                        INGRESS_FAMILY,
                        INGRESS_TABLE,
                        "pre",
                        "handle",
                        &handle.to_string(),
                    ],
                );
            }
        }
    }
    Ok(())
}

/// GLOBAL egress policy of the single ingress (runs INSIDE the infra netns,
/// where the holder has CAP_NET_ADMIN). `deny` adds `forward oifname tap0 drop`
/// (blocks all egress to the Internet); `allow` removes it. The per-workload
/// firewall rules (accept) that appear BEFORE in the `forward` chain still
/// open specific exceptions — so this is the BASE egress policy.
/// Whether an `nft -a list chain` line is the ONE global blanket egress rule
/// (`oifname "tap0" drop`, no `iifname`) that `do_egress` is allowed to
/// delete before (re)applying its new policy.
///
/// BUG FOUND, fixed here: the original check was just `contains("oifname
/// \"tap0\"") && contains("drop")`, with no `iifname` exclusion. Every
/// PER-NETWORK egress rule installed by `apply_egress_from_state`/
/// `egress_specs` has the shape `iifname "<bridge>" oifname "tap0" ...
/// drop` — it ALSO contains both substrings. A later, unrelated global
/// `egress allow`/`deny` silently deleted a network's own `deny`/
/// `allowlist` terminal drop rule, reopening full Internet egress for that
/// network with no error and no indication the per-network policy was
/// wiped — a data-exfiltration path reopened by an unrelated command.
/// Excluding any line that also contains `iifname` is exactly "the global
/// rule has no iifname" — every `apply_egress_from_state` rule always
/// starts with one (see `egress_specs`'s `base()` helper).
fn is_global_egress_drop_line(line: &str) -> bool {
    line.contains("oifname \"tap0\"") && line.contains("drop") && !line.contains("iifname")
}

fn do_egress(policy: &str) -> Result<()> {
    if policy != "deny" && policy != "allow" {
        return Err(Error::InvalidEgressPolicy(format!(
            "invalid egress policy: {policy}"
        )));
    }
    let listed = crate::capture(
        "nft",
        &[
            "-a",
            "list",
            "chain",
            INGRESS_FAMILY,
            INGRESS_TABLE,
            "fwdeny",
        ],
    )
    .unwrap_or_default();
    // One transaction, like [`egress_replace_script`]: re-applying `deny` used
    // to delete the drop and add it back in two, with the node open in between.
    let mut script = String::new();
    for line in listed.lines() {
        if is_global_egress_drop_line(line) {
            if let Some(handle) = line
                .rsplit("# handle ")
                .next()
                .and_then(|h| h.trim().parse::<u32>().ok())
            {
                script.push_str(&format!(
                    "delete rule {INGRESS_FAMILY} {INGRESS_TABLE} fwdeny handle {handle}\n"
                ));
            }
        }
    }
    if policy == "deny" {
        script.push_str(&format!(
            "add rule {INGRESS_FAMILY} {INGRESS_TABLE} fwdeny oifname \"tap0\" drop\n"
        ));
    }
    if script.is_empty() {
        return Ok(());
    }
    apply_nft_stdin(&script)
}

/// PER-NETWORK egress (workspace): controls the egress→Internet of ONE bridge, without
/// affecting the others. Idempotent (removes that bridge's old rules first).
/// Supports `deny`/`allow`/`allowlist:<cidrs>` (NET-A).
fn do_egress_net(bridge: &str, policy: &str) -> Result<()> {
    if !(policy == "allow" || policy == "deny" || policy.starts_with("allowlist:")) {
        return Err(Error::InvalidEgressPolicy(format!(
            "invalid egress policy: {policy}"
        )));
    }
    let norm = (policy != "allow").then(|| policy.to_string());
    let bridge = sanitize(bridge);
    // Persists the new policy and re-applies the COMPLETE chain (policy + existing
    // FQDN hosts) — so `egress net` and `egress host` compose.
    let state = update_netdef_egress(&bridge, |e| {
        e.policy = norm.clone();
        // An allowed host is what closes the rest: kept, `allow` said ALLOWED
        // over a network that stayed shut (#1790).
        if norm.is_none() {
            e.hosts.clear();
        }
    })?
    .unwrap_or(EgressState {
        policy: norm,
        hosts: Vec::new(),
    });
    apply_egress_from_state(&bridge, &state)
}

// ---- egress by HOSTNAME (FQDN allowlist via DNS-snooping) -------------------
//
// nft only knows about IPs; to allow "egress only to *.github.com" the holder sees the
// DNS responses it already forwards (the ingress's resolver) and injects the A-records
// of the allowed hostnames into a per-bridge nft `set` that the egress accepts. It's the
// Cilium FQDN-policy, but 100% rootless (nft + DNS in the holder, no eBPF).

/// FQDN allowlist shared between the control thread (registers in `egress-host`)
/// and the DNS thread (populates the set with the A-records). Tuples `(bridge, set, suffix)`.
/// The suffix `github.com` matches `github.com` AND `*.github.com`.
static FQDN_ALLOW: std::sync::Mutex<Vec<(String, String, String)>> =
    std::sync::Mutex::new(Vec::new());

/// Name (short, <= nft's limit) of a bridge's FQDN set.
fn fqdn_set(bridge: &str) -> String {
    format!("dlxfq{:08x}", crate::fnv32(bridge))
}

/// Registers an allowed hostname for a bridge's egress: creates the nft set (with
/// `flags timeout` so entries expire with the TTL), reprograms the bridge's egress
/// to `DNS + @set + drop`, and memorizes the suffix for the DNS to populate.
fn do_egress_host(bridge: &str, suffix: &str, remove: bool) -> Result<()> {
    let bridge = sanitize(bridge);
    let suffix = suffix
        .trim()
        .trim_start_matches("*.")
        .trim_matches('.')
        .to_lowercase();
    // Anti-injection: a hostname is [a-z0-9.-], with at least one dot, <= 253.
    if suffix.is_empty()
        || suffix.len() > 253
        || !suffix.contains('.')
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err(Error::InvalidEgressHostname(format!(
            "invalid hostname: {suffix:?}"
        )));
    }
    // Persists the hostname and re-applies the COMPLETE chain (composes with the CIDR
    // policy if any). `apply_egress_from_state` creates the set and registers in FQDN_ALLOW.
    if remove {
        let state = update_netdef_egress(&bridge, |e| {
            e.hosts.retain(|h| *h != suffix);
            // The list was what closed the network, and its last name leaving
            // must not open it.
            if e.hosts.is_empty() && e.policy.is_none() {
                e.policy = Some("deny".into());
            }
        })?;
        let Some(state) = state else { return Ok(()) };
        apply_egress_from_state(&bridge, &state)?;
        // What was learnt for the host goes with it; the others are learnt again
        // at the next DNS answer.
        run_ok(
            "nft",
            &[
                "flush",
                "set",
                INGRESS_FAMILY,
                INGRESS_TABLE,
                &fqdn_set(&bridge),
            ],
        );
        return Ok(());
    }
    let state = update_netdef_egress(&bridge, |e| {
        if !e.hosts.contains(&suffix) {
            e.hosts.push(suffix.clone());
        }
    })?
    .unwrap_or(EgressState {
        policy: None,
        hosts: vec![suffix],
    });
    apply_egress_from_state(&bridge, &state)
}

/// Extracts the IPv4s from the A-records of a DNS response (bounds-checked; tolerates
/// name compression by skipping via RDLENGTH). PURE — testable without a network.
fn parse_a_records(resp: &[u8]) -> Vec<[u8; 4]> {
    let mut out = Vec::new();
    if resp.len() < 12 {
        return out;
    }
    let qd = u16::from_be_bytes([resp[4], resp[5]]) as usize;
    let an = u16::from_be_bytes([resp[6], resp[7]]) as usize;
    let mut i = 12usize;
    // skip the QDCOUNT questions (name + QTYPE + QCLASS)
    for _ in 0..qd {
        i = skip_name(resp, i);
        i += 4;
        if i > resp.len() {
            return out;
        }
    }
    // read ANCOUNT answers
    for _ in 0..an {
        i = skip_name(resp, i);
        if i + 10 > resp.len() {
            break;
        }
        let rtype = u16::from_be_bytes([resp[i], resp[i + 1]]);
        let rdlen = u16::from_be_bytes([resp[i + 8], resp[i + 9]]) as usize;
        i += 10;
        if i + rdlen > resp.len() {
            break;
        }
        if rtype == 1 && rdlen == 4 {
            out.push([resp[i], resp[i + 1], resp[i + 2], resp[i + 3]]);
        }
        i += rdlen;
    }
    out
}

/// Advances the offset past a DNS name (labels or 0xC0 compression pointer).
fn skip_name(b: &[u8], mut i: usize) -> usize {
    while i < b.len() {
        let len = b[i] as usize;
        if len == 0 {
            return i + 1;
        }
        if len & 0xc0 == 0xc0 {
            return i + 2; // compression pointer: 2 bytes, end of the name
        }
        i += 1 + len;
    }
    i
}

/// If `name` matches an allowed suffix, injects `resp`'s A-records into the corresponding
/// nft set(s), with timeout (renews on each resolution). Best-effort.
fn snoop_fqdn(name: &str, resp: &[u8]) {
    let n = name.trim_end_matches('.').to_lowercase();
    let sets: Vec<String> = match FQDN_ALLOW.lock() {
        Ok(g) => g
            .iter()
            .filter(|(_, _, suf)| n == *suf || n.ends_with(&format!(".{suf}")))
            .map(|(_, set, _)| set.clone())
            .collect(),
        Err(_) => return,
    };
    if sets.is_empty() {
        return;
    }
    for ip in parse_a_records(resp) {
        let ips = format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
        for set in &sets {
            run_ok(
                "nft",
                &[
                    "add",
                    "element",
                    INGRESS_FAMILY,
                    INGRESS_TABLE,
                    set,
                    &format!("{{ {ips} timeout 1h }}"),
                ],
            );
        }
    }
}

/// Pre-flight of an `nft` ruleset (`nft -c -f -`): returns `true` if it's ACCEPTED,
/// WITHOUT applying it. It's the "golden rule" of the L4 protection — we only apply after the
/// kernel confirms it supports the syntax (e.g.: `meter`/`ct count`).
fn nft_check(script: &str) -> bool {
    use std::io::Write;
    let mut child = match Command::new("nft")
        .args(["-c", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    if let Some(mut si) = child.stdin.take() {
        let _ = si.write_all(script.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

/// L4 DDoS protection (req #5): PER-SOURCE rate-limit + ct-count of NEW inbound
/// connections (via tap0), in the dlxing's `forward`. Not global (each source has
/// its own bucket → it's not self-DoS). `counter drop` makes the excesses OBSERVABLE
/// (detection). best-effort + `nft -c` pre-flight: if the kernel doesn't support `meter`,
/// it DEGRADES (doesn't apply, doesn't break the ruleset). Idempotent (clears first).
/// The nft script that installs the guard's two meter rules. Split out of
/// `do_l4guard` so the chain it writes to is readable by a test without a
/// kernel: `clear_l4guard` has to scrub the SAME chain, and for four months it
/// did not (see `l4guard_scrub_argv`).
fn l4guard_add_script(conn_rate: u32, conn_max: u32) -> String {
    let rate = conn_rate.clamp(1, 100_000);
    let burst = rate.saturating_mul(2).max(1);
    let max = conn_max.clamp(1, 1_000_000);
    // `insert`, not `add`: the `forward` chain accepts `iifname "tap0"` a few
    // rules in, and an `accept` is terminal for the chain — so rules APPENDED
    // after it were never reached by a single inbound packet. The guard was
    // installed, listed by `net l4guard status` with zero counters forever, and
    // governed nothing (2026-12-02 production review). Inserted at the top, they
    // see every new connection before any accept; they only match `ct state
    // new`, so established traffic is untouched.
    format!(
        "insert rule {INGRESS_FAMILY} {t} forward iifname \"tap0\" ct state new meter dlx_conn_rate \
            {{ ip saddr limit rate over {rate}/second burst {burst} packets }} counter drop\n\
         insert rule {INGRESS_FAMILY} {t} forward iifname \"tap0\" ct state new meter dlx_conn_count \
            {{ ip saddr ct count over {max} }} counter drop\n",
        t = INGRESS_TABLE,
    )
}

/// `<ingress>/l4guard` — the guard the operator asked for, `<rate> <max>`.
/// Absent when none was asked for (or it was cleared).
///
/// The meter rules live in the holder's netns, so a rebuilt netns (the pin
/// died) used to come back without them while `net l4guard set` had reported
/// it on: the operator's choice survived only as long as one process did.
fn l4guard_record_path() -> PathBuf {
    ingress_dir().join("l4guard")
}

/// Parses the record's `<rate> <max>`; `None` for anything else.
fn parse_l4guard_record(raw: &str) -> Option<(u32, u32)> {
    let mut it = raw.split_whitespace();
    let rate = it.next()?.parse().ok()?;
    let max = it.next()?.parse().ok()?;
    it.next().is_none().then_some((rate, max))
}

fn do_l4guard(conn_rate: u32, conn_max: u32) -> Result<()> {
    clear_l4guard();
    let script = l4guard_add_script(conn_rate, conn_max);
    // GOLDEN RULE: only applies if the kernel accepts the syntax. A kernel
    // without `meter` cannot run the guard, and that is said, not swallowed.
    if !nft_check(&script) {
        return Err(Error::Command {
            context: "l4guard",
            message: "this kernel's nftables does not accept the guard's meters".into(),
        });
    }
    apply_nft_stdin(&script)?;
    let _ = std::fs::write(l4guard_record_path(), format!("{conn_rate} {conn_max}\n"));
    Ok(())
}

/// Holder side, when the netns is BUILT: re-installs the guard the operator
/// recorded. There is no guard without a record: the built-in `50/200` default
/// this replaced never matched a packet (see [`l4guard_add_script`]), and
/// turning it on silently by fixing the order would cap every client behind the
/// slirp loopback (all seen as `10.0.2.2`) at 200 connections on upgrade.
fn apply_recorded_l4guard() {
    let Ok(raw) = std::fs::read_to_string(l4guard_record_path()) else {
        return;
    };
    match parse_l4guard_record(&raw) {
        Some((rate, max)) => {
            if let Err(e) = do_l4guard(rate, max) {
                tracing::warn!(error = %e, "could not restore the recorded L4 guard");
            }
        }
        None => tracing::warn!(
            path = %l4guard_record_path().display(),
            "the recorded L4 guard is unreadable; the guard is OFF until it is set again"
        ),
    }
}

/// Removes the L4 guard rules from the `forward` (and, with them, the dynamic meters —
/// a meter with no rules referencing it is freed). Idempotent.
/// The `nft` argv `clear_l4guard` reads the guard's rules back from. Split out
/// for the same reason as `l4guard_add_script`: these two chains have to match,
/// and nothing but a test says so. c07990ec moved every chain-listing helper in
/// this file from `forward` to `fwdeny` when the default-DENY chain was split
/// out, and left the guard's WRITER on `forward` — so `clear` deleted handles
/// from a chain the meter rules were never in. It exited 0, printed
/// "l4guard: cleared", and the guard stayed up, dropping traffic with no
/// documented way to turn it off.
fn l4guard_scrub_argv() -> [&'static str; 6] {
    [
        "-a",
        "list",
        "chain",
        INGRESS_FAMILY,
        INGRESS_TABLE,
        "forward",
    ]
}

fn clear_l4guard() {
    let _ = std::fs::remove_file(l4guard_record_path());
    let argv = l4guard_scrub_argv();
    let chain = argv[5];
    let listed = crate::capture("nft", &argv).unwrap_or_default();
    for line in listed.lines() {
        if line.contains("dlx_conn_rate") || line.contains("dlx_conn_count") {
            if let Some(h) = line
                .rsplit("# handle ")
                .next()
                .and_then(|x| x.trim().parse::<u32>().ok())
            {
                run_ok(
                    "nft",
                    &[
                        "delete",
                        "rule",
                        INGRESS_FAMILY,
                        INGRESS_TABLE,
                        chain,
                        "handle",
                        &h.to_string(),
                    ],
                );
            }
        }
    }
}

/// Validates a publish's fields before putting them into an `nft` command (defense
/// against injection): `tcp`/`udp` protocol, numeric ports, IP in the infra subnet.
fn validate_publish(proto: &str, host_port: &str, cip: &str, cport: &str) -> Result<()> {
    if proto != "tcp" && proto != "udp" {
        return Err(Error::InvalidProto(format!("invalid protocol: {proto}")));
    }
    if !is_port(host_port) || !is_port(cport) {
        return Err(Error::InvalidPort("invalid port (1..65535)".into()));
    }
    if !is_ingress_ip(cip) {
        return Err(Error::IpOutsideIngressSpace(format!(
            "IP {cip} outside the ingress space (10.200-254.x)"
        )));
    }
    Ok(())
}

fn is_port(p: &str) -> bool {
    p.parse::<u16>().map(|n| n >= 1).unwrap_or(false)
}

/// `true` if `ip` is a valid address of the ingress SPACE (`10.{200..=254}.x.x`,
/// unicast): the default network (10.200) or a private network (10.201+). Anti-injection
/// defense without fixing a single `/16`.
/// Workload space (`10.200.0.0`–`10.254.255.255`, see
/// `delonix_compute::workload_net` — shared with `delonix-tunnel`, which uses the
/// SAME range for the tunnel's "no-bypass" guard), except each /16's
/// network/broadcast addresses (`.0.0` and `.255.255`), which here are not usable
/// workload IPs.
fn is_ingress_ip(ip: &str) -> bool {
    let o: Vec<&str> = ip.split('.').collect();
    if o.len() != 4 {
        return false;
    }
    let n: Vec<u8> = match o
        .iter()
        .map(|x| x.parse::<u8>())
        .collect::<std::result::Result<_, _>>()
    {
        Ok(v) => v,
        Err(_) => return false,
    };
    let addr = std::net::Ipv4Addr::new(n[0], n[1], n[2], n[3]);
    delonix_compute::workload_net::is_workload_ipv4(addr)
        && (n[2], n[3]) != (0, 0)
        && (n[2], n[3]) != (255, 255)
}

/// `true` if `ip` is a workload address the holder may put under the firewall and the
/// namespace sets: the ingress space ([`is_ingress_ip`]) OR a usable host of a network
/// declared with its own CIDR.
///
/// **Networks created with `--subnet` / `kind: Network` `cidr:` (any RFC 1918 range)
/// were outside every isolation mechanism.** The holder guarded `firewall`,
/// `ns_set_join` and `fwstats` with [`is_ingress_ip`] alone, so a container on
/// `172.20.0.0/24` got no chain (the firewall was refused) and never joined
/// `@dlxall` (the join returned early in silence) — its own ingress rules did not
/// exist, and every other namespace's `@dlxall ... drop` did not recognise it as a
/// container (NaaS audit P0-5).
///
/// Still anti-injection, because the text is interpolated into nft: only the
/// canonical dotted form of an IPv4 address is accepted (so `010.0.0.1` or anything
/// with extra characters is refused before the containment check), and only inside a
/// network this node actually declared, never its network or broadcast address.
fn is_sdn_workload_ip(ip: &str) -> bool {
    is_ingress_ip(ip) || ip_in_declared_network(ip, &network_list())
}

/// The pure half of [`is_sdn_workload_ip`]: is `ip` a usable host of one of `defs`?
fn ip_in_declared_network(ip: &str, defs: &[NetDef]) -> bool {
    let Ok(parsed) = ip.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    if parsed.to_string() != ip {
        return false;
    }
    let addr = u32::from(parsed);
    defs.iter().any(|d| {
        crate::Cidr::parse(&d.prefix)
            .is_some_and(|c| c.contains(addr) && addr != c.base && addr != c.last())
    })
}

/// Name of the bridge-side `veth` for a netns (deterministic, <= 15 chars).
fn vh_name(netns: &str) -> String {
    format!("vh{:08x}", crate::fnv32(netns))
}

/// Name of the host-side `veth` of an ADDITIONAL network (multi-homing): distinct per
/// (netns, interface) so as not to collide with the primary nor between extra networks.
fn vh_name_extra(netns: &str, ifname: &str) -> String {
    format!("vx{:08x}", crate::fnv32(&format!("{netns}/{ifname}")))
}

// ---- PARAMETERIZABLE ingress firewall (the ONLY place — user's principle) ----

/// Name of the per-container firewall chain in `dlxing` (derived from the IP).
fn fw_chain_name(ip: &str) -> String {
    format!("fw{:08x}", crate::fnv32(ip))
}

/// Generates the BODY of a container's firewall chain (L4 rules + default policy),
/// in the infra netns. PURE — same semantics as the root model (`apply_container_firewall`),
/// but applied at the ingress. `in` = traffic TO the container (daddr==ip); `out` = FROM it
/// (saddr==ip); `src` matches the other end (peer). Testable without a kernel.
/// nft map that dispatches a packet straight to its container's chain, keyed by
/// address. Replaces the two `ip {daddr,saddr} <ip> jump fw…` rules PER CONTAINER
/// that used to pile up in a base chain: with 50 containers every packet walked
/// ~100 rules before reaching its own. A verdict map is one hashed lookup,
/// independent of how many containers exist.
pub const FWMAP: &str = "fwmap";

/// The IPv6 twin of [`FWMAP`] — ADR-0082 phase 3. Declared `type ipv6_addr : verdict`
/// in the dual-family table and left EMPTY: no container has a governed v6 address
/// yet, so its dispatch ([`fw_dispatch_chains_v6`]) is inert until phase 4 fills it.
pub const FWMAP6: &str = "fwmap6";

/// Every delonix bridge (`delonix0` and each `dlxn*`), as an nft set.
///
/// The pair `DLXBR_SET`/`NETPAIR_MAP` replaces what used to be a MESH: one
/// `iifname "<a>" oifname "<b>" drop` per ORDERED PAIR of bridges, re-emitted
/// against every existing network each time a new one was created. Measured on a
/// live host before the change: **8 bridges, 73 rules**, all of them walked
/// linearly for every forwarded packet.
///
/// Now isolation is TWO rules regardless of how many networks exist — the same
/// move `FWMAP` already made for the per-container dispatch, for the same reason
/// and with the same shape.
pub const DLXBR_SET: &str = "dlxbr";

/// Ordered interface pairs that are EXEMPT from the isolation drop.
///
/// Today it holds only `<bridge> . <bridge> : accept` — a network talking to
/// itself, which is what the old mesh expressed with one `accept` rule per
/// bridge. It is also, deliberately, exactly where a declared route between two
/// networks lands (ADR-0013 tier B): opening a path is adding one element here,
/// not building a dataplane. The spike that proved that is in the ADR.
pub const NETPAIR_MAP: &str = "netpair";

/// The nft ELEMENTS that put `bridge` under the isolation model, as
/// `(set-or-map, element)` pairs.
///
/// Pure on purpose — the mesh it replaces was emitted by a loop of `run_ok`
/// calls buried in `network_create_with`, which meant the one part worth
/// checking (does a new network end up isolated from the others?) could only be
/// verified by bringing up a holder. This can be asserted in a unit test.
///
/// Two elements per bridge, and nothing per PAIR: that is the whole point.
/// Adds or removes ONE exemption for the ordered pair `(a, b)`.
///
/// Direction is the point: `from: web, to: db` opens web→db and NOT db→web, the
/// same asymmetry `kind: Dependency` already gives between containers. The
/// return traffic flows because `fwdeny` accepts `established,related` before
/// consulting the map — it has to be stated there and not left to the `forward`
/// chain, which runs at priority 0, AFTER this one at -10. That is the exact
/// trap the v0.37.1 `policy deny` fix already paid for once.
fn do_netroute(op: &str, a: &str, b: &str) -> Result<()> {
    for name in [a, b] {
        // These reach nft as an element; a name that is not a bridge we made is
        // refused rather than interpolated.
        if !(name == INFRA_BRIDGE || name.starts_with("dlxn"))
            || !name.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Err(Error::Command {
                context: "netroute",
                message: format!("not a delonix bridge: {name}"),
            });
        }
    }
    if a == b {
        // The self-pair is what `isolation_elements` installs to keep intra-network
        // traffic open; a route onto itself would either be a no-op or, on removal,
        // silently cut a network off from itself.
        return Err(Error::Command {
            context: "netroute",
            message: "a route from a network to itself is not a route".to_string(),
        });
    }
    let verb = match op {
        "add" => "add",
        "del" => "delete",
        other => {
            return Err(Error::Command {
                context: "netroute",
                message: format!("unknown netroute op: {other}"),
            })
        }
    };
    let element = format!("{{ \"{a}\" . \"{b}\" : accept }}");
    // NOT `run_ok`, which discards the outcome, and NOT `capture`, which is
    // lenient by design (it answers `Ok` even when the command failed — noted in
    // AGENTS.md, and it has already fooled a probe in this repo). A route that
    // reports success without being installed is precisely the class of lie this
    // engine keeps removing.
    let out = std::process::Command::new("nft")
        .args([
            verb,
            "element",
            INGRESS_FAMILY,
            INGRESS_TABLE,
            NETPAIR_MAP,
            &element,
        ])
        .output()
        .map_err(|e| Error::Command {
            context: "netroute",
            message: format!("nft: {e}"),
        })?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() || netroute_delete_already_absent(verb, &stderr) {
        Ok(())
    } else {
        Err(Error::Command {
            context: "netroute",
            message: format!("nft {verb} element {a} -> {b}: {}", stderr.trim()),
        })
    }
}

/// Closing a path that is already closed is success, not an error. The map lives
/// in the holder's EPHEMERAL netns: when the last container goes the netns dies
/// and the element with it, so a `stack destroy` that removes containers first
/// finds nothing left to delete. nft answers that with ENOENT.
fn netroute_delete_already_absent(verb: &str, stderr: &str) -> bool {
    verb == "delete" && stderr.contains("No such file or directory")
}

/// What the route plan needs to know about the node, read ONCE per pass: the
/// live route pairs and the networks with their bridge and gateway.
fn workload_route_inputs() -> (Vec<(String, String)>, Vec<crate::route_plan::Net>) {
    let listing = crate::capture(
        "nft",
        &["list", "map", INGRESS_FAMILY, INGRESS_TABLE, NETPAIR_MAP],
    )
    .unwrap_or_default();
    let nets = network_list()
        .into_iter()
        .filter_map(|d| {
            let cidr = crate::Cidr::parse(&d.prefix)?;
            // The address the BRIDGE answers on — what `ensure_net_bridge` gave
            // it — and not a declared gateway: the holder is the router between
            // two networks, an appliance behind a declared gateway is not.
            let gateway = cidr.gateway()?;
            Some(crate::route_plan::Net {
                bridge: d.bridge,
                cidr,
                gateway,
            })
        })
        .collect();
    (parse_netpair_elements(&listing), nets)
}

/// Makes ONE workload's routing table agree with the declared network routes
/// (`route_plan`): installs what a multi-homed workload needs to use them, and
/// removes what this engine installed for a route that has since closed.
///
/// Only the routes carrying [`crate::route_plan::WORKLOAD_ROUTE_PROTO`] are
/// touched, so the default route, the connected ones and anything the workload
/// set for itself are never this function's to change.
///
/// Best-effort and SAID: a workload whose table cannot be updated does not fail
/// the route (the pair is installed, and every other workload uses it), but it
/// is logged with the workload and the destination, because «the route is
/// there and this one container cannot use it» is otherwise invisible.
fn sync_workload_routes(netns: &str, pairs: &[(String, String)], nets: &[crate::route_plan::Net]) {
    use crate::route_plan::{self, WORKLOAD_ROUTE_PROTO};
    // The ADDRESS family read (which interfaces the workload has) and the DEFAULT
    // route read stay on the `ip` CLI. KRN-0001 fatia 5 migrates the part that
    // was text-parsing + per-route shelling-out: the ROUTE family's
    // query→diff→mutate of OUR proto-<id> routes, now typed netlink
    // (RTM_GETROUTE/NEWROUTE/DELROUTE) run INSIDE the workload's netns.
    let in_ns = |args: &[&str]| {
        let mut argv = vec!["netns", "exec", netns];
        argv.extend_from_slice(args);
        crate::capture("ip", &argv).unwrap_or_default()
    };
    let ifaces = route_plan::parse_ifaces(&in_ns(&["ip", "-o", "-4", "addr", "show"]));
    let netns_path = crate::cni::named_netns_path(netns);
    // Our routes are marked with a private routing protocol; `WORKLOAD_ROUTE_PROTO`
    // is always a valid u8 ("118") — the 0 fallback would be RTPROT_UNSPEC and is
    // unreachable, kept only so the parse has no `unwrap`.
    let proto: u8 = WORKLOAD_ROUTE_PROTO.parse().unwrap_or(0);
    // The current proto-<id> routes, read over netlink instead of
    // `ip route show proto <id>`. A read error is logged and treated as "nothing
    // of ours in the table" — the same best-effort default the CLI
    // `unwrap_or_default` gave, so one unreadable workload never fails the route.
    let current = crate::netlink::route_list_proto(&netns_path, proto).unwrap_or_else(|e| {
        tracing::warn!(netns, error = %e, "could not read workload routes over netlink");
        Vec::new()
    });
    // One interface and nothing of ours in the table: the common case, and
    // nothing to compute.
    if ifaces.len() < 2 && current.is_empty() {
        return;
    }
    let default_dev = route_plan::parse_default_dev(&in_ns(&["ip", "route", "show", "default"]));
    let wanted = route_plan::plan(&ifaces, default_dev.as_deref(), pairs, nets);
    for gone in routes_to_remove(&current, &wanted) {
        if crate::netlink::route_del_proto(&netns_path, gone, proto).is_err() {
            let dest = gone.to_string_cidr();
            tracing::warn!(netns, dest, "could not remove a workload route");
        }
    }
    for r in &wanted {
        if let Err(e) = crate::netlink::route_replace(&netns_path, r.dest, &r.via, &r.dev, proto) {
            let dest = r.dest.to_string_cidr();
            tracing::warn!(netns, dest, dev = r.dev, error = %e, "could not install a workload route: this workload cannot use the network route");
        }
    }
}

/// The routes to REMOVE from a workload's table: the ones this engine currently
/// has installed (`current`, the proto-<id> destinations read from the table)
/// that the desired plan (`wanted`) no longer calls for. Pure on purpose — the
/// idempotent diff is asserted in a unit test instead of only observed live.
fn routes_to_remove(
    current: &[crate::Cidr],
    wanted: &[crate::route_plan::WorkloadRoute],
) -> Vec<crate::Cidr> {
    current
        .iter()
        .filter(|c| !wanted.iter().any(|w| w.dest == **c))
        .copied()
        .collect()
}

#[cfg(test)]
mod tests_workload_route_diff {
    use super::routes_to_remove;
    use crate::route_plan::WorkloadRoute;
    use crate::Cidr;

    fn cidr(s: &str) -> Cidr {
        Cidr::parse(s).unwrap()
    }

    fn want(dest: &str) -> WorkloadRoute {
        WorkloadRoute {
            dest: cidr(dest),
            via: "10.81.0.1".into(),
            dev: "eth1".into(),
        }
    }

    /// KRN-0001 fatia 5: the diff that drives the typed RTM_DELROUTE. A route
    /// still wanted is kept; a route no longer in the plan is removed; and a plan
    /// unchanged against the table removes nothing — the idempotency `ip route
    /// replace` gave, now asserted without the kernel.
    #[test]
    fn removes_only_what_the_plan_dropped() {
        let current = [cidr("10.82.0.0/16"), cidr("10.83.0.0/16")];
        // 10.82 still wanted, 10.83 dropped → only 10.83 is removed.
        let wanted = [want("10.82.0.0/16")];
        assert_eq!(
            routes_to_remove(&current, &wanted),
            vec![cidr("10.83.0.0/16")]
        );

        // Table already matches the plan → nothing to remove (idempotent pass).
        assert!(
            routes_to_remove(&current, &[want("10.82.0.0/16"), want("10.83.0.0/16")]).is_empty()
        );

        // Empty table → nothing to remove regardless of the plan.
        assert!(routes_to_remove(&[], &wanted).is_empty());

        // Plan emptied (every route closed) → the whole table is removed.
        assert_eq!(routes_to_remove(&current, &[]), current.to_vec());
    }
}

/// [`sync_workload_routes`] for the workload whose netns is `netns` — after an
/// additional network is attached to it or detached from it.
fn sync_workload_routes_of(netns: &str) {
    let netns = sanitize(netns);
    let (pairs, nets) = workload_route_inputs();
    sync_workload_routes(&netns, &pairs, &nets);
}

/// [`sync_workload_routes`] for every workload of the node — after a network
/// route is opened or closed. The inputs are read once; a node with no
/// multi-homed workload pays one `ip addr` per workload and nothing else.
fn sync_all_workload_routes() {
    let (pairs, nets) = workload_route_inputs();
    let listed = crate::capture("ip", &["netns", "list"]).unwrap_or_default();
    for line in listed.lines() {
        // `ip netns list` prints `<name>` or `<name> (id: N)`.
        let Some(ns) = line.split_whitespace().next().filter(|s| !s.is_empty()) else {
            continue;
        };
        sync_workload_routes(&sanitize(ns), &pairs, &nets);
    }
}

pub(crate) fn isolation_elements(bridge: &str) -> Vec<(&'static str, String)> {
    vec![
        (DLXBR_SET, format!("{{ \"{bridge}\" }}")),
        (
            NETPAIR_MAP,
            format!("{{ \"{bridge}\" . \"{bridge}\" : accept }}"),
        ),
    ]
}

/// Head of a container's firewall chain, emitted ONCE per chain (not per IP,
/// unlike [`fw_chain_body`] — conntrack state is a property of the flow, not of
/// which address it entered by).
///
/// This is the standard stateful-firewall shape, and it is what makes a default
/// policy USABLE. Without it, `policy_in: deny` emitted a bare `ip daddr <ip>
/// drop` in a chain hooked at forward priority -10 — BEFORE the `forward`
/// chain's own `ct state established,related accept` at priority 0. So the
/// container's own outbound traffic died on the REPLY: `ingress policy deny`
/// killed DNS and every outbound connection, and the symmetric `egress policy
/// deny` dropped the SYN-ACK of an inbound connection, making a published
/// service unreachable. Both reproduced live before this fix. Between them they
/// made "default-deny, then allow exactly what is needed" — the whole point of
/// the subsystem — impossible to express.
///
/// Consequence worth knowing: an explicit `deny` no longer tears down a flow
/// that is ALREADY established, it only stops new ones. That is what iptables/
/// nftables/Kubernetes NetworkPolicy all do, and it is why `conntrack -D` exists
/// (the CLI already ships conntrack for exactly this kind of cleanup).
pub fn fw_chain_prologue(fw: &delonix_model::records::ContainerFw) -> String {
    if !fw.enabled {
        return String::new();
    }
    "\t\tct state invalid counter drop\n\
     \t\tct state established,related counter accept\n"
        .to_string()
}

/// Everything in a rule's nft line AFTER the `ip {daddr,saddr} <own-ip>` anchor —
/// the peer match, the L4 match, the counter and the verdict. `None` for a rule whose
/// fields are not safe to interpolate.
///
/// Shared on purpose between the GENERATOR ([`fw_chain_body`]) and the counter READER
/// (`ingress ls`): the tail is identical on every address a multi-homed container
/// holds, which is exactly what makes it usable as the key to sum a rule's counters
/// back across networks. If the two had separate copies of this formatting, the
/// reader would silently stop matching the day the generator changed a space.
pub fn fw_rule_tail(r: &delonix_model::records::FwRule) -> Option<String> {
    // Defense against nft injection: refuses rules with unsafe fields
    // (src/proto/port are interpolated into the ruleset fed to `nft -f`).
    if !r.nft_safe() {
        return None;
    }
    let peer_dir = if r.dir == "out" { "daddr" } else { "saddr" };
    let mut tail = String::new();
    if !r.src.is_empty() && r.src != "0.0.0.0/0" && r.src != "*" {
        // `/32` is dropped: the kernel renders a single-host prefix as a bare address,
        // so emitting it would make the generated text and the LISTED text differ — and
        // the listed text is what the counter lookup matches on. Caught live: an
        // `--from 172.16.31.103/32` rule with real traffic on it (`packets 1 bytes 44`
        // in the chain) showed `-` in `ingress ls`. Same rule either way for nft.
        let src = r.src.strip_suffix("/32").unwrap_or(&r.src);
        tail.push_str(&format!("ip {peer_dir} {src} "));
    }
    // The PORT has to survive `proto: any` (`allow <c> 8080`, the shape the CLI
    // produces when the user writes a bare port). Emitting the port only inside the
    // `proto != any` branch silently WIDENED the rule to the whole container: an
    // `allow <c> 9999` under `policy deny` opened every port, and a `deny <c> 9999`
    // dropped every port — the opposite of what the command says, in the one place
    // where being wrong is a security hole. nft can't put a `dport` on a rule with
    // no L4 proto selected, so `any` + port becomes `meta l4proto { tcp, udp } th
    // dport <port>` (`th` = transport header, valid for both, ranges included).
    let has_port = !r.port.is_empty() && r.port != "*";
    if r.proto == "icmp" {
        // ICMP matches on its own protocol keyword (never a dport — ICMP has no
        // transport ports), with an optional specific type. Same text the IR
        // lowering (`policy_nft::chain_body`) renders, so the counter reader
        // matches it back.
        tail.push_str("meta l4proto icmp ");
        if !r.icmp_type.is_empty() {
            tail.push_str(&format!("icmp type {} ", r.icmp_type));
        }
    } else if !r.proto.is_empty() && r.proto != "any" {
        tail.push_str(&r.proto);
        if has_port {
            tail.push_str(&format!(" dport {}", r.port));
        }
        tail.push(' ');
    } else if has_port {
        tail.push_str(&format!("meta l4proto {{ tcp, udp }} th dport {} ", r.port));
    }
    // `counter` on EVERY rule: without it there is no way to answer "did this rule
    // ever match?" — the question a firewall exists to answer. Read back by
    // `ingress/egress ls` (PACKETS/BYTES columns). Cost is one counter per rule, the
    // same thing iptables has always done unconditionally.
    tail.push_str(if r.action == "allow" {
        "counter accept"
    } else {
        "counter drop"
    });
    Some(tail)
}

/// Rule lines of an `nft list chain` listing, as `(text with the counter VALUES
/// removed, packets, bytes)`. The kernel renders a counter as `counter packets N
/// bytes M`, so stripping the two numbers turns the listed line back into the exact
/// text [`fw_rule_tail`] produces — which is what lets a rule find its own counters
/// without depending on rule ORDER (fragile: the body repeats per address, with the
/// namespace and policy lines interleaved between repetitions).
pub fn parse_fw_counters(listing: &str) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    for line in listing.lines() {
        let line = line.trim();
        let Some((before, after)) = line.split_once("counter packets ") else {
            continue;
        };
        let mut it = after.split_whitespace();
        let Some(packets) = it.next().and_then(|p| p.parse::<u64>().ok()) else {
            continue;
        };
        if it.next() != Some("bytes") {
            continue;
        }
        let Some(bytes) = it.next().and_then(|b| b.parse::<u64>().ok()) else {
            continue;
        };
        let rest: Vec<&str> = it.collect();
        out.push((
            format!("{before}counter {}", rest.join(" "))
                .trim()
                .to_string(),
            packets,
            bytes,
        ));
    }
    out
}

/// Refuses a firewall the dataplane could not enforce EXACTLY as written — the whole
/// spec, before any of it reaches nft.
///
/// **This used to be a silent skip inside [`fw_chain_body`].** A rule whose fields
/// were not `nft_safe` was dropped from the chain and the rest applied, which is
/// fail-OPEN for the one kind of rule that matters: a `deny` that disappears lets its
/// traffic fall through to the default policy, and the default is usually `allow`.
/// The operator saw success and the rule they wrote was not there (NaaS audit P0-2).
///
/// The same reasoning covers the fields the generator reads with an `if`: a `dir` that
/// is not `out` used to be read as `in` (so a mistyped egress deny became an ingress
/// deny, and the egress stayed open), and a policy that is not `deny` used to be read
/// as `allow`. Only the values the model documents are accepted. `action` was already
/// fail-closed (anything but `allow` became a drop) and is held to the same two values
/// so a typo is reported instead of silently dropping.
///
/// Called on BOTH sides: the holder (authoritative — it is the last thing before
/// `nft -f`, and keeps the previous ruleset in place on a refusal) and
/// [`apply_firewall_all`] on the host, so an older holder that still skips gets the
/// refusal from the CLI instead.
pub fn validate_container_fw(fw: &delonix_model::records::ContainerFw) -> Result<()> {
    let refuse = |what: String| {
        Err(Error::FirewallJsonInvalid(format!(
            "firewall refused, nothing was applied (the previous rules stay in force): {what}"
        )))
    };
    for (field, value) in [("policyIn", &fw.policy_in), ("policyOut", &fw.policy_out)] {
        if !matches!(value.as_str(), "" | "allow" | "deny") {
            return refuse(format!("{field} {value:?} is neither `allow` nor `deny`"));
        }
    }
    for (i, r) in fw.rules.iter().enumerate() {
        let n = i + 1;
        if !matches!(r.dir.as_str(), "in" | "out") {
            return refuse(format!(
                "rule #{n}: direction {:?} is neither `in` nor `out`",
                r.dir
            ));
        }
        if !matches!(r.action.as_str(), "allow" | "deny") {
            return refuse(format!(
                "rule #{n}: action {:?} is neither `allow` nor `deny`",
                r.action
            ));
        }
        if fw_rule_tail(r).is_none() {
            return refuse(format!(
                "rule #{n}: proto {:?} / port {:?} / peer {:?} is not a valid tcp|udp|any, \
                 port or range, and IPv4 address/CIDR",
                r.proto, r.port, r.src
            ));
        }
    }
    // The same total translation the chain is built from: what the checks above let
    // through and the IR or its nft lowering cannot hold is refused here too, so the
    // host side refuses it before an older holder is asked (ADR-0059 F3b). Rendering
    // the v4 body is enough — the policy is family-agnostic, so if it lowers for v4 it
    // lowers for v6; the family only picks the L3 keyword and set names.
    fw_chain_body(Family::V4, "10.200.0.1", fw).map(|_| ())
}

/// The rule lines of one address's part of a workload chain: the record parsed
/// into the policy IR (a TOTAL parse — one rule it cannot hold refuses the set),
/// then lowered to nft by [`crate::policy_nft::chain_body`] (ADR-0059 F3b).
///
/// The lines are the ones this function has always emitted, pinned in
/// `policy_nft`'s tests (inbound and outbound rules are no longer interleaved in
/// record order; the order within each direction, the one that decides, is kept):
/// the user rules first (first match is
/// terminal, which is how a `kind: Dependency` admits one peer of another
/// namespace), then the namespace isolation GUARDRAIL that no rule removes (NaaS
/// S1, C1), then each direction's default. A disabled record is the empty chain.
///
/// `namespace_isolation_key`, not the raw namespace, names the set: it is what the
/// attach side (`attach_container`/`attach_extra_container`/`vmtap_line`) joins, and
/// an empty namespace is `default` on both sides. It used to hash `""` here — a set
/// nobody joins — for the one record shape (`namespace: ""`, never what serde
/// produces) where the two disagreed.
pub fn fw_chain_body(
    fam: Family,
    ip: &str,
    fw: &delonix_model::records::ContainerFw,
) -> Result<String> {
    let refuse = |why: String| {
        Error::FirewallJsonInvalid(format!(
            "firewall refused, nothing was applied (the previous rules stay in force): {why}"
        ))
    };
    let policy =
        delonix_networking::policy::from_container_fw(fw).map_err(|e| refuse(e.to_string()))?;
    // ADR-0082 phase 4: the SAME policy is rendered for whichever family the address
    // `ip` belongs to. The namespace-isolation set the guard references is the
    // family's own (`dlxns…` for v4, `dlxns6…` for v6), matching what `ns_set_join`
    // populates — a v6 guard that pointed at a v4 set would reference an `ipv4_addr`
    // set that can hold no v6 address.
    crate::policy_nft::chain_body(fam, ip, &policy, &|ns| ns_set_name(fam, ns))
        .map_err(|why| refuse(format!("{why} has no nft form in the holder chain")))
}

/// The namespace-isolation set name for `ns` in `fam`: `dlxns<hash>` for v4,
/// `dlxns6<hash>` for v6 — the same `namespace_isolation_key` feeds both, so the two
/// families partition one namespace into two sets of the right element type.
fn ns_set_name(fam: Family, ns: &str) -> String {
    let key = namespace_isolation_key(ns);
    match fam {
        Family::V4 => dlxns_set(&key),
        Family::V6 => dlxns6_set(&key),
    }
}

/// nft set with ALL the SDN container IPs (so namespace isolation
/// only affects container↔container traffic, not gateway/DNS/internet).
pub const DLXALL_SET: &str = "dlxall";

/// The IPv6 twin of [`DLXALL_SET`] — ADR-0082 phase 3. Declared `type ipv6_addr` in
/// the dual-family table and left EMPTY until phase 4 populates v6 namespace
/// isolation; it governs nothing while v6 forwarding is refused.
pub const DLXALL6_SET: &str = "dlxall6";

/// Name (short, ≤ nft's limit) of the IP set of a logical namespace.
pub fn dlxns_set(ns: &str) -> String {
    format!("dlxns{:08x}", crate::fnv32(ns))
}

/// The IPv6 twin of [`dlxns_set`] — the `ipv6_addr` set of a namespace (ADR-0082
/// phase 4). Distinct name (`dlxns6<hash>`, 14 chars, within nft's limit) so the two
/// families never share a set: an `ipv4_addr` set cannot hold a ULA.
pub fn dlxns6_set(ns: &str) -> String {
    format!("dlxns6{:08x}", crate::fnv32(ns))
}

/// One map out of `nft list maps`, which prints every map of the table. Empty when
/// it is not there. PURE.
fn map_section<'a>(maps: &'a str, name: &str) -> &'a str {
    let Some(start) = maps.find(&format!("map {name} {{")) else {
        return "";
    };
    let section = &maps[start..];
    let end = section.find("\n\tmap ").unwrap_or(section.len());
    &section[..end]
}

/// Parses `nft list map inet dlxing fwmap` into `(address, chain)` pairs. Text and
/// not `-j`: the JSON shape of a verdict map is markedly more code to walk, for a
/// listing whose text form is two tokens around a `:`. Pure and tested.
///
/// The `elements = { … }` block wraps over several lines and the last entry has no
/// trailing comma, so splitting on `,` alone loses entries — parse per `jump`.
pub fn parse_fwmap_elements(listing: &str) -> Vec<(String, String)> {
    let Some(rest) = listing.split_once("elements = {").map(|(_, r)| r) else {
        return Vec::new();
    };
    let body = rest.split_once('}').map(|(b, _)| b).unwrap_or(rest);
    body.split(',')
        .filter_map(|entry| {
            // The LAST `:` — the one before the verdict. An IPv6 key has `:`s of
            // its own, and splitting on the first read `fd00` as the address: the
            // `@fwmap6` element was never matched, `do_unfirewall` never deleted
            // it, the `delete chain` that followed failed (EBUSY, still
            // referenced) and, the script being atomic, NOTHING was removed —
            // a cleared deny stayed on the wire (#1030).
            let (addr, verdict) = entry.rsplit_once(':')?;
            let chain = verdict.trim().strip_prefix("jump ")?.trim();
            let addr = addr.trim();
            (!addr.is_empty() && !chain.is_empty()).then(|| (addr.to_string(), chain.to_string()))
        })
        .collect()
}

/// Parses `nft list map inet dlxing netpair` into the ORDERED interface pairs that
/// are exempt from the isolation drop.
///
/// **Drops the self-pairs.** `isolation_elements` installs `<b> . <b> : accept`
/// for every network, so a listing of a node with three networks and no routes
/// still has three elements. Counting those as routes would report every network
/// as having a path to itself — which `do_netroute` refuses to even create, for
/// the same reason.
///
/// Text and not `-j`, and per-element rather than a plain split on `,`: the same
/// two decisions (and the same trailing-comma trap) as `parse_fwmap_elements`
/// right above. Pure and tested.
pub fn parse_netpair_elements(listing: &str) -> Vec<(String, String)> {
    let Some(rest) = listing.split_once("elements = {").map(|(_, r)| r) else {
        return Vec::new();
    };
    let body = rest.split_once('}').map(|(b, _)| b).unwrap_or(rest);
    body.split(',')
        .filter_map(|entry| {
            let (key, _verdict) = entry.split_once(':')?;
            let (a, b) = key.split_once(" . ")?;
            let a = a.trim().trim_matches('"').to_string();
            // With per-element counters the second half is
            // `"<b>" counter packets N bytes M` — the name is the first token,
            // and everything after it is the counter.
            let b = b.split_whitespace().next().unwrap_or("");
            let b = b.trim_matches('"').to_string();
            (!a.is_empty() && !b.is_empty() && a != b).then_some((a, b))
        })
        .collect()
}

/// A pair's traffic counter, as the kernel reports it.
///
/// **"Did this route pass any traffic?" had no answer at all** — the ADR that
/// introduced the exemptions said so, and it is the one question a route exists
/// to be asked. Every other rule this engine emits carries a `counter`; the
/// verdict map's elements did not, which is also why the ADR's own spike had to
/// prove a blocked pair by comparing two destinations instead of reading a
/// number.
pub fn parse_netpair_counters(listing: &str) -> Vec<((String, String), (u64, u64))> {
    let Some(rest) = listing.split_once("elements = {").map(|(_, r)| r) else {
        return Vec::new();
    };
    let body = rest.split_once('}').map(|(b, _)| b).unwrap_or(rest);
    body.split(',')
        .filter_map(|entry| {
            let (key, _verdict) = entry.split_once(':')?;
            let (a, rhs) = key.split_once(" . ")?;
            let a = a.trim().trim_matches('"').to_string();
            let mut toks = rhs.split_whitespace();
            let b = toks.next()?.trim_matches('"').to_string();
            if a.is_empty() || b.is_empty() || a == b {
                return None;
            }
            // `counter packets N bytes M`, when the map carries counters.
            let rest: Vec<&str> = toks.collect();
            let num = |k: &str| -> u64 {
                rest.iter()
                    .position(|t| *t == k)
                    .and_then(|i| rest.get(i + 1))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
            };
            Some(((a, b), (num("packets"), num("bytes"))))
        })
        .collect()
}

/// The routes the dataplane is ACTUALLY serving right now, as network names.
///
/// This is the LIVE view, for `stack ls` and `network route ls` — deliberately
/// NOT what the reconciler plans against (see [`RouteDef`] for why a plan reading
/// an ephemeral map would report drift forever on an idle node).
///
/// An `Err` here means "could not ask", never "there are none": a holder that is
/// down, or an older one that does not know the verb, must not read as an empty
/// dataplane.
pub fn network_routes_live() -> Result<Vec<(String, String)>> {
    let body = control_query("netroute-show")?;
    let listing = hex_decode(body.trim())
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(|| Error::Command {
            context: "netroute",
            message: "could not decode the holder's reply".to_string(),
        })?;
    // The map is keyed by BRIDGE; the caller thinks in network names.
    let by_bridge: std::collections::HashMap<String, String> = network_list()
        .into_iter()
        .map(|d| (d.bridge, d.name))
        .collect();
    let name_of = |b: &str| by_bridge.get(b).cloned().unwrap_or_else(|| b.to_string());
    Ok(parse_netpair_elements(&listing)
        .into_iter()
        .map(|(a, b)| (name_of(&a), name_of(&b)))
        .collect())
}

/// The live routes WITH their traffic counters — `(from, to, packets, bytes)`.
///
/// Same read as [`network_routes_live`], and the reason for a second function
/// rather than a wider return type is that the callers differ: one asks «is this
/// path open», the other «did anything ever use it».
pub fn network_routes_live_counted() -> Result<Vec<(String, String, u64, u64)>> {
    let body = control_query("netroute-show")?;
    let listing = hex_decode(body.trim())
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(|| Error::Command {
            context: "netroute",
            message: "could not decode the holder's reply".to_string(),
        })?;
    let by_bridge: std::collections::HashMap<String, String> = network_list()
        .into_iter()
        .map(|d| (d.bridge, d.name))
        .collect();
    let name_of = |b: &str| by_bridge.get(b).cloned().unwrap_or_else(|| b.to_string());
    Ok(parse_netpair_counters(&listing)
        .into_iter()
        .map(|((a, b), (p, by))| (name_of(&a), name_of(&b), p, by))
        .collect())
}

/// Applies a container's firewall in `dlxing` (runs in the holder): ensures the chain
/// `fw<hash>`, points every one of the container's addresses at it through the `fwmap`
/// verdict map, and rebuilds the body. `hex` is the `ContainerFw` JSON in hexadecimal
/// (the control channel is line-based).
///
/// **ONE nft transaction.** This used to be a sequence of separate `nft` invocations —
/// `add chain`, a `list`, one `delete rule` per stale jump, one `add rule` per jump, and
/// only then the flush+body as its own script. Each is a separate kernel transaction, so
/// between deleting the old jumps and adding the new ones the container was, briefly,
/// governed by NOTHING. Any `ingress deny`/`--net-connect` opened that window. A single
/// `nft -f` script is applied atomically by the kernel: the ruleset goes from fully-old
/// to fully-new with no observable state in between, and a syntax error anywhere leaves
/// the previous ruleset untouched instead of half-applied.
///
/// `ips` is EVERY IP the container holds — the primary first, then one per additional
/// network (multi-homing). It used to be a single IP, which meant a container connected
/// to a second network was reachable on that second IP with NO firewall at all: an
/// `ingress policy deny` blocked the primary and the container answered fine on the
/// extra (reproduced live). Every emitted rule is anchored to a specific IP
/// (`ip daddr <ip>` / `ip saddr <ip>`), so concatenating one body per IP is
/// correct under the chain's first-match-terminal semantics — a packet for IP-B
/// simply matches none of IP-A's lines.
fn do_firewall(ips: &str, hex: &str) -> Result<()> {
    let ips: Vec<&str> = ips.split(',').filter(|s| !s.is_empty()).collect();
    let bytes = hex_decode(hex).ok_or_else(|| Error::InvalidHex("invalid hex".into()))?;
    let fw: delonix_model::records::ContainerFw = serde_json::from_slice(&bytes)
        .map_err(|e| Error::FirewallJsonInvalid(format!("firewall JSON: {e}")))?;
    // Reading is outside the transaction, which is harmless: a stale read can only
    // leave an entry that the next apply removes (see `firewall_script`).
    let listing = crate::capture(
        "nft",
        &["list", "map", INGRESS_FAMILY, INGRESS_TABLE, FWMAP],
    )
    .unwrap_or_default();
    // The v6 dispatch map, read the same way — only consulted when v6 is on, but
    // reading it unconditionally keeps the call site simple and costs one listing.
    let listing6 = crate::capture(
        "nft",
        &["list", "map", INGRESS_FAMILY, INGRESS_TABLE, FWMAP6],
    )
    .unwrap_or_default();
    // The declared networks: needed for an address outside the ingress space, and
    // for every address when v6 is on — which network holds a shared IPv6 group
    // (`v6_allowed_in`) is decided from the whole list.
    let defs = if ips.iter().all(|ip| is_ingress_ip(ip)) && !ipv6_enabled() {
        Vec::new()
    } else {
        network_list()
    };
    // The IPv6 each address was given at attach (ADR-0112 step 3) — read here,
    // so the script stays a pure function of what it is handed.
    let recorded6: std::collections::BTreeMap<String, String> = ips
        .iter()
        .filter_map(|ip| recorded_v6(ip).map(|v6| (ip.to_string(), v6)))
        .collect();
    apply_nft_stdin(&firewall_script(
        &ips, &fw, &listing, &listing6, &defs, &recorded6,
    )?)
}

/// The whole `nft -f` transaction [`do_firewall`] applies, or the refusal — PURE, so
/// what reaches the kernel (and what is refused before it) is testable without a
/// holder. `listing` is the current `@fwmap`; `defs` are the declared networks, the
/// only non-ingress addresses a chain may be keyed on ([`ip_in_declared_network`]).
///
/// Every refusal happens BEFORE a single line of script exists, so a refused spec
/// leaves the container's current chain and `@fwmap` entries exactly as they were.
fn firewall_script(
    ips: &[&str],
    fw: &delonix_model::records::ContainerFw,
    listing: &str,
    listing6: &str,
    defs: &[NetDef],
    recorded6: &std::collections::BTreeMap<String, String>,
) -> Result<String> {
    if ips.is_empty() {
        return Err(Error::FirewallNoIp("firewall: no IP given".into()));
    }
    for ip in ips {
        if !(is_ingress_ip(ip) || ip_in_declared_network(ip, defs)) {
            return Err(Error::IpOutsideIngressSpace(format!(
                "IP {ip} is neither in the ingress space (10.200-254.x) nor a host of a \
                 declared network"
            )));
        }
    }
    validate_container_fw(fw)?;
    // The chain is named after the PRIMARY IP so it stays stable as extra networks
    // come and go (`do_unfirewall` finds it by the same name).
    let chain = fw_chain_name(ips[0]);
    // Which map entries have to go before the new ones land. Two groups, and BOTH
    // are needed: (a) every address still pointing at THIS chain — a container that
    // left an additional network would otherwise keep an entry for the released
    // address, and IPAM hands that address to someone else later, silently giving the
    // next tenant this container's firewall; (b) any address we are about to claim
    // that is currently mapped elsewhere — `add element` on an existing key is an
    // error, which would abort the whole transaction and leave the container
    // unprotected.
    let mut stale: Vec<String> = parse_fwmap_elements(listing)
        .into_iter()
        .filter(|(addr, c)| c == &chain || ips.contains(&addr.as_str()))
        .map(|(addr, _)| addr)
        .collect();
    stale.sort();
    stale.dedup();

    // ADR-0082 phase 4: when v6 is on, the SAME chain also governs each IP's
    // deterministic ULA (`v6_of`), so one container is governed identically on v4 and
    // v6. The v6 lines match only v6 packets and the v4 lines only v4, so they share
    // one chain without interfering; `@fwmap6` dispatches the ULA to it exactly as
    // `@fwmap` dispatches the v4 address. With v6 off (`DELONIX_DISABLE_IPV6=1`) no v6
    // body is rendered and `@fwmap6` is left alone — the refusal drops v6 regardless.
    let v6_on = ipv6_enabled();
    let ulas: Vec<String> = if v6_on {
        // The recorded address when the attach recorded one (ADR-0112 step 3);
        // the derived ULA, under the step-1 rule, for an attach from before.
        ips.iter()
            .filter_map(|ip| {
                recorded6
                    .get(*ip)
                    .cloned()
                    .or_else(|| v6_allowed_in(ip, defs).then(|| v6_of(ip)).flatten())
            })
            .collect()
    } else {
        Vec::new()
    };
    // One body per IP: the rules, the namespace isolation and the default policy are
    // all anchored to a concrete address, so the container is governed identically on
    // every network it is attached to. The prologue (conntrack fast-path) is emitted
    // once for the whole chain — state belongs to the flow, not to an address.
    let mut body = fw_chain_prologue(fw);
    for ip in ips {
        body.push_str(&fw_chain_body(Family::V4, ip, fw)?);
    }
    for ula in &ulas {
        body.push_str(&fw_chain_body(Family::V6, ula, fw)?);
    }
    let mut script = String::new();
    // Idempotent re-declarations: they let a table created by an older holder grow
    // the map/chain instead of failing, and cost nothing when they already exist.
    script.push_str(&format!(
        "add map {INGRESS_FAMILY} {INGRESS_TABLE} {FWMAP} {{ type ipv4_addr : verdict; }}\n\
         add chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain}\n\
         flush chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain}\n"
    ));
    for addr in &stale {
        script.push_str(&format!(
            "delete element {INGRESS_FAMILY} {INGRESS_TABLE} {FWMAP} {{ {addr} }}\n"
        ));
    }
    for ip in ips {
        script.push_str(&format!(
            "add element {INGRESS_FAMILY} {INGRESS_TABLE} {FWMAP} {{ {ip} : jump {chain} }}\n"
        ));
    }
    if v6_on {
        // Same two stale groups as v4 (see above), over `@fwmap6`.
        let mut stale6: Vec<String> = parse_fwmap_elements(listing6)
            .into_iter()
            .filter(|(addr, c)| c == &chain || ulas.iter().any(|u| u == addr))
            .map(|(addr, _)| addr)
            .collect();
        stale6.sort();
        stale6.dedup();
        script.push_str(&format!(
            "add map {INGRESS_FAMILY} {INGRESS_TABLE} {FWMAP6} {{ type ipv6_addr : verdict; }}\n"
        ));
        for addr in &stale6 {
            script.push_str(&format!(
                "delete element {INGRESS_FAMILY} {INGRESS_TABLE} {FWMAP6} {{ {addr} }}\n"
            ));
        }
        for ula in &ulas {
            script.push_str(&format!(
                "add element {INGRESS_FAMILY} {INGRESS_TABLE} {FWMAP6} {{ {ula} : jump {chain} }}\n"
            ));
        }
    }
    script.push_str(&format!(
        "table {INGRESS_FAMILY} {INGRESS_TABLE} {{\n\tchain {chain} {{\n{body}\t}}\n}}\n"
    ));
    Ok(script)
}

/// Removes a container's firewall from `dlxing`: drops every `fwmap` entry pointing at
/// its chain, then the chain itself — one transaction, same reasoning as
/// [`do_firewall`]. Best-effort: a teardown that half-fails must not block the rest of
/// the container's cleanup.
fn do_unfirewall(ip: &str) -> Result<()> {
    let chain = fw_chain_name(ip);
    // Both dispatch maps point at this one chain (ADR-0082 phase 4), so both are
    // swept before the chain is deleted — a leftover `@fwmap6` entry would make nft
    // refuse to delete the chain it still references.
    let maps =
        crate::capture("nft", &["list", "maps", INGRESS_FAMILY, INGRESS_TABLE]).unwrap_or_default();
    let (listing, listing6) = (map_section(&maps, FWMAP), map_section(&maps, FWMAP6));
    let mut script = String::new();
    for (addr, c) in parse_fwmap_elements(listing) {
        if c == chain {
            script.push_str(&format!(
                "delete element {INGRESS_FAMILY} {INGRESS_TABLE} {FWMAP} {{ {addr} }}\n"
            ));
        }
    }
    for (addr, c) in parse_fwmap_elements(listing6) {
        if c == chain {
            script.push_str(&format!(
                "delete element {INGRESS_FAMILY} {INGRESS_TABLE} {FWMAP6} {{ {addr} }}\n"
            ));
        }
    }
    // Declared before it is deleted: most addresses never had a chain, and deleting
    // one that is not there fails the script (#1767). A no-op when it exists.
    script.push_str(&format!(
        "add chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain}\n\
         delete chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain}\n"
    ));
    // The failure goes back on the control line instead of being dropped (#1030):
    // a script refused as a whole left the deny in force and answered «ok».
    apply_nft_stdin(&script)
}

/// Hex-encode (lowercase) — to pass the firewall JSON through the line channel.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Hex-decode; `None` if the length is odd or there are invalid digits.
pub(crate) fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Sanitizes a netns/interface name (only `[a-z0-9_-]`, <= 12 chars) — defense
/// against injection in `ip netns` and the IFNAMSIZ. `pub`: it is also the
/// ONLY correct way to recompute a container's netns name from its id (a
/// 16-char id truncates to 12) — a second copy of this truncation in a
/// consumer crate would silently diverge from this one on the day either
/// changes, the same class of bug `fw_rule_tail`/`mac_for` already guard
/// against by being the single shared formula.
pub fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    cleaned.chars().take(12).collect()
}

/// The name the holder gives the network namespace of workload `id` — what every
/// client-side path that attaches, joins, detaches, shapes or firewalls a
/// workload's netns must use, instead of [`sanitize`] on the id.
///
/// For every id that fits in 12 characters, and for every long id that is not a
/// pod's, it IS [`sanitize`]: container ids, short pod names and the CRI's
/// `cri-<id>` sandboxes keep exactly the names they always had.
///
/// A POD's id is `pod-<name>`, with names up to 63 characters, and [`sanitize`]
/// kept the first 12: `frontend-a` and `frontend-b` both became `pod-frontend`,
/// and creating the second ran `ip netns del` on the first's network (2026-12-02
/// production review, H7). A long pod id now gets `pod-` + 8 hex of a hash of
/// the whole id, which no other pod name shares.
///
/// **A pod that is running from before this change lives in the netns its
/// truncated name gave it.** So when the holder already serves the legacy
/// name and not the new one, the legacy name is the answer: that pod keeps
/// working, and gets the new name the next time its netns is recreated. When
/// the holder cannot be asked it is down, and with it every pod netns — the
/// new name is then right for whatever is built next.
pub fn netns_name(id: &str) -> String {
    choose_netns_name(
        id,
        &|name| matches!(control_query(&format!("has-netns {name}")), Ok(b) if b.trim() != "no"),
    )
}

/// [`netns_name`] with the holder's "is this netns there?" injected, so the
/// choice is testable without a holder.
fn choose_netns_name(id: &str, present: &dyn Fn(&str) -> bool) -> String {
    let cleaned: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if cleaned.len() <= 12 || !cleaned.starts_with("pod-") {
        return sanitize(id);
    }
    let new = format!("pod-{:08x}", crate::fnv32(&cleaned));
    let legacy: String = cleaned.chars().take(12).collect();
    if present(&legacy) && !present(&new) {
        legacy
    } else {
        new
    }
}

/// Canonicalizes a `metadata.namespace` value for the isolation-set hash fed
/// to [`dlxns_set`] — filters the same charset as [`sanitize`] but WITHOUT its
/// 12-char truncation, and is the ONLY function allowed to touch a namespace
/// on the way into that hash.
///
/// **Security fix (2026-09, offensive audit)**: the attach-time wire token
/// used `sanitize(namespace)` — truncated to 12 chars, because that limit
/// exists for a netns/interface name (IFNAMSIZ), which a logical namespace
/// is not. [`fw_chain_body`], on the other side of the isolation check, hashes
/// the RAW, untruncated `fw.namespace` (`ContainerFw` never truncates it).
/// For any namespace longer than 12 chars the two sides fed `dlxns_set` two
/// DIFFERENT strings — e.g. `attach_container` would compute
/// `sanitize("tenant-alpha-prod") == "tenant-alpha"` while `fw_chain_body`
/// kept the full `"tenant-alpha-prod"`. A container whose namespace happened
/// to share the first 12 (cleaned) characters with a victim's namespace
/// joined the VICTIM's `@dlxns_<hash>` set on attach, while the victim's own
/// chain still accepted that exact set — full cross-tenant reachability
/// through the isolation the AGENTS.md documents as the product's central
/// guarantee. `dlxns_set` itself never needed the truncation: it only ever
/// hashes its input into a fixed 13-byte set name (`dlxns` + 8 hex digits),
/// so nothing downstream cares how long the input string was — only that
/// BOTH sides of the check compute it identically. Every caller that used to
/// truncate an isolation namespace with `sanitize` (`attach_container`,
/// `attach_extra_container`, `vmtap_line`) and the chain generator
/// (`fw_chain_body`) now go through this single function instead, closing
/// the mismatch for namespaces of any length AND any charset (a namespace
/// with, say, a `.` in it — unvalidated by the manifest schema — used to
/// diverge the same way even under 12 chars, since `sanitize` strips it on
/// one side and `fw_chain_body` never did on the other).
pub fn namespace_isolation_key(ns: &str) -> String {
    ns.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

// ---- ingress private networks (F6): bridge per network, gateway = ingress ----

/// Definition of an ingress private network: name, bridge (in the infra netns) and
/// `/16` prefix. The **gateway is ALWAYS the ingress** (`<prefix>.0.1` on the bridge), through
/// which the network egresses/receives (egress via the single slirp) and where the firewall lives.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct NetDef {
    pub name: String,
    pub bridge: String,
    pub prefix: String, // e.g.: "10.201"
    /// The network's egress intent, PERSISTED to survive the holder's
    /// respawn (the nft and the FQDN registry live in an ephemeral netns). Re-applied in
    /// `ensure_net_bridge` when the bridge is recreated.
    #[serde(default)]
    pub egress: EgressState,
    /// The DECLARED gateway, when the network has one.
    ///
    /// `None` — which is what every record written so far means — stands
    /// for "the derived one", and so there is no migration at all. When present, it is
    /// the default route the containers on this network receive; the BRIDGE's
    /// address stays the derived one, because the holder has to keep
    /// speaking on the network it routes.
    #[serde(default)]
    pub gateway: Option<String>,
    /// `Some(false)`: this network is IPv4-only because its IPv6 `/64` would be
    /// another network's (see [`v6_allowed_in`]). Decided ONCE, when the network
    /// is created, so a network created later can never take the IPv6 away from
    /// one that already has it. `None` — every record from before — means "has
    /// IPv6 unless the shared-group rule says otherwise".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<bool>,
}

impl NetDef {
    /// The single construction site of a network's physical definition — this is
    /// the record whose `bridge` the holder actually creates the link with, so
    /// it is the AUTHORITY on the device's name (see [`crate::bridge_name`]).
    ///
    /// `network_create` and `network_create_with` differ only in how they arrive
    /// at the prefix; having them build the struct twice is how a second formula
    /// gets in. Kept pure (no I/O) so the agreement with the declarative
    /// `NetworkStore` is testable without touching the environment.
    pub(crate) fn new(name: &str, prefix: &str) -> Self {
        NetDef {
            name: name.to_string(),
            bridge: crate::bridge_name(name),
            prefix: prefix.to_string(),
            egress: EgressState::default(),
            gateway: None,
            ipv6: None,
        }
    }
}

/// A network's egress policy, stored in the [`NetDef`].
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct EgressState {
    /// `deny` | `allow` | `allowlist:<cidrs>`. `None` = default (allow).
    #[serde(default)]
    pub policy: Option<String>,
    /// Allowed FQDN suffixes (`egress host`).
    #[serde(default)]
    pub hosts: Vec<String>,
}

/// Updates (and persists) the egress intent of the network whose bridge is `bridge`,
/// returning the resulting state. `None` if no `NetDef` matches (e.g.:
/// the default bridge `delonix0`, which is not persisted).
///
/// Under the `NetDef` lock ([`netdef_lock`]) — this runs in the HOLDER, and the
/// CLI's gateway rewrite of the same record used to race it with neither side
/// locked. `Err` when the lock or the write fails: the egress change is then
/// refused rather than applied to the dataplane while the record says
/// otherwise (a holder respawn would silently revert it).
fn update_netdef_egress(
    bridge: &str,
    mutate: impl FnOnce(&mut EgressState),
) -> Result<Option<EgressState>> {
    let _lock = netdef_lock()?;
    for mut def in network_list() {
        if def.bridge == bridge {
            mutate(&mut def.egress);
            // Through the single writer: writing separately here is how the legacy
            // record would get left behind after an egress change.
            write_netdef(&def.name, &def)?;
            return Ok(Some(def.egress));
        }
    }
    Ok(None)
}

/// Builds a bridge's COMPLETE egress chain from the combined state
/// (CIDR policy + FQDN hosts), so that `egress net allowlist` and `egress host`
/// COMPOSE instead of one reprogramming over the other. Removes the bridge's old
/// rules and reinserts in the right order: DNS → CIDRs → @set FQDN → drop. `allow`
/// with no hosts = default-allow (nothing). `deny` with no hosts = total drop. Any host
/// forces allowlist mode (the hosts are explicit allows).
fn apply_egress_from_state(bridge: &str, state: &EgressState) -> Result<()> {
    let bridge = sanitize(bridge);
    let listed = crate::capture(
        "nft",
        &[
            "-a",
            "list",
            "chain",
            INGRESS_FAMILY,
            INGRESS_TABLE,
            "fwdeny",
        ],
    )
    .unwrap_or_default();
    // The FQDN suffixes are registered with the DNS learner before the rule
    // that reads their set exists, so no answer is missed in between.
    fqdn_register(&bridge, &fqdn_set(&bridge), &state.hosts);
    let script = egress_replace_script(&bridge, state, &listed);
    if script.is_empty() {
        return Ok(());
    }
    apply_nft_stdin(&script)
}

/// The ONE `nft` transaction that replaces a bridge's egress rules: delete the
/// old ones (by handle, read from `listed`), create the FQDN set if needed,
/// insert the new ones.
///
/// It used to be one `nft` invocation per rule — the deletes first, then each
/// insert — and every invocation is its own kernel transaction. Between the
/// last delete and the `drop` landing, the bridge had NO egress rule at all: a
/// `deny` network was open to the internet for that window, on every re-apply
/// (every attach that recreates a bridge, every `egress host` change), and a
/// failing insert left it open for good (2026-12-02 production review). As one
/// script the kernel applies all of it or none of it. **PURE** — testable.
fn egress_replace_script(bridge: &str, state: &EgressState, listed: &str) -> String {
    let needle_if = format!("iifname \"{bridge}\"");
    let mut script = String::new();
    for line in listed.lines() {
        if line.contains(&needle_if)
            && line.contains("oifname \"tap0\"")
            && (line.contains("drop") || line.contains("accept"))
        {
            if let Some(h) = line
                .rsplit("# handle ")
                .next()
                .and_then(|x| x.trim().parse::<u32>().ok())
            {
                script.push_str(&format!(
                    "delete rule {INGRESS_FAMILY} {INGRESS_TABLE} fwdeny handle {h}\n"
                ));
            }
        }
    }
    if !state.hosts.is_empty() {
        script.push_str(&format!(
            "add set {INGRESS_FAMILY} {INGRESS_TABLE} {} {{ type ipv4_addr; flags timeout; }}\n",
            fqdn_set(bridge)
        ));
    }
    // `insert` prepends → insert in REVERSE order so the top→bottom comes out right.
    for spec in egress_specs(bridge, state).iter().rev() {
        script.push_str(&spec.join(" "));
        script.push('\n');
    }
    script
}

/// Builds the `nft insert rule …` arg-vectors for a bridge's egress from the
/// combined state (CIDR policy + FQDN hosts), in top→bottom order. **PURE**
/// (no I/O — testable): established → DNS → allowlist CIDRs → `@set` FQDN → drop.
/// `allow` with no hosts → empty (default-allow); `deny` with no hosts → no DNS either.
/// `bridge` comes already sanitized.
///
/// Established comes first because the replies of a published port leave by the
/// same `tap0`: without it a `deny` took the port down too (#1789).
fn egress_specs(bridge: &str, state: &EgressState) -> Vec<Vec<String>> {
    let policy = state.policy.as_deref().unwrap_or("allow");
    let has_hosts = !state.hosts.is_empty();
    let base = |extra: &[&str]| -> Vec<String> {
        let mut v = vec![
            "insert".into(),
            "rule".into(),
            // Family MUST be INGRESS_FAMILY (`inet`): the ingress table migrated
            // from `ip` to `inet` in the IPv6 phase-4 dual-stack work, but this
            // pure egress-rule builder was left on `ip`, so every `net egress
            // net deny/allow/host` emitted `rule ip dlxing …` and nftables
            // refused it ("did you mean table dlxing in family inet?") — the
            // egress policy silently never applied.
            INGRESS_FAMILY.into(),
            INGRESS_TABLE.into(),
            "fwdeny".into(),
            "iifname".into(),
            bridge.to_string(),
            "oifname".into(),
            "tap0".into(),
        ];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    if policy == "allow" && !has_hosts {
        return Vec::new();
    }
    let replies = base(&["ct", "state", "established,related", "accept"]);
    if policy == "deny" && !has_hosts {
        return vec![replies, base(&["drop"])];
    }
    let mut specs = vec![
        replies,
        base(&["udp", "dport", "53", "accept"]),
        base(&["tcp", "dport", "53", "accept"]),
    ];
    if let Some(cidrs) = policy.strip_prefix("allowlist:") {
        for cidr in cidrs.split(',').map(|c| c.trim()).filter(|c| !c.is_empty()) {
            if delonix_model::records::fw_src_ok(cidr) {
                specs.push(base(&["ip", "daddr", cidr, "accept"]));
            } else {
                tracing::warn!(cidr = ?cidr, "egress allowlist — invalid CIDR skipped");
            }
        }
    }
    if has_hosts {
        specs.push(base(&[
            "ip",
            "daddr",
            &format!("@{}", fqdn_set(bridge)),
            "accept",
        ]));
    }
    specs.push(base(&["drop"])); // default-deny of the rest (stays LAST)
    specs
}

/// IPs currently in a bridge's FQDN set (learned from the DNS responses).
/// Runs INSIDE the holder (the set lives in the infra netns). Extracts the IPv4s from the dump.
fn egress_set_members(bridge: &str) -> Vec<String> {
    let set = fqdn_set(&sanitize(bridge));
    let dump = crate::capture("nft", &["list", "set", INGRESS_FAMILY, INGRESS_TABLE, &set])
        .unwrap_or_default();
    let mut ips = Vec::new();
    for tok in dump.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        if tok.split('.').filter(|o| !o.is_empty()).count() == 4
            && tok.parse::<std::net::Ipv4Addr>().is_ok()
        {
            ips.push(tok.to_string());
        }
    }
    ips.sort();
    ips.dedup();
    ips
}

/// **Parses** an `iptables-save` and returns a readable report — without touching the
/// host.
///
/// Reinstated after `Net` left the engine. The name carries "import" by inheritance, but
/// what it does is a DRY-RUN: it counts what is there and shows the first rule
/// translated to `nft`, so whoever is migrating can see the shape before
/// deciding. It never applied anything, and it still does not.
///
/// It needs neither the holder nor privilege: it reads a file and, if
/// `iptables-translate` exists on the machine, asks it for a translation. Without it, the
/// report still comes out — only without the example. A missing tool is not a
/// reason to refuse the count.
pub fn import_iptables(path: &std::path::Path) -> Result<String> {
    let text = std::fs::read_to_string(path).map_err(|e| Error::Command {
        context: "iptables-save",
        message: format!("{}: {e}", path.display()),
    })?;
    let s = delonix_net_rules::parse_iptables_save(&text);
    let mut report = format!(
        "iptables-save: {} table(s), {} chain(s), {} rule(s) — intent preserved",
        s.tables, s.chains, s.rules
    );
    if let Some(rule) = s.sample {
        let args: Vec<&str> = rule.split_whitespace().collect();
        if let Ok(nft) = crate::capture("iptables-translate", &args) {
            let nft = nft.trim();
            if !nft.is_empty() {
                report.push_str(&format!("\n  example: {rule}\n     -> nft {nft}"));
            }
        }
    }
    Ok(report)
}

/// A port publish seen from the mechanism's side: the DNAT rule.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct DnatRule {
    pub proto: String,
    pub host_port: String,
    /// `ip:port` of the receiving container.
    pub to: String,
}

/// A node's ingress firewall snapshot.
///
/// Reinstated after `Net` — the manager that preceded the holder — was deleted from the
/// engine. The control-plane used `Net::firewall_summary`, which read the `nft` from the
/// HOST's netns; in rootless the table lives in the holder's netns, and so the
/// read becomes a read-only verb of the control protocol.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct FirewallSummary {
    /// Published ports (DNAT host → container).
    pub dnat: Vec<DnatRule>,
    /// IPs of blocked containers.
    pub blocked: Vec<String>,
}

/// Extracts the DNAT rules from an `nft list chain` listing.
///
/// Deliberately separated from the I/O: it is the part that can go wrong, so it fails in a test
/// instead of failing against a running holder. The shape of the lines is pinned by the
/// tests with real listings.
pub fn parse_dnat(listing: &str) -> Vec<DnatRule> {
    let mut out = Vec::new();
    for line in listing.lines() {
        let l = line.trim();
        let Some(i) = l.find("dnat to ") else {
            continue;
        };
        let to = l[i + 8..]
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();
        // The protocol is read from the rule's MATCH, not from the start of the line: an
        // `nft -a` prefixes the rule number, and the previous version — which did
        // `starts_with("udp")` — gave `tcp` for all of them in that format.
        let proto = if l.contains("udp dport") {
            "udp"
        } else {
            "tcp"
        }
        .to_string();
        let dport = l
            .split("dport ")
            .nth(1)
            .and_then(|x| x.split_whitespace().next())
            .unwrap_or("")
            .to_string();
        if !to.is_empty() && !dport.is_empty() {
            out.push(DnatRule {
                proto,
                host_port: dport,
                to,
            });
        }
    }
    out
}

/// Extracts the elements of an `nft list set`.
pub fn parse_set_elements(listing: &str) -> Vec<String> {
    let Some(i) = listing.find("elements = {") else {
        return Vec::new();
    };
    let rest = &listing[i + 12..];
    let Some(j) = rest.find('}') else {
        return Vec::new();
    };
    rest[..j]
        .split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect()
}

/// The ingress firewall summary of this node.
///
/// **Empty when the holder is down**, and not an error: a firewall summary
/// has to be requestable with the dataplane off — the right answer is "there
/// are no rules running", not "I cannot answer". It is the same choice as
/// [`fw_counters`].
pub fn firewall_summary() -> FirewallSummary {
    let mut s = FirewallSummary::default();
    let Ok(body) = control_query("fwsummary") else {
        return s;
    };
    // `pre|blocked`, both in hex: an nft listing is not a single line, and the
    // protocol is line-based.
    let (pre_hex, blocked_hex) = match body.trim().split_once('|') {
        Some(p) => p,
        None => return s,
    };
    let decodificar = |h: &str| {
        hex_decode(h)
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default()
    };
    s.dnat = parse_dnat(&decodificar(pre_hex));
    s.blocked = parse_set_elements(&decodificar(blocked_hex));
    s
}

/// Live counters of a container's firewall rules, keyed by the rule tail
/// ([`fw_rule_tail`]) and SUMMED across every address the container holds — a rule
/// on a multi-homed container has one counter per network, and the user asked about
/// the rule, not about the network.
///
/// Empty map when the holder is down or the chain does not exist yet: a firewall
/// listing must still print its rules when the dataplane is not up, showing no
/// traffic rather than refusing to answer.
pub fn fw_counters(ip: &str) -> std::collections::HashMap<String, (u64, u64)> {
    let mut out = std::collections::HashMap::new();
    let Ok(body) = control_query(&format!("fwstats {ip}")) else {
        return out;
    };
    let Some(listing) = hex_decode(body.trim()).and_then(|b| String::from_utf8(b).ok()) else {
        return out;
    };
    for (text, packets, bytes) in parse_fw_counters(&listing) {
        let entry = out.entry(strip_fw_anchor(&text)).or_insert((0, 0));
        entry.0 += packets;
        entry.1 += bytes;
    }
    out
}

/// Drops the leading `ip {daddr,saddr} <address>` anchor from a listed rule, leaving
/// the tail — the address is what varies between a container's networks, the tail is
/// what identifies the rule. Lines without an anchor (the conntrack prologue) come
/// back unchanged; they simply never match a rule tail.
fn strip_fw_anchor(text: &str) -> String {
    let mut it = text.split_whitespace();
    match (it.next(), it.next()) {
        (Some("ip"), Some("daddr" | "saddr")) => {
            it.next(); // the address itself
            it.collect::<Vec<_>>().join(" ")
        }
        _ => text.to_string(),
    }
}

/// FQDN IPs learned live for a bridge — asks the holder (`egress show`
/// on the CLI side). Empty if the holder is down.
pub fn egress_members(bridge: &str) -> Vec<String> {
    // `control_query` already returns the body (without the `ok ` prefix).
    match control_query(&format!("egress-show {bridge}")) {
        Ok(body) => body
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Registers (without duplicating) a bridge's FQDN suffixes in [`FQDN_ALLOW`] for the
/// DNS thread to snoop them. Called on apply and on the post-respawn re-application.
fn fqdn_register(bridge: &str, set: &str, hosts: &[String]) {
    if let Ok(mut g) = FQDN_ALLOW.lock() {
        // The list as it is now: a host taken off it stops feeding the set.
        g.retain(|(b, _, _)| b != bridge);
        g.extend(
            hosts
                .iter()
                .map(|h| (bridge.to_string(), set.to_string(), h.clone())),
        );
    }
}

/// Forgets a removed bridge's FQDN allowlist: the DNS thread stops feeding its set,
/// and the set itself goes (its rules were removed first, or nft would refuse).
fn fqdn_forget(bridge: &str) {
    if let Ok(mut g) = FQDN_ALLOW.lock() {
        g.retain(|(b, _, _)| b != bridge);
    }
    run_ok(
        "nft",
        &[
            "delete",
            "set",
            INGRESS_FAMILY,
            INGRESS_TABLE,
            &fqdn_set(bridge),
        ],
    );
}

fn networks_dir() -> PathBuf {
    ingress_dir().join("networks")
}
/// The lock for the ingress networks registry — SIBLING of the folder, not inside it
/// (`network_list` scans it and should not have to skip files that are not networks).
fn networks_lock() -> PathBuf {
    ingress_dir().join("networks.lock")
}

/// The file of a `NetDef`. **Injective**, unlike what used to be here.
///
/// It was `sanitize(name).json`, and `sanitize` cuts at 12 characters — a limit
/// that exists for DEVICE names (the kernel has `IFNAMSIZ`), not for
/// file names, where it is pure loss. Two networks whose names coincided
/// in the first 12 characters shared a registry entry:
///
/// ```text
/// producao-alpha  ─┐
///                  ├─→ producao-alp.json
/// producao-alpine ─┘
/// ```
///
/// And what a registry entry reads out is the BRIDGE: the second network's workloads
/// ended up on the first's bridge, with both appearing separately in `network ls`. The
/// second's `network rm` sent `netdel` to the first's bridge and deleted its
/// registry entry.
///
/// The suffix comes from the FULL name, so the readable prefix can be truncated
/// freely without merging two distinct names. `fnv32` is the same collision
/// budget that [`crate::bridge_name`] already accepts for the device name — and,
/// unlike that one, here there is a second line of defense: `network_get`
/// confirms the record's `name` field, so a collision yields "does not exist" and
/// not one network swapped for another.
fn netdef_path(name: &str) -> PathBuf {
    networks_dir().join(netdef_file_name(name))
}

/// The record's FILE NAME, with no root in it — what [`network_list_in`]
/// compares against. It used to take `netdef_path(..).file_name()`, which
/// resolved the AMBIENT root inside a function handed an explicit one: a
/// caller listing root A depended on whatever `DELONIX_ROOT` said at that
/// instant (in the test suite, another test's temp dir).
fn netdef_file_name(name: &str) -> String {
    let readable: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    format!("{readable}-{:08x}.json", crate::fnv32(name))
}

/// The OLD path, truncated. It is still READ — a record on disk is the
/// bridge and the `/16` of a network that may have workloads attached, and changing the
/// formula without reading what is already there would lose them silently, which is the same
/// kind of damage this fix exists to close.
///
/// It is only accepted after the `name` field is confirmed, and it disappears at the first
/// write or removal of the network.
fn legacy_netdef_path(name: &str) -> PathBuf {
    networks_dir().join(format!("{}.json", sanitize(name)))
}

/// Reads a `NetDef` from a path, accepting it only if it really is the requested network's.
///
/// The check is what makes the collision harmless rather than silent: a
/// record from another network is refused instead of returned as if it were this one.
fn read_netdef(path: &PathBuf, name: &str) -> Option<NetDef> {
    let def: NetDef = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (def.name == name).then_some(def)
}

/// A declared path between two networks, PERSISTED.
///
/// The route itself lives as one element of the `@netpair` verdict map, and that
/// map is in the holder's netns — which is EPHEMERAL: it is born on demand and
/// dies with the last container. So the map cannot be the source of truth for a
/// plan. On an idle node a live probe would answer "empty", the reconciler would
/// read "the route is gone", and `stack plan --detailed-exitcode` would return 2
/// forever — a CI drift gate red every day over a route that is exactly as it
/// should be.
///
/// This is the same problem [`EgressState`] already has and already solves the
/// same way: persist the intent, and re-apply it in `ensure_net_bridge` when the
/// bridge is recreated. No new mechanism.
///
/// The honest cost, so nobody discovers it later: if someone deletes the element
/// by hand (`nft delete element`), the plan still says `NoOp`. The LIVE state is
/// what `stack ls` shows, and the holder puts the route back from here when the
/// bridge is reborn.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RouteDef {
    pub from: String,
    pub to: String,
    /// Ownership (`delonix.io/stack`) — what makes a route prunable. Without a
    /// place to stamp it, a route could never be removed by the manifest that
    /// declared it, which is the entire defect this record closes.
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: std::collections::BTreeMap<String, String>,
}

fn routes_dir() -> PathBuf {
    ingress_dir().join("routes")
}

/// One file per ORDERED pair. The pair is the identity of a route — not a name
/// someone chose for it — so it is what keys the file.
///
/// **Injective**: the file name carries an `fnv32` of the FULL pair. It used to
/// be `sanitize(from)--sanitize(to).json`, and `sanitize` caps at 12 chars (an
/// IFNAMSIZ limit for device names, not a file-name limit), so two pairs whose
/// names shared their first 12 characters shared a record — one overwrote or
/// removed the other's. Same fix `netdef_path` already got.
fn routedef_path(from: &str, to: &str) -> PathBuf {
    pair_record_path(&routes_dir(), from, to)
}

/// The pre-fix, truncated path. Still READ (a record on disk is a live route
/// and dropping it would silently close a path) but only trusted after the
/// record's own `from`/`to` are confirmed, and removed on the next write.
fn routedef_path_legacy(from: &str, to: &str) -> PathBuf {
    routes_dir().join(format!("{}--{}.json", sanitize(from), sanitize(to)))
}

/// `<readable prefix>-<fnv32 of the full pair>.json`. The `\0` keeps
/// `("ab","c")` and `("a","bc")` from hashing alike.
fn pair_record_path(dir: &std::path::Path, a: &str, b: &str) -> PathBuf {
    let readable = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(24)
            .collect()
    };
    dir.join(format!(
        "{}--{}-{:08x}.json",
        readable(a),
        readable(b),
        crate::fnv32(&format!("{a}\0{b}"))
    ))
}

/// Removes a legacy record only when its content proves it is THIS record.
fn remove_legacy_if(path: &std::path::Path, is_same: impl Fn(&[u8]) -> bool) {
    if let Ok(bytes) = std::fs::read(path) {
        if is_same(&bytes) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Every declared route on this node. The enumeration is what makes `--prune`
/// possible: without it the reconciler cannot know what exists to consider
/// removing.
pub fn route_list() -> Vec<RouteDef> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir(routes_dir()) {
        for e in rd.flatten() {
            if let Ok(def) =
                serde_json::from_slice::<RouteDef>(&std::fs::read(e.path()).unwrap_or_default())
            {
                v.push(def);
            }
        }
    }
    v
}

pub fn route_get(from: &str, to: &str) -> Option<RouteDef> {
    if let Some(def) = std::fs::read(routedef_path(from, to))
        .ok()
        .and_then(|b| serde_json::from_slice::<RouteDef>(&b).ok())
    {
        return Some(def);
    }
    let def: RouteDef =
        serde_json::from_slice(&std::fs::read(routedef_path_legacy(from, to)).ok()?).ok()?;
    (def.from == from && def.to == to).then_some(def)
}

/// Records ownership on a route. Mirrors `NetworkStore::set_metadata`, including
/// its refusal of a value with a newline.
pub fn route_set_metadata(
    from: &str,
    to: &str,
    labels: &[(String, Option<String>)],
    annotations: &[(String, Option<String>)],
) -> Result<()> {
    let mut def = route_get(from, to)
        .ok_or_else(|| Error::RouteNotFound(format!("route: {from} -> {to}")))?;
    for (k, v) in labels {
        match v {
            Some(v) => {
                def.labels.insert(k.clone(), v.clone());
            }
            None => {
                def.labels.remove(k);
            }
        }
    }
    for (k, v) in annotations {
        match v {
            Some(v) => {
                def.annotations.insert(k.clone(), v.clone());
            }
            None => {
                def.annotations.remove(k);
            }
        }
    }
    write_routedef(&def)
}

fn write_routedef(def: &RouteDef) -> Result<()> {
    let _ = std::fs::create_dir_all(routes_dir());
    let json = serde_json::to_vec_pretty(def).map_err(|e| Error::Command {
        context: "netroute",
        message: e.to_string(),
    })?;
    // `write_atomic`, not `fs::write` — the same lesson already paid for by the
    // network registry: a reader must never see a half-written record.
    delonix_state::write_atomic(&routedef_path(&def.from, &def.to), &json).map_err(|e| {
        Error::Command {
            context: "netroute",
            message: e.to_string(),
        }
    })?;
    forget_legacy_route(&def.from, &def.to);
    Ok(())
}

fn forget_legacy_route(from: &str, to: &str) {
    remove_legacy_if(&routedef_path_legacy(from, to), |b| {
        serde_json::from_slice::<RouteDef>(b).is_ok_and(|d| d.from == from && d.to == to)
    });
}

/// Drops every route naming this network.
///
/// Without this, removing a network leaves its route records behind, and because
/// `bridge_name` is DETERMINISTIC, recreating a network with the same name would
/// silently reopen the pair on the next holder respawn — an exemption to the
/// isolation model coming back from the dead with nobody asking for it.
fn routes_forget_network(name: &str) {
    for r in route_list() {
        if r.from == name || r.to == name {
            // The ELEMENT first, and this half was measured missing: deleting
            // only the record leaves the pair in `@netpair` pointing at a bridge
            // that no longer exists. Harmless while it does not — except
            // `bridge_name` is DETERMINISTIC, so recreating a network with the
            // same name brings the same device back and the path REOPENS on its
            // own, with nobody having asked for it.
            //
            // Best-effort by necessity: `network_remove` is also the teardown
            // path, and the holder may already be gone — in which case the
            // ephemeral map went with it and there is nothing left to delete.
            let _ = control_send(&format!(
                "netroute del {} {}",
                crate::bridge_name(&r.from),
                crate::bridge_name(&r.to)
            ));
            let _ = std::fs::remove_file(routedef_path(&r.from, &r.to));
            forget_legacy_route(&r.from, &r.to);
        }
    }
}

// ---- `kind: Service` registry (ADR-0032) — a selector + port, nothing else ----
//
// A `Service` is its own resource (name, namespace, selector, port) with no
// single container to attach its record to — unlike `kind: NetworkAccessRule`,
// whose "record" lives as an `origin`-tagged rule ON the target container. It
// needs the same small on-disk registry shape `RouteDef` already has: `get`/
// `list`/`set_metadata` for the generic verbs and `--prune` to work, and a
// `write_atomic` write so a reader never sees a half-written record.

/// One `kind: Service` document: name/namespace/selector/port, plus the
/// ownership fields every ownable Kind in this registry carries.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ServiceDef {
    pub name: String,
    pub namespace: String,
    /// `spec.selector.matchLabels` — matched against `Container.labels` via
    /// `matches_labels` (this crate, shared with `FirewallPolicy`'s own
    /// planned selector per ADR-0032's Consequences section).
    #[serde(default)]
    pub match_labels: std::collections::BTreeMap<String, String>,
    /// The CONTAINER port every matched workload is expected to listen on —
    /// never a host-side or VIP-side port, because there is no VIP (v1 is
    /// DNS-only, ADR-0032).
    pub port: u16,
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: std::collections::BTreeMap<String, String>,
    /// `spec.type` (ADR-0066 D1). A record written before it reads as `DNS`,
    /// which is what it always was.
    #[serde(default, rename = "type")]
    pub service_type: crate::service_lb::ServiceType,
    /// The VIP this Service holds (`type: VirtualIP`), leased in the IPAM
    /// under [`crate::service_lb::lease_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vip: Option<String>,
    /// What the manifest asked for in `spec.vip` — `None` when the address
    /// was picked by the IPAM. Kept apart from [`Self::vip`] so the plan
    /// compares the declaration, not the outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vip_requested: Option<String>,
    /// `spec.readiness.tcp`; `None` = the defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<crate::service_lb::TcpReadiness>,
    /// `spec.publish`: host ports leading to the VIP's backends (ADR-0066 D6).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish: Vec<u16>,
    /// The host address those ports were published on, resolved ONCE when the
    /// Service was applied. The slirp re-publishes them after a respawn from
    /// the HOLDER's process, whose environment is not the operator's shell:
    /// re-reading `DELONIX_PUBLISH_ADDR` there moved a LAN-published VIP back
    /// to loopback, or a loopback one onto every interface (2026-12-02
    /// production review). `None` in a record written before it — re-published
    /// the old way, since nothing recorded what was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_addr: Option<String>,
}

fn services_dir() -> PathBuf {
    ingress_dir().join("services")
}

/// One file per (namespace, name) — a `Service` is always namespaced (ADR-0032:
/// the DNS name itself is `<service>.<namespace>.delonix.internal`), so unlike
/// `RouteDef`'s pair-keyed path there is no bare-name ambiguity to resolve.
///
/// Injective for the same reason as [`routedef_path`]: the old
/// `sanitize(namespace)--sanitize(name).json` truncated both halves to 12
/// chars, so two tenants whose namespaces shared a 12-char prefix overwrote each
/// other's `Service` and one could end up served the other's definition.
fn servicedef_path(namespace: &str, name: &str) -> PathBuf {
    pair_record_path(&services_dir(), namespace, name)
}

fn servicedef_path_legacy(namespace: &str, name: &str) -> PathBuf {
    services_dir().join(format!("{}--{}.json", sanitize(namespace), sanitize(name)))
}

fn forget_legacy_service(namespace: &str, name: &str) {
    remove_legacy_if(&servicedef_path_legacy(namespace, name), |b| {
        serde_json::from_slice::<ServiceDef>(b)
            .is_ok_and(|d| d.namespace == namespace && d.name == name)
    });
}

/// Every declared `Service` on this node — what `--prune`/`get services` need
/// to enumerate, same reasoning as `route_list`.
pub fn service_list() -> Vec<ServiceDef> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir(services_dir()) {
        for e in rd.flatten() {
            if let Ok(def) =
                serde_json::from_slice::<ServiceDef>(&std::fs::read(e.path()).unwrap_or_default())
            {
                v.push(def);
            }
        }
    }
    v
}

pub fn service_get(namespace: &str, name: &str) -> Option<ServiceDef> {
    if let Some(def) = std::fs::read(servicedef_path(namespace, name))
        .ok()
        .and_then(|b| serde_json::from_slice::<ServiceDef>(&b).ok())
    {
        return Some(def);
    }
    let def: ServiceDef =
        serde_json::from_slice(&std::fs::read(servicedef_path_legacy(namespace, name)).ok()?)
            .ok()?;
    (def.namespace == namespace && def.name == name).then_some(def)
}

fn write_servicedef(def: &ServiceDef) -> Result<()> {
    let _ = std::fs::create_dir_all(services_dir());
    let json = serde_json::to_vec_pretty(def).map_err(|e| Error::Command {
        context: "service",
        message: e.to_string(),
    })?;
    delonix_state::write_atomic(&servicedef_path(&def.namespace, &def.name), &json).map_err(
        |e| Error::Command {
            context: "service",
            message: e.to_string(),
        },
    )?;
    forget_legacy_service(&def.namespace, &def.name);
    Ok(())
}

/// Applies a document's selector/port, PRESERVING whatever labels/annotations
/// already exist (the reconciler's `stamp` writes those separately, same
/// two-step apply-then-stamp order every other Kind in this file follows).
pub fn service_set(
    namespace: &str,
    name: &str,
    match_labels: &std::collections::BTreeMap<String, String>,
    port: u16,
) -> Result<()> {
    let mut def = service_get(namespace, name).unwrap_or_default();
    def.name = name.to_string();
    def.namespace = namespace.to_string();
    def.match_labels = match_labels.clone();
    def.port = port;
    write_servicedef(&def)
}

/// The VIP half of a `Service` record (ADR-0066): its type, the address it
/// holds and what the manifest asked for, and its readiness knobs. Written
/// after [`service_set`], on the same record.
pub fn service_set_lb(
    namespace: &str,
    name: &str,
    service_type: crate::service_lb::ServiceType,
    vip: Option<String>,
    vip_requested: Option<String>,
    readiness: Option<crate::service_lb::TcpReadiness>,
    publish: Vec<u16>,
) -> Result<()> {
    let mut def = service_get(namespace, name)
        .ok_or_else(|| Error::ServiceNotFound(format!("service: {namespace}/{name}")))?;
    def.service_type = service_type;
    def.vip = vip;
    def.vip_requested = vip_requested;
    def.readiness = readiness;
    def.publish = publish;
    write_servicedef(&def)
}

/// Records the host address a `VirtualIP` Service's ports were published on
/// ([`ServiceDef::publish_addr`]); `None` clears it.
pub fn service_set_publish_addr(namespace: &str, name: &str, addr: Option<String>) -> Result<()> {
    let mut def = service_get(namespace, name)
        .ok_or_else(|| Error::ServiceNotFound(format!("service: {namespace}/{name}")))?;
    def.publish_addr = addr;
    write_servicedef(&def)
}

/// Records ownership on a `Service` — mirrors `route_set_metadata`.
pub fn service_set_metadata(
    namespace: &str,
    name: &str,
    labels: &[(String, Option<String>)],
    annotations: &[(String, Option<String>)],
) -> Result<()> {
    let mut def = service_get(namespace, name)
        .ok_or_else(|| Error::ServiceNotFound(format!("service: {namespace}/{name}")))?;
    for (k, v) in labels {
        match v {
            Some(v) => {
                def.labels.insert(k.clone(), v.clone());
            }
            None => {
                def.labels.remove(k);
            }
        }
    }
    for (k, v) in annotations {
        match v {
            Some(v) => {
                def.annotations.insert(k.clone(), v.clone());
            }
            None => {
                def.annotations.remove(k);
            }
        }
    }
    write_servicedef(&def)
}

/// Retracts a `Service` document — what `--prune`/`destroy` call.
pub fn service_remove(namespace: &str, name: &str) -> Result<()> {
    // The VIP lease goes with the record: a lease nobody declares is one the
    // IPAM reaper would only reclaim later, and a VIP re-handed meanwhile is
    // not this Service's any more.
    crate::service_lb::release_vip(namespace, name);
    if let Some(def) = service_get(namespace, name) {
        for p in def.publish {
            crate::service_lb::unpublish(p);
        }
    }
    let _ = std::fs::remove_file(servicedef_path(namespace, name));
    forget_legacy_service(namespace, name);
    Ok(())
}

/// One resolvable `Service`: every matched, live backend IP plus the namespace
/// it lives in (for the SAME cross-namespace scoping every other DNS entry
/// gets — see `dns_scope_allows`; a `Service` is not an exemption from
/// ADR-0011's isolation model, and v1 has no `kind: Dependency`-equivalent to
/// widen it, so cross-namespace resolution of a `Service` is simply refused).
#[derive(Clone, Debug, Default)]
struct ServiceDnsEntry {
    ips: Vec<[u8; 4]>,
    ns: String,
}

/// The prefix length of the network a bridge belongs to.
///
/// **Fourth place where the `/16` was baked in**, and the most discreet: the CONTAINER's
/// address was `{ip}/16`, which on a `/24` network gives it a link route to
/// `172.20.0.0/16` — 256 times larger than the network it is on. The symptom is not an
/// error: it is the container believing itself a neighbor of addresses that are on another network,
/// resolving them by ARP on its bridge and getting no answer, while the
/// default route (which would reach them) is never consulted.
fn plen_of_bridge(bridge: &str) -> u8 {
    cidr_of_bridge(bridge).map(|c| c.len).unwrap_or(16)
}

/// The prefix of the network a bridge belongs to, read from the registry.
///
/// It exists because the SAME traversal (`network_list` → match the bridge → parse the
/// prefix) was written in three places, and that is how the arithmetic of
/// `dhcp_lease_ip` came to live in three copies: the day one of them
/// changed, the symptom would be a bridge with one length and the containers with
/// another. `None` = bridge without a `NetDef` (the infra one), and each caller states what
/// that means for it instead of guessing here.
fn cidr_of_bridge(bridge: &str) -> Option<crate::Cidr> {
    network_list()
        .into_iter()
        .find(|d| d.bridge == bridge)
        .and_then(|d| crate::Cidr::parse(&d.prefix))
}

/// Gateway (= ingress) of a prefix — the FIRST usable address.
///
/// It was `{prefix}.0.1`, which is only the first usable one in a /16: for a
/// `172.20.4.0/22` it produced the string `172.20.4.0/22.0.1`, which is not even an address.
/// `Cidr::gateway` answers for any prefix, and the legacy two-octet
/// form still yields exactly `10.210.0.1` — it is the same result stated in
/// a way that also serves the rest.
fn gateway_of(prefix: &str) -> String {
    crate::Cidr::parse(prefix)
        .and_then(|c| c.gateway())
        .unwrap_or_else(|| format!("{prefix}.0.1"))
}

/// The addresses of a network, kept APART because they are answers to different
/// questions — and a DECLARED gateway is exactly what makes them differ.
///
/// They used to be one string, and a single `resolve_net` tuple element fed both
/// `ip route add default via` **and** the container's `nameserver`. The day the
/// first of those became redirectable, the second followed it in silence: every
/// container on such a network would point its resolver at the appliance, and the
/// holder's internal resolver — `<name>.<ns>.delonix.internal`, the whole service
/// discovery — stopped being reachable, with no error to read.
///
/// Same family as `c.ip`, which is not "the container's address" but "its address
/// on the primary network". A field name that answers only one question is what
/// stops a caller from silently picking the wrong one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetPlan {
    pub bridge: String,
    pub prefix: String,
    /// The holder's OWN address on the bridge — always derived from the prefix,
    /// never the declared gateway. The internal resolver answers here, the
    /// masquerade leaves from here, and the DHCP server hands this out.
    pub bridge_addr: String,
    /// The default route handed to workloads: the DECLARED gateway when the
    /// network has one, otherwise `bridge_addr` (what it always was).
    pub default_route: String,
}

/// Resolves a network to its bridge and addresses. `ingress`/empty = the
/// default network (delonix0/10.200); otherwise loads the private network's `NetDef`.
pub fn resolve_net(name: &str) -> Result<NetPlan> {
    if name.is_empty() || name == "ingress" {
        return Ok(NetPlan {
            bridge: INFRA_BRIDGE.to_string(),
            prefix: INFRA_PREFIX.to_string(),
            bridge_addr: INFRA_GATEWAY.to_string(),
            default_route: INFRA_GATEWAY.to_string(),
        });
    }
    let def = network_get(name).ok_or_else(|| {
        Error::IngressNetworkNotRealized(format!(
            "ingress network '{name}' — create it with `delonix network create {name}`, or use the default network"
        ))
    })?;
    let bridge_addr = gateway_of(&def.prefix);
    // The DECLARED one beats the derived one ONLY on the default route — it is the one that becomes the
    // `ip route add default via` of this network's containers. Without a declaration, the
    // derived one, which is what it always was.
    let default_route = def.gateway.clone().unwrap_or_else(|| bridge_addr.clone());
    Ok(NetPlan {
        bridge: def.bridge,
        prefix: def.prefix,
        bridge_addr,
        default_route,
    })
}

/// Reads a private network's `NetDef` (if it exists).
pub fn network_get(name: &str) -> Option<NetDef> {
    read_netdef(&netdef_path(name), name).or_else(|| read_netdef(&legacy_netdef_path(name), name))
}

/// Lists the defined ingress private networks.
pub fn network_list() -> Vec<NetDef> {
    network_list_in(&base_root())
}

/// [`network_list`] under an explicit state root — for the `NetworkStore`,
/// which is opened on a root of its own and has to see the `NetDef`s of THAT
/// root when it picks a free `/16` (see [`crate::used_bases`]).
pub fn network_list_in(root: &std::path::Path) -> Vec<NetDef> {
    let dir = root.join("ingress").join("networks");
    let mut v: Vec<NetDef> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            // RECORDS only — `<name>-<hash>.json` and the legacy `<name>.json` —,
            // skipped by NAME, not by failing to parse. `write_atomic` writes a
            // `.<record>.json.<pid>.<n>.tmp` next to the record and renames it;
            // between `sync_all` and `rename` that temp holds the WHOLE JSON.
            // Read as a record, it was a network seen before it was published
            // and, if the process dies in that window, a ghost forever:
            // `network_get` cannot find it, yet the allocator counts its `/16`.
            if e.path().extension().is_none_or(|x| x != "json") {
                continue;
            }
            if let Ok(def) =
                serde_json::from_slice::<NetDef>(&std::fs::read(e.path()).unwrap_or_default())
            {
                // A network with both a legacy AND a new record (mid-migration) is ONE
                // network. Without this, it would appear twice in `network ls` and — worse
                // — twice in the set of used prefixes that the allocator reads.
                let is_new = e.file_name().to_str() == Some(netdef_file_name(&def.name).as_str());
                match v.iter_mut().find(|d| d.name == def.name) {
                    Some(existing) if is_new => *existing = def,
                    Some(_) => {}
                    None => v.push(def),
                }
            }
        }
    }
    v
}

/// **Creates an ingress private network**: allocates a free `/16` prefix (10.201+,
/// avoiding 10.200 and the ones already used) and a bridge, and persists the `NetDef`. The bridge is
/// created (lazily) in the infra netns on the 1st `attach`. Idempotent by name.
pub fn network_create(name: &str) -> Result<NetDef> {
    if let Some(def) = network_get(name) {
        return Ok(def);
    }
    // Serialised: picking a free `/16` is a read-modify-write over the WHOLE
    // registry, and without a lock two concurrent `network create` both read the
    // same `used` set and pick the SAME prefix.
    //
    // Measured before this fix: 10 parallel `delonix network create` produced
    // only 2-4 distinct prefixes; 20 produced 10, with four networks all on
    // `10.201.0.0/16`. The bridges differ (their name is derived from the
    // network's), so the networks LOOK separate — but workloads on them draw
    // addresses from the same `/16`, and any rule indexed on an IP becomes
    // ambiguous between two networks the operator believes are isolated.
    //
    // Same mechanism as `NetworkStore::create` (and as `ipam::IpamLock`, whose
    // doc records what happens when a lock that guards uniqueness fails open).
    //
    // And it is the SAME lock the `NetworkStore` allocates under — the one
    // allocator of `/16`s, not a second one beside it. This function used to
    // walk 10.201–254 over the `NetDef`s alone while `NetworkStore::create`
    // walked 10.200–254 over its records alone: a network this one made (a
    // VM's `ensure_network`) was invisible to the other, and the next `network
    // create` could land on the same `/16`. Store lock first, `NetDef` lock
    // second — the order every path takes.
    let root = base_root();
    let store_lock = crate::NetworkStore::lock_path_in(&root);
    let _store = crate::flock::ExclusiveLock::acquire(&store_lock).ok_or_else(|| {
        crate::flock::ExclusiveLock::unavailable(
            &store_lock,
            "an unsynchronised allocation can put two networks on the same /16",
        )
    })?;
    let _lock = netdef_lock()?;
    // Re-check UNDER the lock: another process may have created this very name
    // while we waited for it. Without this, the winner's `NetDef` would be
    // overwritten by ours, moving the bridge under whatever is already attached.
    if let Some(def) = network_get(name) {
        return Ok(def);
    }
    // A network the registry already declares keeps ITS prefix: realizing it
    // here on another `/16` would give its VMs a different subnet from its
    // containers.
    let prefix = match crate::NetworkStore::open(&root).and_then(|s| s.get(name)) {
        Ok(n) if !n.is_lan_driver() => n.prefix,
        _ => {
            let used = crate::used_bases(&root);
            let base = crate::pick_user_base(crate::first_user_base(), &used).ok_or_else(|| {
                Error::NoFreeIngressPrefix("no free /16 prefixes for ingress networks".into())
            })?;
            format!("10.{base}")
        }
    };
    let def = NetDef::new(name, &prefix);
    write_netdef(name, &def)?;
    Ok(def)
}

/// The lock of the `NetDef` registry. Every read-modify-write of a `NetDef`
/// takes it — `network_create`, `network_create_with_gateway`,
/// `network_remove` and the holder's `update_netdef_egress` — because three of
/// the four used to write with no lock at all, and a gateway change racing an
/// egress change lost one of them (measured: 60 concurrent egress writes
/// against gateway rewrites, 0 survived).
///
/// Never held across a `control_send`: the holder takes this same lock in
/// `update_netdef_egress`, so a caller waiting on the holder while holding it
/// would wait forever.
fn netdef_lock() -> Result<crate::flock::ExclusiveLock> {
    let lock_file = networks_lock();
    crate::flock::ExclusiveLock::acquire(&lock_file).ok_or_else(|| {
        crate::flock::ExclusiveLock::unavailable(
            &lock_file,
            "two writers of one network record can each erase the other's change",
        )
    })
}

/// Like [`network_create`], but with an **explicit prefix** (e.g.: `"10.50"`) and,
/// optionally, a **declared gateway** — the default route this network's workloads
/// receive instead of the holder's own address on the bridge.
///
/// Idempotent by name, and NOT silent about it: on a network that already exists,
/// a declared gateway that disagrees with the recorded one is APPLIED, not
/// dropped on the floor. The two stores are independent by design, so a `NetDef`
/// surviving without a `NetworkStore` record is real state, not a hypothesis —
/// and returning the old record there would be `create_with_base` all over again
/// (a value accepted, recorded nowhere, and reported as success).
///
/// `None` means "do not touch": it is what [`network_create_with`] passes, and an
/// existing declaration must survive a caller that has no opinion about it.
pub fn network_create_with_gateway(
    name: &str,
    prefix: &str,
    gateway: Option<&str>,
) -> Result<NetDef> {
    let _lock = netdef_lock()?;
    if let Some(mut def) = network_get(name) {
        // The PREFIX was the half still being dropped on the floor. It is not a
        // preference like the gateway — it is the address space every container
        // on this network gets, and the `NetworkStore` is its source of truth.
        // Silently returning the old one meant `network inspect` showing subnet
        // A while the containers were handed addresses from subnet B, with
        // nothing anywhere reporting a problem.
        //
        // Refused rather than rewritten: workloads may already be attached with
        // leases from the recorded prefix, and moving the bridge under them is
        // not something a `create` should decide on its own.
        if !prefix.is_empty() && def.prefix != prefix {
            return Err(Error::NetworkPrefixConflict(format!(
                "network '{name}' is already realized on {} and the registry asks for {prefix} — \
                 remove it (`delonix network rm {name}`) and create it again, or keep the \
                 recorded subnet",
                def.prefix
            )));
        }
        match gateway {
            Some(g) if def.gateway.as_deref() != Some(g) => {
                def.gateway = Some(g.to_string());
                write_netdef(name, &def)?;
            }
            _ => {}
        }
        return Ok(def);
    }
    let mut def = NetDef::new(name, prefix);
    def.gateway = gateway.map(str::to_string);
    if !v6_group_is_free(&def, &network_list()) {
        def.ipv6 = Some(false);
    }
    write_netdef(name, &def)?;
    Ok(def)
}

/// Used to ALIGN the VMs' network plan to the prefix decided by the
/// `NetworkStore` (the source of truth), so the same network has the SAME subnet
/// in containers and VMs. Idempotent by name.
///
/// Delegates instead of repeating the body: the two differed by one field, and
/// two copies of a write path is how a leader and a reader stop agreeing on the
/// day one of them changes.
pub fn network_create_with(name: &str, prefix: &str) -> Result<NetDef> {
    network_create_with_gateway(name, prefix, None)
}

/// Persists a `NetDef`. One writer, because the two creation paths used to have
/// one each and only one of them reported the serialization error.
fn write_netdef(name: &str, def: &NetDef) -> Result<()> {
    std::fs::create_dir_all(networks_dir()).map_err(|e| Error::Command {
        context: "networks dir",
        message: e.to_string(),
    })?;
    let body = serde_json::to_string_pretty(def).map_err(|e| Error::Command {
        context: "netdef",
        message: e.to_string(),
    })?;
    // Atomic: `network_get`/`network_list` read without the lock (`resolve_net`
    // on every attach, the holder on every bridge), and a torn file read as
    // «no such network» — the egress write that found no `NetDef` was simply
    // dropped.
    delonix_state::write_atomic(&netdef_path(name), body.as_bytes()).map_err(|e| {
        Error::Command {
            context: "netdef",
            message: e.to_string(),
        }
    })?;
    // The old record of this SAME network disappears now that a new one exists, so
    // `network_list` does not see it twice. Only this network's: a legacy file
    // with a different `name` belongs to another and stays where it is.
    let legacy = legacy_netdef_path(name);
    if legacy != netdef_path(name) && read_netdef(&legacy, name).is_some() {
        let _ = std::fs::remove_file(&legacy);
    }
    Ok(())
}

/// **Removes an ingress private network**: deletes the bridge (if the infra is
/// up) and the `NetDef`. Best-effort.
pub fn network_remove(name: &str) {
    // A route outlives neither of its ends, and this runs FIRST — while the
    // bridge and the record are still there, so the element can be deleted with
    // everything in place. See `routes_forget_network` for what leaving a pair
    // behind would do on the next create.
    routes_forget_network(name);
    let Some(def) = network_get(name) else {
        // With no record of this network there is nothing to undo. Before, reading the
        // truncated record could return ANOTHER network's — and then this would send
        // `netdel` to its bridge and delete its file. Now `network_get`
        // confirms the `name`, and with no match nothing is touched.
        return;
    };
    // `control_send` fails right away if the holder is down (network with no workloads) —
    // the bridge never lived in a netns, nothing to delete. Best-effort.
    let _ = control_send(&format!("netdel {}", def.bridge));
    // The record under the lock, AFTER the `control_send` (never across it).
    let _lock = match netdef_lock() {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(network = %name, "network record kept: {e}");
            return;
        }
    };
    let _ = std::fs::remove_file(netdef_path(name));
    // And the legacy one, if it really is this network's — otherwise the network would reappear in the
    // next `ls`, with the bridge that was just deleted.
    let legacy = legacy_netdef_path(name);
    if legacy != netdef_path(name) && read_netdef(&legacy, name).is_some() {
        let _ = std::fs::remove_file(&legacy);
    }
}

/// Deletes a link the holder owns, by name — the counterpart of the VXLAN
/// uplink `set_vxlan` creates.
///
/// **Measured leak this closes.** `network_remove` deletes the network's
/// BRIDGE, and nothing deleted the `dlxvx<vni>` device mastered on it: a
/// `network rm` of an overlay left the uplink behind, still UP, still holding
/// the peers' FDB entries, now with no master. It survives in the holder until
/// the holder itself dies, and every create/rm cycle leaves another one.
///
/// Separate from `network_remove` rather than folded into it because `NetDef`
/// (the infra-side record) has no `vni` — only the `NetworkStore` record does,
/// which is why the caller passes the name. Additive, so no consumer of this
/// crate has to change.
pub fn vxlan_remove(dev: &str) {
    let _ = control_send(&format!("netdel {dev}"));
}

// ---- host-side API: container factory + lifecycle (ref-count) ---------------

/// Deterministic IP of a container on an ingress network (`<prefix>.A.B`),
/// derived from the id — stable across invocations.
pub fn container_ip_on(prefix: &str, id: &str) -> String {
    crate::alloc_ip_in(prefix, id)
}

/// The container's IP on the default ingress network (`10.200.A.B`).
pub fn container_ip(id: &str) -> String {
    container_ip_on(INFRA_PREFIX, id)
}

/// **Attaches a container via CNI (rootless)**: ensures the infra is up (ref-count++) and
/// asks the holder to run the CNI plugins (`conf_json` = conflist) in the container's
/// netns. Returns `(netns, ip_cidr)`. The IP comes from the plugin's IPAM. On failure
/// it undoes the ref-count. Preserves rootless-first: the plugin runs in the holder (owner
/// of the netns), not on the host without privilege.
pub fn cni_attach_container(
    id: &str,
    conf_json: &str,
    cni_args: Option<&str>,
) -> Result<(String, String)> {
    acquire(id)?; // ensure_up + ref marker for `id`
    let netns = netns_name(id);
    let hex = hex_encode(conf_json.as_bytes());
    let cmd = build_cni_add_cmd(&netns, crate::cni::DEFAULT_IFNAME, &hex, cni_args);
    match control_query(&cmd) {
        Ok(ip) => Ok((netns, ip)),
        Err(e) => {
            release(id);
            Err(e)
        }
    }
}

/// **Detaches a CNI container (rootless)**: asks the holder for the plugins' `DEL` +
/// netns removal, and frees the ref-count.
///
/// A `DEL` the holder reports as failed is RETURNED, and the ref-count is kept:
/// the caller keeps its record and retries, and releasing the reference first
/// would let the infra be torn down under a lease nothing released. A holder
/// that is DOWN is the one case taken as done — the netns lived in it and died
/// with it, so there is nothing left to `DEL` — and it is said out loud.
pub fn cni_detach_container(id: &str, conf_json: &str) -> Result<()> {
    let netns = netns_name(id);
    if status().holder_pid.is_none() {
        tracing::warn!(
            netns = %netns,
            "CNI DEL skipped: the ingress holder is down, and the netns went with it"
        );
        release(id);
        return Ok(());
    }
    // An empty conflist would leave the control line one token short; `{}`
    // decodes to "no chain" on the holder side, which deletes only the netns.
    let conf = if conf_json.is_empty() {
        "{}"
    } else {
        conf_json
    };
    let hex = hex_encode(conf.as_bytes());
    control_send(&format!(
        "cni-del {netns} {netns} {} {hex}",
        crate::cni::DEFAULT_IFNAME
    ))?;
    release(id);
    Ok(())
}

/// `true` when the live holder already serves this container's netns.
///
/// The idempotence guard for reconciliation: without it, an explicit
/// `net netns up` on a perfectly healthy system would rebuild every container's
/// wire and cause the outage it exists to prevent. A holder too old to know the
/// verb answers `err:` — treated as "already served", i.e. the conservative
/// answer that changes nothing.
pub fn holder_serves_netns(id: &str) -> bool {
    match control_query(&format!("has-netns {}", netns_name(id))) {
        Ok(body) => body.trim() != "no",
        Err(_) => true,
    }
}

/// **Attaches a container to an ingress network** (`net`=`ingress` or a private
/// network name): ensures the infra is up (ref-count++), resolves the bridge/gateway and asks
/// the holder for the netns + `veth` + IP. Returns `(netns, ip)`. On failure it undoes the ref-count.
/// Opens (or closes) a declared path from network `from` to network `to`.
///
/// ADR-0013 tier B. DIRECTED: `from → to` only, the same asymmetry
/// `kind: Dependency` gives between containers — the return traffic of a
/// conversation `from` started flows (established), but `to` cannot initiate.
///
/// **A route says where a packet MAY go; it never says it is allowed.** The
/// per-workload `fwcont` chains still decide, and a namespace boundary crossed
/// by a route still needs an explicit policy. That rule is the whole reason this
/// composes with what exists instead of undermining it.
///
/// **The record is written HERE, and not in the declarative layer**, so that
/// `delonix network route` (imperative) and `kind: NetworkRoute` (declarative)
/// leave the same trace. Two writers of the same fact is how the engine ends up
/// with two truths — the defect this repo keeps rediscovering.
///
/// Dataplane first, record second: if the `nft` element fails, no record is left
/// claiming a path that was never opened.
pub fn network_route(from: &str, to: &str, add: bool) -> Result<()> {
    let bridge_from = resolve_net(from)?.bridge;
    let bridge_to = resolve_net(to)?.bridge;
    ensure_up()?;
    control_send(&format!(
        "netroute {} {bridge_from} {bridge_to}",
        if add { "add" } else { "del" }
    ))?;
    if add {
        // Keeps whatever ownership is already stamped: re-applying a route must
        // not silently orphan it from its stack.
        if route_get(from, to).is_none() {
            write_routedef(&RouteDef {
                from: from.to_string(),
                to: to.to_string(),
                labels: Default::default(),
                annotations: Default::default(),
            })?;
        }
    } else {
        let _ = std::fs::remove_file(routedef_path(from, to));
        forget_legacy_route(from, to);
    }
    Ok(())
}

/// Whether the kernel is actually filtering intra-bridge traffic — the
/// precondition namespace isolation (`--namespace`) silently depends on. See
/// `br-netfilter-check` in `handle_control` for what this measures and why.
///
/// An `Err` here means "could not ask" (holder unreachable/too old) — the
/// caller must not read that as either answer; same discipline as
/// [`network_routes_live`]/[`l4_guard_status`].
pub fn br_netfilter_active() -> Result<bool> {
    Ok(control_query("br-netfilter-check")?.trim() == "1")
}

/// The LAN-driver attach plan for `net`, or `None` when `net` is not a
/// `macvlan`/`ipvlan` network (the ordinary bridge/overlay path handles those).
///
/// A LAN network lives in the `NetworkStore` (what `create_lan` writes), NOT in
/// the ingress `NetDef` registry `resolve_net` reads — so a `None` here means
/// "not a LAN record", which includes the default bridge and every ingress
/// network, and the caller falls through to the holder path.
fn lan_plan_for(net: &str, id: &str) -> Result<Option<crate::lan::LanPlan>> {
    let store = match crate::NetworkStore::open(base_root()) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let rec = match store.get(net) {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };
    if !rec.is_lan_driver() {
        return Ok(None);
    }
    Ok(Some(crate::lan::plan(&rec, id)?))
}

/// Realizes a `macvlan`/`ipvlan` attach: creates the sub-interface on the
/// parent NIC and moves it into the container's named netns (rootful only; a
/// clear `permission denied` otherwise). Returns `(netns, ip)` like the bridge
/// path, so the caller's bookkeeping is identical — but no holder reference and
/// no IPAM lease are taken, because a LAN container sits on the physical wire,
/// outside both.
fn attach_lan(id: &str, plan: &crate::lan::LanPlan) -> Result<(String, String)> {
    let netns = netns_name(id);
    crate::lan::realize_attach(&netns, plan)?;
    let ip = plan.cidr.split('/').next().unwrap_or_default().to_string();
    Ok((netns, ip))
}

/// [`crate::netops::ensure_uplink`] for a workload that already took its ref and
/// its lease: after the ref, so that no other workload's exit takes the holder
/// and the uplink with it, and giving both back when it fails.
fn ensure_uplink_or_undo(
    id: &str,
    net: &str,
    prefix: &str,
    previous_lease: Option<String>,
) -> Result<()> {
    crate::netops::ensure_uplink(net).inspect_err(|_| {
        release(id);
        restore_lease(prefix, id, previous_lease);
    })
}

pub fn attach_container(id: &str, net: &str, namespace: &str) -> Result<(String, String)> {
    // macvlan/ipvlan is a WHOLLY different realization — a sub-interface
    // enslaved to a physical NIC and moved into the container's netns — that
    // bypasses the bridge/holder/IPAM path below entirely, and only works with
    // CAP_NET_ADMIN in the init netns. Dispatched FIRST so the LAN record never
    // reaches `resolve_net` (which looks the name up in the ingress `NetDef`
    // registry, where a LAN network — written to the `NetworkStore` — is not).
    if let Some(plan) = lan_plan_for(net, id)? {
        return attach_lan(id, &plan);
    }
    // `default_route` and NOT `bridge_addr`: this token becomes the container's
    // `ip route add default via`, which is the ONE thing a declared gateway is
    // meant to redirect.
    let NetPlan {
        bridge,
        prefix,
        default_route: gateway,
        ..
    } = resolve_net(net)?;
    let previous_lease = crate::ipam::lookup(&prefix, id);
    let ip = crate::ipam::allocate(&prefix, id)?; // unique lease (anti-collision), stable per id
    if let Err(e) = acquire(id) {
        // ensure_up + ref marker for `id`
        restore_lease(&prefix, id, previous_lease);
        return Err(e);
    }
    ensure_uplink_or_undo(id, net, &prefix, previous_lease.clone())?;
    let netns = netns_name(id);
    // `namespace_isolation_key`, NOT `sanitize` — the latter's 12-char cap is
    // for netns/interface names (IFNAMSIZ), and truncating a logical
    // namespace here made two differently-named tenants collide into the
    // same isolation set on the holder side while `fw_chain_body` kept
    // hashing the full name — see `namespace_isolation_key`'s doc comment.
    let ns = namespace_isolation_key(if namespace.is_empty() {
        "default"
    } else {
        namespace
    });
    // Upgrade compat: `default` keeps the 5-token form (an OLD holder,
    // pre-namespaces, still accepts it); only namespaced attaches carry the 6th token and
    // require the new holder. Minimizes breakage on an in-place binary upgrade.
    let cmd = if ns == "default" {
        format!("attach {netns} {ip} {bridge} {gateway}")
    } else {
        format!("attach {netns} {ip} {bridge} {gateway} {ns}")
    };
    match control_send(&cmd) {
        Ok(()) => Ok((netns, ip)),
        Err(e) => {
            release(id); // undoes the ref marker if the attach failed
            if may_restore_lease(&e, &format!("detach {netns}")) {
                restore_lease(&prefix, id, previous_lease);
            }
            Err(e)
        }
    }
}

/// Whether a control-socket error leaves it UNKNOWN if the holder carried the
/// line out. The holder serialises every line through one worker; a caller
/// that stops waiting (our reply timeout), or a holder that answers "busy"
/// after its own deadline, leaves the line in that queue — and the holder runs
/// it later, with nobody watching. PURE.
fn outcome_unknown(e: &Error) -> bool {
    let m = e.to_string();
    m.contains("did not reply within") || m.contains("a network operation has been running")
}

/// After an attach failed, decides whether its lease may be given back.
///
/// A plain failure: yes. One whose outcome is unknown: the holder may still
/// wire the address, after the lease was handed to the next container — two
/// workloads on one IP. So `undo` (the line that removes what the attach would
/// make) is queued first: the holder runs lines in order, so it lands after the
/// ghost attach. Only when the holder took it is the lease given back; else it
/// stays held — a leaked lease (which `network ipam prune` reclaims) is the
/// lesser failure next to a duplicated address.
fn may_restore_lease(e: &Error, undo: &str) -> bool {
    if !outcome_unknown(e) {
        return true;
    }
    match control_send(undo) {
        Ok(()) => true,
        Err(e2) => {
            tracing::warn!(
                "an attach's reply was lost and its undo ({undo}) was not confirmed either ({e2}) \
                 — keeping its lease, so the address cannot be handed out twice"
            );
            false
        }
    }
}

/// Puts `id`'s lease in `prefix` back to what it was BEFORE a failed attach.
///
/// The lease is taken before the attach can fail (the address has to exist
/// before the holder is asked to wire it), and no error path gave it back: a
/// failed attach left a lease with no container behind it — one of the
/// sources of the measured IPAM leak (88% orphaned). Measured: an attach
/// that dies on the control socket left the lease in the registry.
///
/// **Back to the previous state, not simply freed**: a re-attach (a stopped
/// container's `start`, a pod netns recreated after a holder respawn) finds
/// its stable lease already there, and freeing it on a transient failure
/// would hand that container a DIFFERENT address on the next try.
fn restore_lease(prefix: &str, id: &str, previous: Option<String>) {
    match previous {
        None => crate::ipam::release(prefix, id),
        Some(ip) => {
            if let Err(e) = crate::ipam::reserve(prefix, id, &ip) {
                // Only the lock can fail here (the address was this id's own):
                // say so, since the next attach may then get another address.
                tracing::warn!(container_id = %id, "could not restore the lease {ip}: {e}");
            }
        }
    }
}

/// Why `ip` cannot be a fixed address on `net`, said truthfully. PURE.
///
/// `prefix` is a real CIDR (`10.250.7.0/24`) or the legacy two-octet form
/// (`10.210`, meaning `10.210.0.0/16`). The message used to append `.0.0/16`
/// to it whatever its form, so a `--subnet 10.250.7.0/24` network printed as
/// `10.250.7.0/24.0.0/16`. And an address INSIDE the subnet that is one of its
/// three reserved ones (the network address, the gateway, the broadcast) was
/// told it «does not belong», which is false: it belongs, and is taken.
fn ip_refusal_message(net: &str, prefix: &str, ip: &str) -> String {
    let Some(cidr) = crate::Cidr::parse(prefix) else {
        return format!("IP {ip} does not belong to network {net} ({prefix})");
    };
    let subnet = cidr.to_string_cidr();
    let reserved = crate::Cidr::parse_addr(ip)
        .filter(|a| cidr.contains(*a))
        .map(|a| {
            if a == cidr.base.wrapping_add(1) {
                "the gateway"
            } else if a == cidr.base {
                "the network address"
            } else {
                "the broadcast address"
            }
        });
    match reserved {
        Some(what) => format!(
            "IP {ip} is {what} of network {net} ({subnet}), reserved by the engine — \
             pick a host address of the subnet"
        ),
        None => format!("IP {ip} does not belong to network {net} ({subnet})"),
    }
}

/// Like [`attach_container`], but with the **IP chosen by the caller**.
///
/// Reinstated after `Net::attach_on_ip` left the engine. It serves the case where the
/// address is not the engine's to decide: a service VIP, a fixed address that
/// is already in a DNS or a hand-written rule.
///
/// **RESERVES the IP in the IPAM instead of allocating it.** Without that the registry would not know
/// the address is taken and would hand it to another container later —
/// two workloads on the same IP, and the second stealing the first's traffic with
/// nothing to flag it.
///
/// The IP is validated against the network's prefix: an outside address is not an exotic
/// request, it is a mistake, and applying it would give an unreachable container with a
/// successful attach.
pub fn attach_container_on_ip(
    id: &str,
    net: &str,
    ip: &str,
    namespace: &str,
) -> Result<(String, String)> {
    let NetPlan {
        bridge,
        prefix,
        default_route: gateway,
        ..
    } = resolve_net(net)?;
    if !delonix_net_rules::valid_ip_in_subnet(&prefix, ip) {
        return Err(Error::IpNotInSubnet(ip_refusal_message(net, &prefix, ip)));
    }
    let previous_lease = crate::ipam::lookup(&prefix, id);
    // Refused BEFORE anything is wired: an address the registry could not
    // record (no lock, another owner, the VM DHCP pool) is an address the next
    // container can be handed too. This used to log and carry on.
    crate::ipam::reserve(&prefix, id, ip)?;
    if let Err(e) = acquire(id) {
        restore_lease(&prefix, id, previous_lease);
        return Err(e);
    }
    ensure_uplink_or_undo(id, net, &prefix, previous_lease.clone())?;
    let netns = netns_name(id);
    // See the sibling `attach_container` for why this must be
    // `namespace_isolation_key` and not `sanitize` (the isolation-set hash,
    // not a netns/interface name subject to IFNAMSIZ).
    let ns = namespace_isolation_key(if namespace.is_empty() {
        "default"
    } else {
        namespace
    });
    let cmd = if ns == "default" {
        format!("attach {netns} {ip} {bridge} {gateway}")
    } else {
        format!("attach {netns} {ip} {bridge} {gateway} {ns}")
    };
    match control_send(&cmd) {
        Ok(()) => Ok((netns, ip.to_string())),
        Err(e) => {
            release(id);
            if may_restore_lease(&e, &format!("detach {netns}")) {
                restore_lease(&prefix, id, previous_lease);
            }
            Err(e)
        }
    }
}

/// **Attaches a RUNNING container to an ADDITIONAL network** (live multi-homing,
/// rootless): resolves the network's bridge/gateway/IP and asks the holder for the extra `veth`
/// on the interface `eth<idx>`. No new ref-count (the primary attach already holds the infra).
/// Returns `(ifname, ip)`.
pub fn attach_extra_container(
    id: &str,
    idx: u32,
    net: &str,
    namespace: &str,
) -> Result<(String, String)> {
    // Same choice as `attach_container`: the extra interface's default route.
    let NetPlan {
        bridge,
        prefix,
        default_route: gateway,
        ..
    } = resolve_net(net)?;
    // The primary attach already holds the infra, so nothing to undo.
    crate::netops::ensure_uplink(net)?;
    let previous_lease = crate::ipam::lookup(&prefix, id);
    let ip = crate::ipam::allocate(&prefix, id)?; // unique lease on the additional network
    let ifname = format!("eth{idx}");
    let netns = netns_name(id);
    // `default` keeps the 6-token form an older holder understands (same compat rule
    // `attach_container` follows); only a namespaced attach needs the newer holder.
    //
    // `namespace_isolation_key`, not the raw `namespace`: this used to embed
    // `namespace` verbatim — no charset filtering and no length cap at all —
    // while `attach_container`'s primary-network attach truncated the SAME
    // logical namespace with `sanitize()` before sending it. A container
    // connected to BOTH a primary and an extra network (`--net-connect`)
    // could therefore have its two IPs land in two DIFFERENT `@dlxns_<hash>`
    // sets for the identical `metadata.namespace`, and an unfiltered value
    // could also break the control-line's whitespace tokenization on the
    // holder side. Canonicalizing here closes both, and keeps this attach
    // path consistent with `attach_container`/`vmtap_line`/`fw_chain_body`.
    let ns = namespace_isolation_key(if namespace.is_empty() {
        "default"
    } else {
        namespace
    });
    let line = if ns == "default" {
        format!("attach-extra {netns} {ifname} {ip} {bridge} {gateway}")
    } else {
        format!("attach-extra {netns} {ifname} {ip} {bridge} {gateway} {ns}")
    };
    if let Err(e) = control_send(&line) {
        if may_restore_lease(&e, &format!("detach-extra {netns} {ifname}")) {
            restore_lease(&prefix, id, previous_lease);
        }
        return Err(e);
    }
    Ok((ifname, ip))
}

/// **Limits the bandwidth of a RUNNING container** (rootless, live):
/// asks the holder for the shaping on the infra-side veth (`vh<fnv>`). `rate_bit` in
/// bit/s, `burst_bytes` in bytes. Idempotent.
pub fn set_net_rate(id: &str, rate_bit: u64, burst_bytes: u64) -> Result<()> {
    let vh = vh_name(&netns_name(id));
    control_send(&format!("netrate {vh} {rate_bit} {burst_bytes}"))
}

/// **Removes the bandwidth limit** of a container (rootless). Best-effort.
pub fn clear_net_rate(id: &str) {
    let vh = vh_name(&netns_name(id));
    let _ = control_send(&format!("netrate-clear {vh}"));
}

/// **Detaches a container from an additional network** (live multi-homing): asks the
/// holder to remove the extra `veth` and frees the IP lease on that network. `ip` is the
/// container's IP on the additional network (from the `ExtraNet` record). Best-effort.
pub fn detach_extra_container(id: &str, idx: u32, ip: &str) {
    detach_extra_container_keep_lease(id, idx, ip);
    crate::ipam::release(&crate::ipam::key_for_ip(ip), id); // frees the extra network's lease
}

/// [`detach_extra_container`] for a `stop`: the wire goes, the lease stays — see
/// [`detach_container_keep_lease`].
pub fn detach_extra_container_keep_lease(id: &str, idx: u32, ip: &str) {
    let netns = netns_name(id);
    let ifname = format!("eth{idx}");
    let _ = control_send(&format!("detach-extra {netns} {ifname}"));
    let _ = control_send(&format!("nsleave {ip}"));
    // The holder forgets the recorded IPv6 on `nsleave`; this covers a holder
    // that did not answer (best-effort), so no record outlives the attach.
    forget_v6(ip);
}

/// **Detaches a container from the ingress**: clears the firewall (on its `ip`), asks the
/// holder for the `detach` and lowers the ref-count (tears down the infra on the last),
/// and frees the lease. For a container that is GOING AWAY (`rm`, a `run` that failed);
/// a `stop` uses [`detach_container_keep_lease`]. Best-effort.
pub fn detach_container(id: &str, ip: &str) {
    detach_container_keep_lease(id, ip);
    crate::ipam::release(&crate::ipam::key_for_ip(ip), id); // frees the IP lease
}

/// The dataplane half of [`detach_container`]: the container leaves the wire
/// and the ref-count, and KEEPS its lease.
///
/// This is what a `stop` means. The lease belongs to the container for as long
/// as the container exists, and everything keyed on its address outlives a
/// stop — the record's `ip`, a DNS name, a `Dependency` or an access rule
/// written against it, the address a client has cached. `stop` used to free it,
/// so a `start` after anyone else's attach could come back on a DIFFERENT
/// address: the very move [`restore_lease`] exists to prevent on a failed
/// re-attach, done on purpose on every stop. `rm` frees it.
pub fn detach_container_keep_lease(id: &str, ip: &str) {
    let netns = netns_name(id);
    let _ = control_send(&format!("unfirewall {ip}"));
    let _ = control_send(&format!("detach {netns}"));
    let _ = control_send(&format!("nsleave {ip}"));
    // After `nsleave`, which reads the record to take the address out of the
    // v6 sets: covers a holder that did not answer.
    forget_v6(ip);
    release(id); // removes the ref marker (teardown when it becomes empty)
                 // macvlan/ipvlan containers never went through the holder (their netns
                 // and sub-interface were realized directly), so the `detach` above does
                 // not reach them. Tear that down here — idempotent, and confined to the
                 // rootful host where a LAN container can exist at all.
    if crate::lan::can_realize() {
        let _ = crate::lan::realize_detach(&netns);
    }
}

/// **Applies a container's parameterizable firewall AT THE INGRESS** (the only place,
/// via the bind): translates the `ContainerFw` (the same one persisted in the record, v0.1.93) to
/// the `dlxing`'s `fw<hash>` chain, keyed by the container's `ip` on its network.
///
/// Covers only the PRIMARY IP — see [`apply_firewall_all`] for a multi-homed container.
/// Kept because most callers have a single IP in hand and the wire line stays identical.
pub fn apply_firewall(id: &str, ip: &str, fw: &delonix_model::records::ContainerFw) -> Result<()> {
    apply_firewall_all(id, std::slice::from_ref(&ip), fw)
}

/// Like [`apply_firewall`], but governs EVERY IP the container holds (primary first, then
/// one per additional network). A multi-homed container used to be firewalled on its
/// primary address only, so `ingress`/`egress`/`Dependency`/namespace rules were all
/// bypassable by talking to it over a second network — reproduced live before the fix.
///
/// With a single IP the control line is byte-identical to the old one, so an older
/// holder keeps working for the (overwhelmingly common) single-homed case; only the
/// comma-separated multi-IP form needs the newer holder.
pub fn apply_firewall_all(
    id: &str,
    ips: &[&str],
    fw: &delonix_model::records::ContainerFw,
) -> Result<()> {
    if ips.is_empty() {
        return Err(Error::FirewallNoIp("apply_firewall: no IP given".into()));
    }
    // Also checked by the holder; checking here too is what protects a node whose
    // holder predates the refusal and would still skip the bad rule.
    validate_container_fw(fw)?;
    // An egress rule written into an old single-chain dispatch is void (P0-1): the
    // dispatch is brought current before any rule is sent.
    ensure_fw_dispatch_current()?;
    let json = serde_json::to_vec(fw).map_err(|e| Error::FirewallEncodeFailed(e.to_string()))?;
    control_send(&format!(
        "firewall {} {} {}",
        netns_name(id),
        ips.join(","),
        hex_encode(&json)
    ))
}

/// Sets the GLOBAL egress policy of the single ingress (via the holder, in the infra
/// netns). `deny` blocks all egress to the Internet; `allow` restores the default
/// (egress allowed). Idempotent.
pub fn set_egress_policy(deny: bool) -> Result<()> {
    control_send(&format!("egress {}", if deny { "deny" } else { "allow" }))
}

/// Like [`set_egress_policy`], but ONLY for the bridge `<bridge>` (per-network /
/// per-workspace egress). Doesn't affect the other networks.
pub fn set_egress_policy_net(bridge: &str, deny: bool) -> Result<()> {
    control_send(&format!(
        "egress-net {} {}",
        bridge,
        if deny { "deny" } else { "allow" }
    ))
}

/// NET-A — ALLOWLIST-mode egress for the bridge `<bridge>`: denies all egress→
/// Internet EXCEPT DNS (53) and the given `cidrs` (comma-separated list,
/// no spaces). It's the "deny everything except X" that was missing (`set_egress_policy_net`
/// is only a denylist). The CIDRs are validated (`fw_src_ok`) in the holder — anti-injection.
pub fn set_egress_policy_net_allowlist(bridge: &str, cidrs: &[&str]) -> Result<()> {
    control_send(&format!(
        "egress-net {} allowlist:{}",
        bridge,
        cidrs.join(",")
    ))
}

/// Egress by HOSTNAME: only lets the bridge egress to the IPs that resolve to
/// `<suffix>` (or `*.<suffix>`), learned live from the DNS responses. Denies the
/// rest (except DNS). Calling more than once adds hostnames to the allowlist.
pub fn set_egress_host(bridge: &str, suffix: &str) -> Result<()> {
    control_send(&format!("egress-host {bridge} {suffix}"))
}

/// Takes one hostname off the bridge's allowlist. With the last one gone the
/// network stays closed: `egress-net allow` is what opens it.
pub fn remove_egress_host(bridge: &str, suffix: &str) -> Result<()> {
    control_send(&format!("egress-host-rm {bridge} {suffix}"))
}

/// Enables/updates the L4 DDoS protection (per-source rate-limit + ct-count). `conn_rate`
/// = new connections/second per IP; `conn_max` = concurrent connections per IP.
/// best-effort in the holder (degrades if the kernel doesn't support it). See `do_l4guard`.
pub fn set_l4_guard(conn_rate: u32, conn_max: u32) -> Result<()> {
    control_send(&format!("l4guard {conn_rate} {conn_max}"))
}

/// Removes the L4 DDoS protection (idempotent).
pub fn clear_l4_guard() -> Result<()> {
    control_send("l4guard-clear")
}

/// The L4 DDoS guard's live rules, with their counters — `(rule text without
/// the counter values, packets, bytes)`. Empty means the guard is not active
/// (either never set, or degraded because the kernel does not support `meter`
/// — [`set_l4_guard`] cannot tell those two apart, and neither can this: an
/// operator asking "is it on" only cares whether traffic is actually being
/// governed, not why not).
///
/// An `Err` here means "could not ask" (holder unreachable/too old), never
/// "the guard is off" — same discipline as [`network_routes_live`].
pub fn l4_guard_status() -> Result<Vec<(String, u64, u64)>> {
    let body = control_query("l4guard-show")?;
    let listing = hex_decode(body.trim())
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(|| Error::Command {
            context: "l4guard",
            message: "could not decode the holder's reply".to_string(),
        })?;
    Ok(parse_fw_counters(&listing))
}

/// Brings the node's WireGuard tunnel to exactly `want`, in the infra netns
/// (ADR-0154). The private key goes via the control socket (0600 +
/// SO_PEERCRED = only the engine's uid). See [`crate::wg::sync`].
pub fn sync_tunnel(private_key: &str, want: &crate::overlay::Tunnel) -> Result<()> {
    let (addrs, peers) = want.encode();
    let line = format!("wg-sync {OVERLAY_WG_PORT} {private_key} {addrs} {peers}");
    if line.len() as u64 >= CONTROL_LINE_MAX {
        return Err(Error::InvalidOverlayPeer(format!(
            "{} peers do not fit in one request to the network holder",
            want.peers.len()
        )));
    }
    control_send(&line).map_err(|e| match e.to_string() {
        old if old.contains("invalid control command") => Error::Command {
            context: "overlay tunnel",
            message: "the network control plane of this node was started by an older version: \
                      find its pid with `delonix net netns status`, end it, and run \
                      `delonix net netns up` — running workloads keep their network"
                .into(),
        },
        _ => e,
    })
}

/// The node-wide UDP port WireGuard listens on for every encrypted overlay (one
/// WG interface per node, [`crate::overlay::TUNNEL_IFACE`]). The VXLAN (4789) rides INSIDE
/// this tunnel, so only this one port needs to cross the real network.
pub const OVERLAY_WG_PORT: u16 = 51820;

/// Forwards the node's UDP WireGuard port INTO the holder's slirp netns, so an
/// overlay PEER on another node can reach this node's WireGuard endpoint — the
/// fix for ADR-0084.
///
/// The encrypted overlay realizes WireGuard and the VXLAN uplink INSIDE the
/// rootless holder, which reaches the outside only through slirp4netns (NAT out,
/// no inbound). Without a hostfwd nothing on the node's real interface answers on
/// 51820: measured on two real nodes (2 VMs, routable, keys exchanged), `ss`
/// showed nothing on 51820 and the forwarding was 100% loss — the peer's WG
/// handshake hit a closed port and the tunnel never came up. This forwards
/// `<node>:51820/udp` to the holder's slirp address, where WireGuard listens.
///
/// Bound to `0.0.0.0` ON PURPOSE (unlike a published container port, which
/// defaults to loopback): an overlay is cross-node by definition, and the tunnel
/// is authenticated+encrypted by WireGuard — exposing the UDP port is the point.
///
/// Idempotent: one WG interface per node is SHARED by every overlay, so a second
/// overlay finds 51820 already bound (the slirp refuses a duplicate on the same
/// address) and skips. The busy-port guard turns that into success instead of the
/// slirp's opaque `add_hostfwd failed`, which cannot tell a duplicate from a real
/// failure. No teardown is wired: the hostfwd belongs to the slirp process and
/// dies with it when the holder is torn down (`net netns down` / last network
/// gone), so it never outlives the overlays it serves.
pub fn set_overlay_wg_hostfwd() -> Result<()> {
    if crate::host_port_busy("0.0.0.0", OVERLAY_WG_PORT, crate::Proto::Udp) {
        return Ok(());
    }
    let port = OVERLAY_WG_PORT.to_string();
    crate::slirp_add_hostfwd(&slirp_sock_path(), &port, &port, "udp", Some("0.0.0.0"))
}

/// **Realizes an overlay network's VXLAN uplink** in the infra netns: bridge +
/// VXLAN device (`<dev>`/`<vni>`) + peers' FDB (`dsts` = `wg_ip` if encrypted,
/// otherwise `node_ip`). The gateway aligns the subnet to the one decided by the `NetworkStore`.
/// Requires the holder up (`ensure_up` first). Idempotent. See `do_vxlan`.
pub fn set_vxlan(dev: &str, vni: u32, bridge: &str, gateway: &str, dsts: &[String]) -> Result<()> {
    // Validates the destinations HERE, BEFORE interpolating them into the control-socket line
    // (the audit's valid_* discipline — validate before the `format!`/socket, not only
    // holder-side): a dst with a space/newline would malform the line or attempt
    // smuggling a 2nd command. `do_vxlan` re-validates, but this is the boundary.
    if let Some(bad) = dsts.iter().find(|d| !valid_fdb_dst(d)) {
        return Err(Error::InvalidFdbDst(format!(
            "invalid overlay peer destination: {bad:?} (IPs only)"
        )));
    }
    // CSV in a single token (the control-loop does `split_whitespace`); `-` = no peers.
    let csv = if dsts.is_empty() {
        "-".to_string()
    } else {
        dsts.join(",")
    };
    control_send(&format!("vxlan {dev} {vni} {bridge} {gateway} {csv}"))
}

/// **Drops one peer's FDB entry** from an overlay's VXLAN uplink.
///
/// [`set_vxlan`] only ever SEEDS — it adds what is missing and never removes —
/// so a peer taken out of the manifest stayed in the FDB and kept receiving this
/// node's flooded traffic. This is the missing half.
///
/// Validated at the boundary, before the `format!`, for the reason `set_vxlan`
/// states above: this is where a value with a space would malform the line.
pub fn del_vxlan_peer(dev: &str, dst: &str) -> Result<()> {
    if !valid_fdb_dst(dst) {
        return Err(Error::InvalidFdbDst(format!(
            "invalid overlay peer destination: {dst:?} (IPs only)"
        )));
    }
    control_send(&format!("vxlan-peer-del {dev} {dst}"))
}

/// Removes a container's firewall from the ingress (best-effort).
pub fn clear_firewall(ip: &str) {
    // Not silent (#1030): a holder that could not remove the chain says why, and
    // the reason lands in the log instead of a clear that only looked done.
    if let Err(e) = control_send(&format!("unfirewall {ip}")) {
        tracing::warn!(ip, error = %e, "the holder did not remove the firewall");
    }
}

// ---- VMs on the ingress (QEMU/KVM) ------------------------------------------

/// Name of a VM's `tap` (deterministic, <= 15 chars).
pub fn vm_tap_name(vm: &str) -> String {
    format!("vt{:08x}", crate::fnv32(vm))
}

/// FNV-1a hash of a name (to derive a deterministic MAC, etc.).
pub fn name_hash(s: &str) -> u32 {
    crate::fnv32(s)
}

/// **Attaches a VM to the ingress**: ensures the infra is up (ref-count++), resolves the network
/// and asks the holder for a `tap` on that network's bridge (with DHCP). Returns the tap name
/// (which QEMU uses). The guest gets an IP via DHCP (the network's pool; gateway = ingress).
/// The `vmtap` control line for a VM attach.
///
/// The 6-token form (address + namespace key) whenever the VM has a lease —
/// the `default` namespace INCLUDED. The holder only puts a VM's address in
/// `@dlxall` and its namespace set from that form, and the cross-namespace
/// drop matches `ip saddr @dlxall ct state new`: a `default` VM outside the
/// set read as the gateway and opened new connections into every tenant
/// namespace, which a `default` CONTAINER cannot (2026-12-02 production
/// review, H9; AGENTS.md said this was done, and it was not). The token for
/// `default` is `"default"`, exactly what a `default` container's attach
/// joins. The 4-token form is kept only when no lease can be derived, where
/// there is no address to register; the holder has accepted 6 tokens since
/// v0.40.0.
fn vmtap_line(tap: &str, bridge: &str, gateway: &str, ip: Option<&str>, namespace: &str) -> String {
    match ip {
        None => format!("vmtap {tap} {bridge} {gateway}"),
        Some(ip) => format!(
            "vmtap {tap} {bridge} {gateway} {ip} {}",
            namespace_isolation_key(namespace)
        ),
    }
}

/// Refuses a namespaced VM whose address cannot be derived — before anything is
/// attached.
///
/// The address the guest WILL get is what both halves of the isolation are keyed
/// on: the membership in `@dlxall`/`@dlxns_<ns>` and the VM's own chain. On a
/// network with a CIDR prefix [`dhcp_lease_ip`] has no answer (and the holder's
/// DHCP does not serve such a network either), so the attach used to go ahead
/// with the 4-token `vmtap` line and NO chain: a VM of `teamA` reachable from
/// every namespace, reported as attached (NaaS S1 review, A3). The `default`
/// namespace has nothing to isolate and keeps working as before.
fn vm_isolation_derivable(
    net: &str,
    prefix: &str,
    namespace: &str,
    lease: Option<&str>,
) -> Result<()> {
    if namespace == "default" || lease.is_some() {
        return Ok(());
    }
    Err(Error::SubnetNotSupported(format!(
        "network '{net}' ({prefix}) gives a VM no address the engine can derive, so a VM in \
         namespace '{namespace}' cannot be isolated on it — its prefix has no VM DHCP pool; use \
         another network, or the `default` namespace"
    )))
}

/// `mac` is the guest's MAC (deterministic from the VM name — see
/// `delonix_vm::mac_for`) and `namespace` its logical isolation namespace.
/// Together they are what makes a VM a first-class citizen of the namespace
/// model: [`dhcp_lease_ip`] turns them into the address the guest WILL get, so
/// the membership (in the holder) and the chain (here) can both be installed
/// now rather than after a lease nobody watches for.
/// The `spoofbind` control line for a VM tap. Pure, so the form is tested.
///
/// `pin_mac` is false only for a VM whose node policy granted the MAC opt-out
/// (ADR-0121 D1): the line then carries `-`, which keeps the tap in `@ports`
/// — the IPv4, ARP and IPv6 source pins still apply — and out of `@macports`.
/// Without a pinned MAC there is no link-local to derive either, so that tap
/// keeps the table's open `fe80::/10` rule: the cost the grant accepts.
fn spoofbind_line(tap: &str, ip: &str, mac: &str, pin_mac: bool) -> String {
    let mac = mac.to_ascii_lowercase();
    let mac = if pin_mac && control_mac_ok(&mac) {
        mac
    } else {
        "-".to_string()
    };
    format!("spoofbind {tap} {ip} {mac}")
}

/// The `spoofallowtap` control line: replaces the authorised source prefixes
/// of a VM tap (none = `-`). ADR-0121 D2. Pure, so the form is tested.
fn spoofallowtap_line(tap: &str, cidrs: &[String]) -> String {
    let list = if cidrs.is_empty() {
        "-".to_string()
    } else {
        cidrs.join(",")
    };
    format!("spoofallowtap {tap} {list}")
}

/// A control plane that does not know a verb answers with this text; an older
/// binary is the only way to get it for a verb this one sends.
fn is_unknown_verb(e: &Error) -> bool {
    e.to_string().contains("invalid control command")
}

/// Replaces the source prefixes the container attached as `netns` may use on
/// its primary interface, beyond its own address (empty = none). The engine
/// calls it for a Kind node's own PodCIDR; nothing else reaches it unless the
/// node policy authorised it. Validated again by the holder.
pub fn spoof_allow(netns: &str, cidrs: &[String]) -> Result<()> {
    for c in cidrs {
        if !control_ipv4_cidr_ok(c) {
            return Err(Error::InvalidControlCommand(format!(
                "authorised source prefix {c:?} is not a.b.c.d/len"
            )));
        }
    }
    let list = if cidrs.is_empty() {
        "-".to_string()
    } else {
        cidrs.join(",")
    };
    tolerate_old_control(control_send(&format!(
        "spoofallow {} {list}",
        netns_name(netns)
    )))
}

/// Switches anti-spoofing OFF for the container attached as `netns`: its port
/// leaves the pinned sets, so any source and MAC pass. The engine reaches it
/// only for a container whose node policy granted `allowSourceCheckOptOut`.
pub fn spoof_off(netns: &str) -> Result<()> {
    tolerate_old_control(control_send(&format!("spoofoff {}", netns_name(netns))))
}

/// A control plane started by an older binary does not know the anti-spoofing
/// verbs — and it does not filter spoofed sources at all, so an override has
/// nothing to change there. Answering with an error would fail a `start` of a
/// Kind node after an in-place upgrade; this says it instead.
fn tolerate_old_control(r: Result<()>) -> Result<()> {
    match r {
        Err(e) if is_unknown_verb(&e) => {
            tracing::warn!(
                "this node's network control plane predates bridge anti-spoofing; \
                 run `delonix net netns down` then `up` to enable it"
            );
            Ok(())
        }
        other => other,
    }
}

/// `pin_mac` false and `prefixes` non-empty are the ADR-0121 grants, which the
/// caller has already checked against the node policy: the tap leaves the MAC
/// pin, and/or may use those source prefixes beyond its own address.
pub fn vm_attach(
    vm: &str,
    net: &str,
    mac: &str,
    namespace: &str,
    pin_mac: bool,
    prefixes: &[String],
) -> Result<String> {
    // `bridge_addr`, deliberately, and it is worth saying why it is not the
    // declared gateway: a VM gets address, mask and router from OUR DHCP server
    // (`dhcp_serve`), which hands out the address derived from the prefix. This
    // token only ever reaches `ensure_net_bridge` as its no-`NetDef` fallback,
    // so sending the declared one here would claim a redirection the guest never
    // receives. **KNOWN GAP**: on a network with a declared gateway, containers
    // route via the appliance and VMs still route via the engine — closing it
    // means teaching `dhcp_serve` the declared value, which is where it belongs.
    let NetPlan {
        bridge,
        prefix,
        bridge_addr: gateway,
        ..
    } = resolve_net(net)?;
    // Ref key `vm-<name>` — its own namespace, distinct from the container ids
    // and the `cri-*` pods; the `prune` reaper preserves the `vm-*` (managed by
    // another store) just like the `cri-*`.
    let owner = format!("vm-{vm}");
    let lease = dhcp_lease_ip(&prefix, mac);
    vm_isolation_derivable(net, &prefix, namespace, lease.as_deref())?;
    // The DHCP address goes into the IPAM under the same `vm-<name>` key as the
    // ref marker (so the reaper's liveness — `attached_refs` — covers it): it is
    // what makes two VMs whose MACs hash onto one address a refusal here rather
    // than two guests answering ARP for one IP, and what shows a VM's address in
    // `network ipam ls`.
    let previous_lease = crate::ipam::lookup(&prefix, &owner);
    if let Some(ip) = &lease {
        crate::ipam::reserve_vm_dhcp(&prefix, &owner, ip)?;
    }
    if let Err(e) = acquire(&owner) {
        restore_lease(&prefix, &owner, previous_lease);
        return Err(e);
    }
    let tap = vm_tap_name(vm);
    let line = vmtap_line(&tap, &bridge, &gateway, lease.as_deref(), namespace);
    if let Err(e) = control_send(&line) {
        release(&owner);
        if may_restore_lease(&e, &format!("vmtapdel {tap}")) {
            restore_lease(&prefix, &owner, previous_lease);
        }
        return Err(e);
    }
    // Anti-spoofing for EVERY VM with a lease, the default namespace included
    // (the short `vmtap` line carries no address, so the holder cannot do it
    // there). A guest kernel is not ours: without this pin it can put any
    // source or MAC on the wire. See `SPOOF_TABLE`.
    if let Some(ip) = &lease {
        let mut pinned = true;
        if let Err(e) = control_send(&spoofbind_line(&tap, ip, mac, pin_mac)) {
            if is_unknown_verb(&e) {
                // A control plane started by an older binary: it never filtered
                // spoofed sources either, so the VM is no worse off than before
                // this release — but say it, with the way out.
                pinned = false;
                tracing::warn!(
                    vm,
                    "this node's network control plane predates bridge anti-spoofing; \
                     run `delonix net netns down` then `up` to enable it"
                );
            } else {
                vm_detach(vm, Some(ip));
                return Err(e);
            }
        }
        // ADR-0121 D2: the prefixes the node policy granted this tap. Sent only
        // when there are some, so a VM without the grant sends exactly the lines
        // it always did.
        if !prefixes.is_empty() {
            if let Err(e) = control_send(&spoofallowtap_line(&tap, prefixes)) {
                // A control plane that does not filter at all (`pinned` false)
                // drops nothing the prefixes would let through. One that pins
                // the tap but predates this verb WOULD drop the nested guests'
                // frames, so that is a refusal, with the way out — never a VM
                // reported attached while its grant is silently missing.
                if !is_unknown_verb(&e) || pinned {
                    vm_detach(vm, Some(ip));
                    return Err(if is_unknown_verb(&e) {
                        Error::Engine(delonix_model::Error::Unavailable(format!(
                            "VM '{vm}': this node's network control plane predates per-VM \
                             source prefixes (ADR-0121); run `delonix net netns down` then \
                             `up`, then start the VM again"
                        )))
                    } else {
                        e
                    });
                }
            }
        }
    }
    // The chain is what actually DROPS cross-namespace traffic; the set
    // membership above only makes the VM visible to everyone else's rules. A
    // VM with membership and no chain is exactly the half-wired state pods were
    // found in — reachable from another namespace while looking isolated.
    if namespace != "default" {
        if let Some(ip) = &lease {
            let fw = delonix_model::records::ContainerFw {
                enabled: true,
                namespace: namespace.to_string(),
                ..Default::default()
            };
            // A refused chain undoes the whole attach. The `?` used to return with
            // the tap on the bridge, the address in the namespace sets and the
            // `vm-<name>` ref marker held — a VM that never booted keeping the
            // holder up and a tap nobody would delete, until a `system prune`.
            if let Err(e) = apply_firewall(&format!("vm-{vm}"), ip, &fw) {
                vm_detach(vm, Some(ip));
                return Err(e);
            }
        }
    }
    Ok(tap)
}

/// **Detaches a VM from the ingress**: removes the `tap`, drops its firewall chain
/// and lowers the ref-count. Best-effort.
///
/// `ip` is the VM's SDN address when the caller knows it (from the record, or
/// recomputed with [`dhcp_lease_ip`]); `None` skips the firewall teardown, which
/// is right for the orphan-cleanup path where there is no record to trust.
pub fn vm_detach(vm: &str, ip: Option<&str>) {
    let owner = format!("vm-{vm}");
    if let Some(ip) = ip {
        clear_firewall(ip);
        // The membership `vmtap` gave the address in `@dlxall`/`@dlxns_*`. Nothing
        // took it back, so every VM that ever ran in a namespace stayed a member —
        // the container detach already sends this line for the same reason.
        let _ = control_send(&format!("nsleave {ip}"));
    }
    let _ = control_send(&format!("vmtapdel {}", vm_tap_name(vm)));
    match ip {
        Some(ip) => {
            let key = crate::ipam::key_for_ip(ip);
            // Held until the VM is removed ([`vm_forget`]).
            if !crate::ipam::has_node_ranges(&key) {
                crate::ipam::release(&key, &owner);
            }
        }
        // No address to find the network by (the orphan cleanup): every registry.
        None => crate::ipam::release_everywhere(&owner),
    }
    release(&owner);
}

/// The MAC the NIC of VM `vm` must carry on network `net`, when that network is
/// shared with other nodes: its address is leased here, before the guest exists,
/// and the MAC comes from the address (ADR-0154 D4). `None` on any other network.
/// The primary NIC of a VM always gets the same answer; an `extra` one a new one.
pub fn vm_guest_mac(vm: &str, net: &str, extra: bool) -> Result<Option<String>> {
    let root = base_root();
    if !root.join("networks").is_dir() {
        return Ok(None);
    }
    let prefix = match crate::NetworkStore::open(&root)?.get(net) {
        Ok(n) if !n.node_ranges.is_empty() => n.prefix,
        Ok(_) => return Ok(None),
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    let mac = |ip: &str| crate::vm_mac_of_ip(ip).unwrap_or_default();
    let ip = if extra {
        crate::ipam::allocate_named(&prefix, |ip| {
            format!(
                "vm-{}",
                delonix_compute::ports::extra_nic_owner(vm, &mac(ip))
            )
        })?
    } else {
        crate::ipam::allocate(&prefix, &format!("vm-{vm}"))?
    };
    Ok(Some(mac(&ip)))
}

/// Gives back every address the removed VM (or NIC) `vm` still holds.
pub fn vm_forget(vm: &str) {
    crate::ipam::release_vm(&format!("vm-{vm}"));
}

/// `argv` to run a process (QEMU) INSIDE the holder's infra netns
/// (where the bridges and taps live). `None` if the infra isn't up.
pub fn infra_join_argv() -> Option<Vec<String>> {
    let holder = read_pid_verified(PidKind::Pin, &holder_pid_path())?;
    Some(vec![
        "nsenter".into(),
        "-t".into(),
        holder.to_string(),
        "-U".into(),
        "-m".into(),
        "-n".into(),
        "--preserve-credentials".into(),
        "--".into(),
    ])
}

/// Like [`infra_join_argv`] but WITHOUT the holder's mount namespace: its user
/// and net namespaces only. For a client that needs the infra network and
/// nothing of the holder's filesystem view — `vm ssh`. In the holder's mount
/// namespace the caller's ssh-agent socket (`$SSH_AUTH_SOCK`, under
/// `/run/user/<uid>`) does not exist, so `ssh` could not reach the agent: measured,
/// `ssh_get_authentication_socket: No such file or directory` with `-m`, «agent
/// returned 2 keys» without it. `None` if the holder is down.
pub fn infra_join_net_argv() -> Option<Vec<String>> {
    read_pid_verified(PidKind::Pin, &holder_pid_path()).map(join_net_argv)
}

/// [`infra_join_net_argv`]'s shape for a holder `pid`: pure, so the absence of
/// `-m` is a tested fact and not a comment.
fn join_net_argv(pid: i32) -> Vec<String> {
    vec![
        "nsenter".into(),
        "-t".into(),
        pid.to_string(),
        "-U".into(),
        "-n".into(),
        "--preserve-credentials".into(),
        "--".into(),
    ]
}

/// Like [`infra_join_argv`] but enters ONLY the net namespace (`-n`), keeping the
/// caller's user namespace and its init-ns capabilities. This is what a
/// privileged caller (root/`CAP_BPF`) needs to load an eBPF program into the
/// infra netns: entering the holder's userns (`-U`) would namespace the caps
/// away and the `bpf()` syscall would be refused. `None` if the holder is down.
pub fn infra_netns_argv() -> Option<Vec<String>> {
    let holder = read_pid_verified(PidKind::Pin, &holder_pid_path())?;
    Some(vec![
        "nsenter".into(),
        "-t".into(),
        holder.to_string(),
        "-n".into(),
        "--".into(),
    ])
}

/// Discovers the IP of a MAC on the infra network — via the `neigh` (ARP) table INSIDE the
/// holder's netns (immediate, unlike the udhcpd's leasefile that is only written
/// periodically). Used to report the IP that DHCP assigned to a VM/client.
/// `_net` kept for signature compatibility. `None` if the MAC hasn't yet
/// appeared in the table (guest booting).
pub fn dhcp_ip_for_mac(net: &str, mac: &str) -> Option<String> {
    // A VM's IP is DETERMINISTIC from the MAC: the native DHCP server
    // (`dhcp_serve`) assigns `<prefix>.254.<10 + fnv32(mac)%240>`. It's computed
    // directly with the SAME formula, instead of reading `ip neigh` — which only shows
    // the IP after recent ARP and gave `<none>` for a live but silent VM
    // (the real reported case). This is the IP the VM gets from DHCP, available
    // as soon as it exists, and the right one for SSH.
    let prefix = resolve_net(net).ok()?.prefix;
    dhcp_lease_ip(&prefix, mac)
}

/// Whether the guest at `ip` ANSWERS on the SDN — asked from INSIDE the
/// holder's netns, which is the only place that network exists.
///
/// Why this has to exist: [`dhcp_ip_for_mac`] does not observe an address, it
/// COMPUTES one, and it can do so before the guest has executed a single
/// instruction. So "the record has an IP" becomes true a fraction of a second
/// after `create` and says nothing whatsoever about the guest — a lease that
/// was PREDICTED is not a VM that is ALIVE. Same class as the ones already
/// catalogued in AGENTS.md: a socket file is not a listener, a pidfile is not
/// reachability, `container.userns` is not "in a different userns".
///
/// The probe is ARP and not ICMP on purpose: it needs no cooperation from the
/// guest's firewall (an appliance that drops pings still has to answer ARP for
/// its own address, or it could not use the network at all), and iproute2 is
/// already a hard dependency of this engine where `ping` is not. `nud probe`
/// makes the kernel solicit the address and settle on `REACHABLE` or `FAILED`;
/// on `FAILED` the entry is re-armed, because "not yet" is the normal answer
/// while a guest is still booting.
///
/// `None` means the question could not be ASKED (holder down, unknown network,
/// no `nsenter`/`ip`) — which is NOT `Some(false)`, and a caller must report
/// neither reachable nor unreachable for it.
pub fn sdn_reachable(net: &str, ip: &str, mac: &str, timeout: std::time::Duration) -> Option<bool> {
    let bridge = resolve_net(net).ok()?.bridge;
    let holder = read_pid_verified(PidKind::Pin, &holder_pid_path())?;
    // `-m` as well as `-U -n`, as everywhere else that reaches into the holder:
    // the netns is entered through the holder's own user namespace, where this
    // uid maps to 0 and therefore has CAP_NET_ADMIN over that netns.
    let join = |args: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = [
            "-t",
            &holder.to_string(),
            "-U",
            "-m",
            "-n",
            "--preserve-credentials",
            "--",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        v.extend(args.iter().map(|s| s.to_string()));
        v
    };
    let arm = || -> Option<()> {
        let a = join(&[
            "ip", "neigh", "replace", ip, "lladdr", mac, "dev", &bridge, "nud", "probe",
        ]);
        // `status()` and not `capture()`: this command prints nothing, so its
        // exit code is the only signal there is — and a missing `nsenter`/`ip`
        // has to answer "cannot ask" rather than "not reachable".
        Command::new("nsenter")
            .args(&a)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
            .filter(|s| s.success())
            .map(|_| ())
    };
    arm()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let a = join(&["ip", "-4", "neigh", "show", ip, "dev", &bridge]);
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        // The OUTPUT is what gets read, never the `Result`: `capture` is
        // lenient by design and returns `Ok` for a command that failed.
        let out = crate::capture("nsenter", &refs).unwrap_or_default();
        if out.contains("REACHABLE") {
            return Some(true);
        }
        if std::time::Instant::now() >= deadline {
            return Some(false);
        }
        if out.contains("FAILED") || out.trim().is_empty() {
            let _ = arm();
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

/// **Publishes a port through the ingress** (the container's bind): `add_hostfwd` on the
/// single slirp (host → tap0) + DNAT on the `pre` chain (tap0 → container). `spec` is
/// `hostPort:contPort[/tcp|udp]`. This is WHERE the ingress firewall's parameterizable
/// rules live (next increment: allow/deny per port/CIDR on the same
/// surface).
pub fn publish_port(cip: &str, spec: &str) -> Result<()> {
    let (host_addr, host_port, cont_port, proto) = crate::parse_publish_addr(spec)?;
    // host → tap0:host_port (the single slirp; guest_port == host_port).
    crate::slirp_add_hostfwd(
        &slirp_sock_path(),
        &host_port,
        &host_port,
        &proto,
        host_addr.as_deref(),
    )?;
    // Whatever DNAT this port and protocol still carry goes first. The holder
    // APPENDS (`nft add rule`), and the first matching rule in `pre` wins: a
    // leftover from a publication that was never unpublished — a node killed
    // and reaped, or a hostfwd taken away by `unpublish_api_port` or
    // `reap_orphan_hostfwds`, which speak only to the slirp — stays IN FRONT
    // of the new one and sends every connection to an address nobody holds.
    // The slirp accepts the TCP connection on the host and the SYN inside dies,
    // so the client sees a connection that opens and then never answers.
    //
    // Measured 2026-12-07: a freshly created kind cluster's apiserver port
    // accepted TCP and timed out the TLS handshake until a stop/start, whose
    // unpublish took both rules away. Reproduced with a container: an orphan
    // `tcp dport 36999` rule ahead of a new `-p 36999:8080` made `curl` on the
    // host time out while the container answered on its own address.
    //
    // Safe to remove: the `add_hostfwd` above just succeeded, so the host port
    // was not published by anyone else, and with `guest_port == host_port` a
    // port carries at most one meaningful DNAT per protocol. The per-proto form
    // keeps a `udp` publication on the same number untouched.
    let [clear, publish] = publish_control_lines(&proto, &host_port, cip, &cont_port);
    let _ = control_send(&clear);
    // tap0:host_port → container:cont_port (DNAT in the infra netns, via the holder).
    //
    // If the DNAT is refused, the hostfwd above has to go with it. It used to stay:
    // the caller got an error and no record, and the host port stayed LISTENING in
    // the shared slirp with nothing behind it and nobody who would ever remove it —
    // the same orphan `wire_network`'s rollback left (see there). A successful `add_hostfwd` means the bind was ours — the slirp refuses a
    // second one on the same address — so removing that exact entry never takes
    // another publication with it.
    if let Err(e) = control_send(&publish) {
        slirp_remove_hostfwd_exact(
            &slirp_sock_path(),
            &host_port,
            &proto,
            &crate::publish_bind_addr(host_addr.as_deref()),
        );
        return Err(e);
    }
    Ok(())
}

/// The two lines [`publish_port`] sends the holder, in the order it sends them:
/// first the removal of whatever DNAT `host_port`/`proto` still carries, then
/// the new one. Apart so the order — the whole fix — has a test of its own.
fn publish_control_lines(proto: &str, host_port: &str, cip: &str, cont_port: &str) -> [String; 2] {
    [
        format!("unpublish {host_port} {proto}"),
        format!("publish {proto} {host_port} {cip} {cont_port}"),
    ]
}

// REMOVED: `publish_port_allow` / the `publish-allow` control verb — a pre-DNAT
// source allowlist for a published port.
//
// Removed as REDUNDANT, not as impossible. The per-container chain already filters a
// published port by source and does it correctly (`ingress allow <c> <port> --from
// <cidr>`, validated end to end against a real remote client), because the client
// address survives the hostfwd for every routable source — see `crate::SLIRP_GW`. A
// second, parallel mechanism for the same job, sitting in a different chain with
// different precedence, is how two answers to one question start disagreeing.
//
// It also had zero callers since the day it was written: the trap this codebase has
// been bitten by three times (`mount_live`, `set_net_rate`, `update_limits`) — public,
// dead, mutating shared state, with the latent bug waiting for the first real caller.

/// Removes a `host_port`'s publication: takes the `add_hostfwd` out of the slirp and the DNAT
/// out of the `pre` chain. Best-effort.
pub fn unpublish_port(host_port: &str) {
    unpublish_port_proto(host_port, None)
}

/// Like [`unpublish_port`], but for ONE protocol — `-p 53:53/tcp` and `-p 53:53/udp`
/// are two independent publications and removing one must not take the other with it.
/// `None` removes every proto (teardown paths, where the container is going away).
pub fn unpublish_port_proto(host_port: &str, proto: Option<&str>) {
    trace_unpublish("unpublish_port", host_port);
    let _ = slirp_remove_hostfwd_proto(&slirp_sock_path(), host_port, proto);
    // The 2-token form stays byte-identical for the teardown case, so an older holder
    // keeps working there; only the per-proto form needs the newer one.
    let line = match proto {
        Some(p) => format!("unpublish {host_port} {p}"),
        None => format!("unpublish {host_port}"),
    };
    let _ = control_send(&line);
}

/// Records who unpublished a port, when `DELONIX_TRACE_UNPUBLISH` is
/// set (points to a file; otherwise goes to stderr).
///
/// It's not debug left in the code by accident: there's an open bug where hostfwds of
/// LIVE containers disappear without `stop`/`rm`, and the question that closes it is
/// "who removed them?". A long-running binary (holder, `--restart` supervisor,
/// log shim) keeps running the code from when it was BORN, so
/// the answer isn't obtained by reading the repo — only by instrumenting and reproducing.
/// Zero cost when the env var isn't set.
pub fn trace_unpublish(func: &str, host_port: &str) {
    let Ok(dest) = std::env::var("DELONIX_TRACE_UNPUBLISH") else {
        return;
    };
    let pid = std::process::id();
    let exe = std::fs::read_link("/proc/self/exe")
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let ppid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("PPid:"))
                .map(|l| l.trim_start_matches("PPid:").trim().to_string())
        })
        .unwrap_or_default();
    let bt = std::backtrace::Backtrace::force_capture();
    let line = format!(
        "[trace_unpublish] {func}(port={host_port}) pid={pid} ppid={ppid} exe={exe}\n{bt}\n"
    );
    if dest == "1" || dest == "stderr" {
        eprint!("{line}");
    } else if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&dest)
    {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
}

/// Every host port the SINGLE ingress slirp currently forwards, read from its
/// own `list_hostfwd`. The third place a port can be taken, and the only one
/// nothing used to ask.
///
/// A caller deciding whether a port is free has two obvious sources — the
/// container store ("does a live container publish it?") and a test bind
/// ("does anything on the host hold it?") — and both can say "free" while this
/// one says otherwise. A `hostfwd` whose target is gone binds nothing: the
/// slirp accepts the connection and forwards it into a netns that no longer
/// answers. The bind test therefore succeeds, the store knows nothing, and the
/// port looks available while every connection to it dies.
///
/// Measured on 2026-12-05: a destroyed cluster left its apiserver hostfwd
/// pointing at the dead node's address, the next `cluster create` was handed
/// the same port, and its apiserver was unreachable through it — `readyz`
/// never answered — while `kubectl` reported nothing wrong with the cluster
/// itself. Removing the stale entry and publishing again, to the new node's
/// real address, restored it immediately.
///
/// Empty when there is no slirp (nothing is published) or when the api-socket
/// cannot be reached. Both are reported as "nothing forwarded" rather than as
/// an error, because every caller is asking a question whose safe answer, on
/// no information, is to assume the port is free and let the real bind fail
/// loudly later — the opposite choice would refuse ports on a host whose
/// ingress is simply down.
pub fn published_host_ports() -> std::collections::HashSet<u16> {
    let sock = slirp_sock_path();
    if !sock.exists() {
        return std::collections::HashSet::new();
    }
    let Ok(listed) = slirp_api(&sock, r#"{"execute":"list_hostfwd"}"#) else {
        return std::collections::HashSet::new();
    };
    let v: serde_json::Value = serde_json::from_str(&listed).unwrap_or(serde_json::Value::Null);
    hostfwd_ports(&v)
}

/// The host ports of a `list_hostfwd` reply. Pure, so the parsing is tested
/// without a slirp: the reply arrives in two shapes depending on the version
/// (see [`hostfwd_entries`]), and a port the reply does not carry as a number
/// is dropped rather than guessed at — a missing port means the entry forwards
/// nothing this function can name.
fn hostfwd_ports(v: &serde_json::Value) -> std::collections::HashSet<u16> {
    hostfwd_entries(v)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| e.get("host_port").and_then(|p| p.as_u64()))
                .filter_map(|p| u16::try_from(p).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Proof, from the caller, that a set of host ports is the COMPLETE node-wide
/// picture of what is published on the shared ingress — and not just the subset
/// that one component happens to know about.
///
/// This type exists because of a real outage. `reap_orphan_hostfwds` treats
/// "not in the set" as "orphan, delete it", so a caller that passes a PARTIAL
/// list silently deletes everyone else's published ports — and an empty list
/// deletes them all. That is exactly what happened when a separate product's
/// engine called this with only its own containers: ports published through the
/// CLI died on their own, seconds after being created, and the cause took
/// several sessions to find because the deletion looked like it came from
/// nowhere.
///
/// Constructing this is therefore a deliberate act: whoever writes
/// `AuthoritativeLivePorts::new(...)` is asserting they own the whole ingress.
/// If you cannot honestly assert that, do not call the reaper.
pub struct AuthoritativeLivePorts<'a>(&'a std::collections::HashSet<u32>);

impl<'a> AuthoritativeLivePorts<'a> {
    /// Asserts that `ports` lists EVERY host port in use on this node's ingress,
    /// so that anything else really is an orphan. An empty set means "nothing is
    /// published", not "I don't know".
    pub fn new(ports: &'a std::collections::HashSet<u32>) -> Self {
        Self(ports)
    }
}

/// Reconciles the SINGLE ingress slirp's `hostfwd`s against the ports ACTUALLY in
/// use by live containers: removes the orphan entries (from containers already removed,
/// or that died without cleaning up) that would otherwise block the reuse of the host
/// port. Part of reaper #1 (port-leak). Returns how many it removed. Cheap (1
/// query to the api-socket).
///
/// See [`AuthoritativeLivePorts`] for why the argument is not a plain set.
pub fn reap_orphan_hostfwds(live_ports: AuthoritativeLivePorts<'_>) -> usize {
    let live_ports = live_ports.0;
    let sock = slirp_sock_path();
    if !sock.exists() {
        return 0;
    }
    let listed = match slirp_api(&sock, r#"{"execute":"list_hostfwd"}"#) {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let v: serde_json::Value = serde_json::from_str(&listed).unwrap_or(serde_json::Value::Null);
    // The response comes as {"entries":[…]} or {"return":{"entries":[…]}} depending on the version.
    let entries = v
        .get("return")
        .and_then(|r| r.get("entries"))
        .and_then(|e| e.as_array())
        .or_else(|| v.get("entries").and_then(|e| e.as_array()));
    let mut removed = 0;
    if let Some(entries) = entries {
        for e in entries {
            let hp = e.get("host_port").and_then(|p| p.as_u64()).unwrap_or(0) as u32;
            if hp == 0 || live_ports.contains(&hp) {
                continue;
            }
            if let Some(id) = e.get("id").and_then(|i| i.as_u64()) {
                let cmd = format!(r#"{{"execute":"remove_hostfwd","arguments":{{"id":{id}}}}}"#);
                let _ = slirp_api(&sock, &cmd);
                // And the orphan's DNAT in the ingress: left behind, it sits in
                // front of the next publication of this port (see `publish_port`).
                // Per protocol, so a live publication of the other one survives.
                let proto = e.get("proto").and_then(|p| p.as_str()).unwrap_or("tcp");
                if proto == "tcp" || proto == "udp" {
                    let _ = control_send(&format!("unpublish {hp} {proto}"));
                }
                removed += 1;
            }
        }
    }
    removed
}

/// Sends a JSON command to the single slirp's api-socket and returns the response.
fn slirp_api(sock: &Path, json: &str) -> Result<String> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    // Chokepoint for ALL commands to the slirp — including the
    // `remove_hostfwd`s that `reap_orphan_hostfwds` sends directly, without
    // going through `slirp_remove_hostfwd`. Instrumenting only the named functions
    // left that path invisible.
    if !json.contains("list_hostfwd") {
        trace_unpublish("slirp_api", json);
    }
    let mut s = UnixStream::connect(sock).map_err(|e| Error::Command {
        context: "slirp api",
        message: e.to_string(),
    })?;
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    // The `\n` is MANDATORY: slirp4netns only PARSES the command (and responds) upon seeing
    // a newline OR the client's EOF. Since here the client stays READING the response
    // (`read_to_string`) without closing the write side, without the `\n` the slirp never parsed
    // and `list_hostfwd` came back EMPTY at the end of the timeout — so
    // `slirp_remove_hostfwd` didn't find the `id` and removed NOTHING. Effect: the port
    // of a deleted cluster/container stayed stuck in the ingress (seen on the 6443 of a
    // `cluster delete`). `add_hostfwd` got away with it by parsing on EOF (fire-and-
    // forget), which hid the bug.
    let line = if json.ends_with('\n') {
        json.to_string()
    } else {
        format!("{json}\n")
    };
    s.write_all(line.as_bytes()).map_err(|e| Error::Command {
        context: "slirp api write",
        message: e.to_string(),
    })?;
    // Same class as the control socket's (see `control_send`): a read that FAILS
    // is not an empty reply. Here the caller that hurts is
    // `slirp_remove_hostfwd`, which parses this as JSON — an empty string parses
    // to `Null`, `hostfwd_entries` finds nothing, and the unpublish reports
    // success having removed NOTHING, leaving the host port held by an entry the
    // record no longer knows about.
    let mut resp = String::new();
    s.read_to_string(&mut resp).map_err(|e| Error::Command {
        context: "slirp api read",
        message: format!("no reply from the slirp api-socket: {e}"),
    })?;
    Ok(resp)
}

/// Removes a `hostfwd` from ONE slirp (the single ingress one, or a container's on the
/// slirp-per-container path): finds the `id` of the entry with that
/// `host_port` (via `list_hostfwd`) and removes it.
///
/// `pub` because `container update` needs to hot-unpublish a port
/// of a container's OWN slirp (socket `delonix-slirp-<pid>.sock`), and not
/// just the single ingress slirp — which is what [`unpublish_port`] assumes.
/// The entries of a `list_hostfwd`, tolerant of the response's SHAPE.
///
/// slirp4netns 1.2.1 responds `{"entries":[…]}` — without the `return` wrapper that
/// envelops other responses (`remove_hostfwd` gives `{"return":{}}`). The old
/// parser looked ONLY at `return.entries` and so found nothing and never
/// removed — the other half of the port-leak bug (the 1st was the missing `\n` in
/// `slirp_api`). Accepts both shapes so as not to break again across versions.
fn hostfwd_entries(v: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    v.get("entries")
        .or_else(|| v.get("return").and_then(|r| r.get("entries")))
        .and_then(|e| e.as_array())
}

/// `proto` selects WHICH publication to remove: `Some("tcp")`/`Some("udp")` removes only
/// that one, `None` removes every proto on the port.
///
/// Publishing has always been proto-aware (`-p 53:53/tcp` and `-p 53:53/udp` coexist as
/// two distinct hostfwds) but removal was not: matching on `host_port` alone tore down
/// BOTH. Reproduced live — a `--publish-rm 18100` on a container publishing tcp+udp left
/// the record still claiming `18100:53/tcp` while nothing was bound and `curl` got
/// nothing. Removal now mirrors publication.
pub fn slirp_remove_hostfwd_proto(sock: &Path, host_port: &str, proto: Option<&str>) -> Result<()> {
    slirp_remove_hostfwd_matching(sock, host_port, proto, None)
}

/// Removes ONLY the hostfwd a publish of ours has just added: same port, same
/// proto, same host address. The rollback of [`publish_port`].
///
/// Narrower than [`slirp_remove_hostfwd_proto`] on purpose. Two publications of
/// one port on two different host addresses coexist in the slirp (`127.0.0.1:8080`
/// and `192.168.1.5:8080` both bind), and undoing OUR half-done publish must not
/// take down another container's working one.
fn slirp_remove_hostfwd_exact(sock: &Path, host_port: &str, proto: &str, host_addr: &str) {
    let _ = slirp_remove_hostfwd_matching(sock, host_port, Some(proto), Some(host_addr));
}

fn slirp_remove_hostfwd_matching(
    sock: &Path,
    host_port: &str,
    proto: Option<&str>,
    host_addr: Option<&str>,
) -> Result<()> {
    trace_unpublish("slirp_remove_hostfwd", host_port);
    let hp: u32 = host_port
        .parse()
        .map_err(|_| Error::InvalidPort("invalid port".into()))?;
    let listed = slirp_api(sock, r#"{"execute":"list_hostfwd"}"#)?;
    let v: serde_json::Value = serde_json::from_str(&listed).unwrap_or(serde_json::Value::Null);
    for id in hostfwd_ids_matching(&v, hp, proto, host_addr) {
        let cmd = format!(r#"{{"execute":"remove_hostfwd","arguments":{{"id":{id}}}}}"#);
        let _ = slirp_api(sock, &cmd);
    }
    Ok(())
}

/// The ids of the `list_hostfwd` entries on `host_port`, narrowed by `proto` and
/// `host_addr` when given. PURE — the matching is what decides whose publication
/// goes, so it is testable against a canned listing.
fn hostfwd_ids_matching(
    v: &serde_json::Value,
    host_port: u32,
    proto: Option<&str>,
    host_addr: Option<&str>,
) -> Vec<u64> {
    let Some(entries) = hostfwd_entries(v) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter(|e| e.get("host_port").and_then(|p| p.as_u64()) == Some(host_port as u64))
        // An entry whose proto the slirp doesn't report is NOT skipped when a proto
        // was asked for — better to remove a publication we can't disambiguate than
        // to leave the host port held by something the record no longer knows about.
        .filter(|e| match (proto, e.get("proto").and_then(|p| p.as_str())) {
            (Some(want), Some(have)) => have.eq_ignore_ascii_case(want),
            _ => true,
        })
        // The address, by contrast, is only ever asked for by the rollback, which
        // knows exactly what it added: an entry that does not say is not ours to
        // take.
        .filter(|e| match host_addr {
            Some(want) => e.get("host_addr").and_then(|a| a.as_str()) == Some(want),
            None => true,
        })
        .filter_map(|e| e.get("id").and_then(|i| i.as_u64()))
        .collect()
}

/// [`slirp_remove_hostfwd_proto`] for every proto on the port (teardown paths:
/// `stop`/`rm`, where the whole container is going away).
pub fn slirp_remove_hostfwd(sock: &Path, host_port: &str) -> Result<()> {
    slirp_remove_hostfwd_proto(sock, host_port, None)
}

/// The `argv` prefix to RUN a process inside the netns of a container managed
/// by the holder: enters the holder's userns+mountns (`--preserve-credentials` avoids
/// the `setgroups` error) and does `ip netns exec <netns>`. The runtime prefixes this to the
/// container's command. `None` if the infra isn't up.
pub fn join_argv(id: &str) -> Option<Vec<String>> {
    let holder = read_pid_verified(PidKind::Pin, &holder_pid_path())?;
    let netns = netns_name(id);
    Some(vec![
        "nsenter".into(),
        "-t".into(),
        holder.to_string(),
        "-U".into(),
        "-m".into(),
        "-n".into(),
        "--preserve-credentials".into(),
        "--".into(),
        "ip".into(),
        "netns".into(),
        "exec".into(),
        netns,
    ])
}

/// The `eth0` rx/tx bytes of a rootless container, read FROM INSIDE its netns
/// (via `join_argv`). From the container's point of view, `rx`=download and `tx`=upload
/// (without the swap of the root model, where the host-side veth is read). Returns
/// `(download, upload)` or `None` if the infra/container isn't up.
/// Sums `(rx_bytes, tx_bytes)` over every non-loopback interface in a
/// `/proc/net/dev` dump. `None` when the text has no usable interface line at
/// all (an empty/unparseable read must not masquerade as "0 bytes of traffic").
///
/// Column layout, fixed since forever: `iface: rx_bytes rx_packets rx_errs
/// rx_drop rx_fifo rx_frame rx_compressed rx_multicast tx_bytes …` — so rx is
/// field 0 and tx is field 8 after the colon.
///
/// `lo` is excluded: container-local loopback traffic is not network usage, and
/// on a busy container it dwarfs the real numbers (this host's own `lo` shows
/// 487 GB against 13 GB on the actual NIC).
fn parse_proc_net_dev(text: &str) -> Option<(u64, u64)> {
    let mut rx_total = 0u64;
    let mut tx_total = 0u64;
    let mut seen = false;
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue; // the two header lines have no colon in the name position
        };
        let name = name.trim();
        if name.is_empty() || name == "lo" {
            continue;
        }
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() < 9 {
            continue;
        }
        let (Ok(rx), Ok(tx)) = (f[0].parse::<u64>(), f[8].parse::<u64>()) else {
            continue;
        };
        rx_total = rx_total.saturating_add(rx);
        tx_total = tx_total.saturating_add(tx);
        seen = true;
    }
    seen.then_some((rx_total, tx_total))
}

/// One named interface's `(rx_bytes, tx_bytes)` from a `/proc/net/dev` dump.
/// `None` when that interface is absent or its line is unparseable — the
/// holder's netns carries every VM's tap plus the bridge and veths, so the SUM
/// ([`parse_proc_net_dev`]) is meaningless here; a per-VM metric must read ONE
/// tap by name.
fn parse_iface_proc_net_dev(text: &str, iface: &str) -> Option<(u64, u64)> {
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        if name.trim() != iface {
            continue;
        }
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() < 9 {
            return None;
        }
        return match (f[0].parse::<u64>(), f[8].parse::<u64>()) {
            (Ok(rx), Ok(tx)) => Some((rx, tx)),
            _ => None,
        };
    }
    None
}

/// The guest-perspective `(rx_bytes, tx_bytes)` of a Cloud Hypervisor VM, read
/// from the HOST side of its tap inside the ingress holder's netns — where CH
/// attaches every VM tap (there is no per-VM netns to enter, unlike a
/// container). The tap is the host end, so its counters are MIRRORED relative
/// to the guest: bytes the host receives on the tap are the guest's transmit,
/// and vice-versa. So `(guest_rx, guest_tx) = (tap_tx, tap_rx)` — the same swap
/// the root container model makes when it reads a host-side veth. `None` when
/// the infra holder is down or the tap is gone, which callers surface as
/// *unmeasured*, never as zero.
pub fn vm_tap_net_bytes(tap: &str) -> Option<(u64, u64)> {
    if tap.is_empty() {
        return None;
    }
    let text = holder_proc_net_dev()?;
    guest_bytes_by_tap(&text, &[tap]).remove(tap)
}

/// [`vm_tap_net_bytes`] for SEVERAL Cloud Hypervisor VMs at once, keyed by tap
/// name. Every CH tap lives in the same holder netns, so one `nsenter`+`cat`
/// reads them all — where calling [`vm_tap_net_bytes`] per VM pays that enter
/// once per VM. A tap the holder does not carry is ABSENT from the map
/// (unmeasured, never zero); an unreachable holder yields an empty map.
pub fn vm_taps_net_bytes(taps: &[&str]) -> std::collections::HashMap<String, (u64, u64)> {
    let taps: Vec<&str> = taps.iter().copied().filter(|t| !t.is_empty()).collect();
    if taps.is_empty() {
        return std::collections::HashMap::new();
    }
    match holder_proc_net_dev() {
        Some(text) => guest_bytes_by_tap(&text, &taps),
        None => std::collections::HashMap::new(),
    }
}

/// `/proc/net/dev` as seen from inside the ingress holder's netns, where CH
/// attaches every VM tap. `None` when the holder is down or the enter fails.
fn holder_proc_net_dev() -> Option<String> {
    let holder = read_pid_verified(PidKind::Pin, &holder_pid_path())?;
    let out = Command::new("nsenter")
        .args([
            "-t",
            &holder.to_string(),
            "-U",
            "-m",
            "-n",
            "--preserve-credentials",
            "--",
            "cat",
            "/proc/net/dev",
        ])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The guest-perspective `(rx, tx)` of each named tap in a `/proc/net/dev`
/// dump. Swapped: the tap is the host end of the guest's link (see
/// [`vm_tap_net_bytes`]), so the host's rx is the guest's tx.
fn guest_bytes_by_tap(text: &str, taps: &[&str]) -> std::collections::HashMap<String, (u64, u64)> {
    taps.iter()
        .filter_map(|t| {
            parse_iface_proc_net_dev(text, t)
                .map(|(tap_rx, tap_tx)| (t.to_string(), (tap_tx, tap_rx)))
        })
        .collect()
}

/// Cumulative `(rx_bytes, tx_bytes)` of a container, summed over ALL of its
/// interfaces. `None` when the container has no netns to enter (`--net
/// host`/`--net none`) — callers must surface that as *unmeasured*, never fold
/// it in as zero.
///
/// BUG FIXED HERE: this read `/sys/class/net/**eth0**/statistics/*`, a single
/// hardcoded interface. A multi-homed container — `container update
/// --net-connect`, a first-class feature — carries its second network on
/// `eth1`, and every byte of it was invisible. Worse than invisible: the
/// function still returned `Some`, so `dashstats::collect` counted the
/// container as successfully measured and `network_unmeasured_containers`
/// stayed at zero. The gauge came out **falsely complete** — exactly the
/// failure mode that field was added to prevent for `--net host/none`.
///
/// This is the same blind spot the firewall and the namespace isolation both
/// had (see the "primary IP" lesson in AGENTS.md): a container does not have
/// *an* interface, it has a primary one plus however many `--net-connect`
/// added. Reading `/proc/net/dev` enumerates whatever is actually there instead
/// of naming one.
///
/// Cheaper, too: ONE `nsenter`+`cat` per container instead of two (this runs
/// per running container on every expensive collection).
pub fn container_net_bytes(id: &str) -> Option<(u64, u64)> {
    let mut argv = join_argv(id)?;
    argv.push("cat".into());
    argv.push("/proc/net/dev".into());
    let out = Command::new(&argv[0]).args(&argv[1..]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_proc_net_dev(&String::from_utf8_lossy(&out.stdout))
}

/// Sends a command to the holder's control socket and waits for `ok`. Retries
/// briefly until the socket exists (the holder creates it on startup).
fn control_send(cmd: &str) -> Result<()> {
    // Only the commands that UNDO state — the trace serves to answer "who
    // turned this off?", and a log of every attach/publish would drown out the answer.
    if cmd.starts_with("unpublish") || cmd.starts_with("detach") || cmd.starts_with("unfirewall") {
        trace_unpublish("control_send", cmd);
    }
    control_query(cmd).map(|_| ())
}

/// Like `control_send`, but returns the BODY of the response after `ok ` (empty if just
/// `ok`). Used by `cni-add`, whose response carries the IP assigned by the IPAM.
pub(crate) fn control_query(cmd: &str) -> Result<String> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    // Fast-fail if the holder is NOT alive: without it there's no one to respond, and
    // spinning 50×40ms (~2s) waiting for a socket that won't come is pure waste. The
    // SETUP paths call `ensure_up()` first (holder alive → passes); the
    // TEARDOWN ones with the holder down exit here. The retry below still covers the
    // legitimate startup race (holder ALREADY alive, socket still coming up).
    let Some(holder_pid) = status().holder_pid else {
        return Err(Error::Command {
            context: "control socket",
            message: "ingress holder is down".into(),
        });
    };
    let sock = control_sock_path();
    let mut last = String::from("control socket unavailable");
    for _ in 0..50 {
        match UnixStream::connect(&sock) {
            Ok(mut s) => {
                let _ = s.set_read_timeout(Some(CONTROL_REPLY_TIMEOUT));
                s.write_all(format!("{cmd}\n").as_bytes())
                    .map_err(|e| Error::Command {
                        context: "control write",
                        message: e.to_string(),
                    })?;
                // A read that FAILS is not an empty reply. This used to be
                // `let _ = s.read_to_string(...)`, which threw the error away and
                // left `resp` empty — so a 5s read timeout was indistinguishable
                // from a holder that answered with nothing, and both printed an
                // error with nothing after the colon.
                //
                // Measured on this host, and it is not noise — it scales with
                // concurrency, because `handle_control` is THE serialization
                // point and a queued caller waits for every attach ahead of it:
                // 10 concurrent attaches → 0 failures, 20 → 3, 30 → 15.
                let mut resp = String::new();
                if let Err(e) = s.read_to_string(&mut resp) {
                    let timed_out = matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    );
                    return Err(Error::Command {
                        context: "ingress control",
                        message: if timed_out {
                            format!(
                                "the control plane did not reply within \
{CONTROL_REPLY_TIMEOUT:?} - it serializes every network operation, so a burst of \
concurrent `run`s queues up behind itself. Retry, or start them in smaller batches"
                            )
                        } else {
                            format!("reading the reply failed: {e}")
                        },
                    });
                }
                let resp = resp.trim();
                if resp == "ok" {
                    return Ok(String::new());
                }
                if let Some(body) = resp.strip_prefix("ok ") {
                    return Ok(body.trim().to_string());
                }
                // An EMPTY reply is not an empty error message. The holder closes
                // the connection without a word in two places (`read_control_line`
                // giving up, and the `SO_PEERCRED` mismatch), and both used to
                // surface as a bare `system call `ingress control` failed:` with
                // nothing after the colon. Measured under load: 16 of 30
                // concurrent attaches on this host failed exactly like that — an
                // error with no subject, which is the one thing this codebase
                // keeps having to remove.
                let body = resp.trim_start_matches("err:").trim();
                return Err(Error::Command {
                    context: "ingress control",
                    message: if body.is_empty() {
                        "the control plane closed the connection without replying - it is \
                         likely saturated (or died); check `delonix net netns status` and retry"
                            .into()
                    } else {
                        body.to_string()
                    },
                });
            }
            Err(e) => {
                last = e.to_string();
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
        }
    }
    // The retries are exhausted. A socket that never even APPEARED is not the same
    // failure as one that exists and refuses the connection — say which (the
    // teardown paths reach here too, hence the check on this side as well: they
    // don't go through `ensure_up`).
    let message = if sock.exists() {
        last
    } else {
        let legacy = legacy_control_sock_path();
        stale_holder_message(
            holder_pid,
            &sock,
            legacy.exists().then_some(legacy.as_path()),
        )
    };
    Err(Error::Command {
        context: "control socket",
        message,
    })
}

/// Atomic write of the state file (tmp + rename) so the parent never reads a
/// partial value.
fn write_status(s: &str) {
    let _ = std::fs::create_dir_all(ingress_dir());
    let tmp = ingress_dir().join(".status.tmp");
    if std::fs::write(&tmp, s).is_ok() {
        let _ = std::fs::rename(&tmp, status_path());
    }
}

/// Configures the infra netns (runs inside the holder). The proven recipe: lo up
/// → bridge `delonix0` 10.200.0.1/16 up → `ip_forward=1` → tmpfs at `/run/netns`
/// (for Phase 3 to create container netns) → ingress `nft` table.
/// `true` if this netns is ALREADY set up (the pin survived and only the control
/// process restarted). Probed from the kernel — the presence of the ingress
/// bridge — rather than from a flag, because a flag can be stale and the wire
/// cannot.
fn infra_netns_already_built() -> bool {
    link_exists(INFRA_BRIDGE)
}

/// Does `name` exist as a link IN THE CURRENT NETNS?
///
/// Asked over netlink (`ip link show`) and deliberately NOT via
/// `/sys/class/net/<name>`, which was the first attempt and is wrong here:
/// sysfs reports the netns of the process that MOUNTED it, not the caller's. The
/// pin never remounts `/sys`, so from inside the control plane that directory is
/// still the HOST's — it showed no `delonix0` for a netns that had one, the
/// reattach never triggered, and the control died on
/// `ip link add delonix0: File exists`. Measured, not reasoned about.
fn link_exists(name: &str) -> bool {
    // KRN-0001: native netlink (`RTM_GETLINK` by name) instead of `ip link show`.
    // This also retires a documented footgun: `capture` returns `Ok(stdout)` even
    // on a non-zero exit, so the first CLI version trusted `.is_ok()` and was
    // ALWAYS true — the control plane took the reattach path over a virgin netns
    // and reported `ingress UP` on a bridge that did not exist. A netlink
    // `NotFound` is unambiguous, so the whole stdout-sniffing workaround is gone.
    crate::netlink::link_exists(name)
}

/// Builds the infra netns, or REATTACHES to one that is already built.
///
/// Re-running the build over a live netns is not merely wasteful, it is
/// destructive, and each of these was checked rather than assumed:
///
///   * `mount -t tmpfs none /run` would mount a SECOND tmpfs over the existing
///     one, hiding `/run/netns` — i.e. every named netns of every pod and every
///     container on the node, instantly unreachable by name;
///   * `ip link add delonix0` / `ip addr add` return `File exists` and, being
///     `?`-propagated, would abort the whole control startup;
///   * re-applying the base `nft` ruleset re-appends the dispatch rules of
///     `fwcont` on every restart (the ruleset merges into the existing table —
///     it has no `flush`, which is why the container firewalls survive at all).
///
/// So on reattach only the PROCESS-LOCAL state is rebuilt: the DHCP servers,
/// which are threads and died with the previous control. `DHCP_STARTED` is a
/// process-local static, so a fresh process starts with an empty set and every
/// bridge legitimately needs one again — the default ingress plus each private
/// network's own.
///
/// The KERNEL state it does rewrite is the firewall dispatch, and only
/// because a table built by an older control can carry the single-chain dispatch
/// whose `accept` skipped the source's egress (see [`fw_dispatch_chains`]). That
/// rewrite is one atomic, idempotent transaction and leaves every per-container
/// chain and `@fwmap` untouched. It is `?`: a control that cannot put the dispatch
/// in its safe shape must not come up announcing a working firewall.
///
/// And the node's recorded private-egress guard ([`apply_recorded_private_egress`]),
/// on both paths, for the same two reasons: an older table has no guard chain, and
/// the chain is flushed and refilled in one transaction, so it is idempotent too.
fn reattach_or_setup_infra_netns() -> Result<()> {
    if !infra_netns_already_built() {
        setup_infra_netns()?;
        mark_fw_dispatch_current();
        apply_recorded_private_egress()?;
        // Stamps this pin so the host side knows the shape it is running. The build
        // already loaded the guards with the base ruleset; this records that.
        apply_unconditional_guards()?;
        return Ok(());
    }
    apply_nft_stdin(&fw_dispatch_migration_script())?;
    mark_fw_dispatch_current();
    // Same `?` as the dispatch: a control that cannot enforce the guard the node
    // recorded must not come up announcing a working firewall.
    apply_recorded_private_egress()?;
    // And the two unconditional denials, for the same reason AND one more: the base
    // ruleset is not reloaded on this path, so without this a chain emptied by an
    // escape hatch on the invocation that BUILT the table would never come back.
    apply_unconditional_guards()?;
    start_dhcp(INFRA_BRIDGE, INFRA_PREFIX);
    for def in network_list() {
        if link_exists(&def.bridge) {
            start_dhcp(&def.bridge, &def.prefix);
        }
    }
    Ok(())
}

/// Pins a bridge's MAC to the one it has now, so it no longer changes.
///
/// A Linux bridge whose address was never set takes the LOWEST MAC among its
/// ports, and takes it again every time a port comes or goes. A container that
/// asks the gateway for its MAC while a lower-MAC port is attached caches that
/// port's MAC. When that port leaves (a `restart`, an `rm`), the bridge moves
/// to another MAC, the cached one is no longer local to the bridge, and the
/// container's packets to its gateway, DNS included, go nowhere until its ARP
/// entry expires: 15 to 60 s of silence for every container that asked,
/// measured with `rename` + one query + `restart` (finding
/// `bug-dns-rename-restart`). An address set explicitly stops that (the kernel
/// marks it `NET_ADDR_SET`); setting the CURRENT one keeps every cache valid.
/// docker and libvirt pin their bridges for the same reason.
///
/// Best-effort: a bridge it cannot read or set keeps working as before.
pub(crate) fn pin_bridge_mac(bridge: &str) {
    let shown = crate::capture("ip", &["-o", "link", "show", "dev", bridge]).unwrap_or_default();
    if let Some(mac) = link_mac(&shown) {
        run_ok("ip", &["link", "set", "dev", bridge, "address", &mac]);
    }
}

/// The MAC in one line of `ip -o link show`, after `link/ether`.
fn link_mac(shown: &str) -> Option<String> {
    let mut words = shown.split_whitespace();
    words.find(|w| *w == "link/ether")?;
    let mac = words.next()?;
    let ok = mac.len() == 17
        && mac
            .split(':')
            .all(|b| b.len() == 2 && b.chars().all(|c| c.is_ascii_hexdigit()));
    ok.then(|| mac.to_string())
}

fn setup_infra_netns() -> Result<()> {
    // SLAVE, not private: the holder's own mounts still don't leak to the host
    // (that was the only intent of the original `--make-rprivate`, and slave
    // keeps it — propagation runs one way, inwards), but host mounts made
    // AFTER the holder exists now reach it.
    //
    // That second half is not a nicety, it is the only way a network
    // `kind: Volume` (`nfs`/`cifs`/`webdav`) can ever be consumed by a Pod
    // member, by a container on a custom network, or by a VM: all three run
    // inside this holder (`join_argv` → `nsenter -U -m -n` + `ip netns exec`),
    // and NONE of them can mount a network filesystem there. Measured, 2026-12-18:
    //
    //   * `mount -t nfs` inside the holder's userns fails with EPERM in **0 s**
    //     even against an address that does not exist (198.51.100.7), while the
    //     same mount in the initial userns waits 60 s for the network. The
    //     kernel refuses before a single packet: NFS, CIFS and davfs have no
    //     `FS_USERNS_MOUNT`, so they are not mountable in a user namespace. It
    //     is not a capability problem — `mount -t tmpfs` succeeds in the same
    //     place, with `CapEff: 000001ffffffffff`.
    //   * With `--make-rprivate` the mount the engine correctly made on the
    //     host (`VolumeStore::ensure_mounted`) was INVISIBLE in here: `findmnt`
    //     showed `nfs4 … /var/lib/delonix/volumes/<v>/_data` on the host and
    //     nothing at that path in the holder, where the directory was empty.
    //     The member then tried to mount it again and died with EPERM, so
    //     every Pod with a NAS-provisioned volume failed to start.
    //
    // With slave the host mount propagates in, `ensure_mounted` sees
    // `is_mounted` and returns early, and the member binds the real data. The
    // namespaces are created by `pin_userns` with a raw `unshare(2)`, which
    // COPIES the mount tree keeping it a shared peer of the host's — so this
    // call is what decides the holder's propagation, and `--make-rprivate`
    // destroyed the peer link for good (a private mount has no master: calling
    // `--make-rslave` later would NOT restore it).
    //
    // Requires the host's `/` to be shared, which systemd guarantees
    // (`mount --make-rshared /` at boot) and which `findmnt -no PROPAGATION /`
    // reports. Where it is private this is a no-op and the old behaviour
    // stands: nothing gets worse, network volumes simply stay host-only.
    run_ok("mount", &[HOLDER_ROOT_PROPAGATION, "/"]);
    crate::netlink::link_set_up("lo")?; // KRN-0001: native netlink
    run("ip", &["link", "add", INFRA_BRIDGE, "type", "bridge"])?;
    pin_bridge_mac(INFRA_BRIDGE);
    crate::netlink::addr_add(INFRA_BRIDGE, INFRA_CIDR)?; // KRN-0001
    crate::netlink::link_set_up(INFRA_BRIDGE)?; // KRN-0001: native netlink
    std::fs::write("/proc/sys/net/ipv4/ip_forward", "1").map_err(|e| Error::Command {
        context: "ip_forward",
        message: e.to_string(),
    })?;
    // ADR-0082 phase 4: v6 governed-on by default, so the infra bridge gets its ULA
    // gateway and the netns gets v6 forwarding — the per-user-network bridges get the
    // same in `ensure_net_bridge`. Best-effort: a kernel without v6 just has no v6 SDN
    // (and `do_attach`/the refusal degrade the same way). Skipped when v6 is disabled.
    if ipv6_enabled() {
        let _ = std::fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1");
        let p = prefix_of(INFRA_CIDR);
        run_ok(
            "ip",
            &[
                "-6",
                "addr",
                "add",
                &format!("{}/64", v6_gw(&p)),
                "dev",
                INFRA_BRIDGE,
            ],
        );
    }
    // /run/netns for the containers' `ip netns` (Phase 3); best-effort.
    run_ok("mount", &["-t", "tmpfs", "none", "/run"]);
    let _ = std::fs::create_dir_all("/run/netns");
    apply_nft_stdin(&ingress_table_ruleset())?;
    // Second layer of the IPv6 refusal (the first is `disable_ipv6` per container, in
    // `do_attach`). Best-effort ON PURPOSE and not `?`: a kernel built without
    // `nf_tables` IPv6 support would otherwise take the whole holder down with it,
    // and on such a kernel there is no v6 forwarding to protect against anyway. When
    // v6 is explicitly opted back in, the refusal is not installed at all — the whole
    // point of the opt-in.
    if !ipv6_enabled() {
        if let Err(e) = apply_nft_stdin(&ingress_v6_refusal_ruleset()) {
            tracing::warn!(
                error = %e,
                "could not install the IPv6 refusal table; containers still have no v6 \
                 addresses (disable_ipv6 per netns), but a privileged container that turns \
                 v6 back on would not be filtered"
            );
        }
    }
    // The L4 DDoS guard the operator recorded (`net l4guard set`), if any.
    apply_recorded_l4guard();
    // DHCP for the default ingress network (delonix0).
    start_dhcp(INFRA_BRIDGE, INFRA_PREFIX);
    Ok(())
}

/// Applies an `nft` *ruleset* via stdin (`nft -f -`) — variant local to the holder
/// (the one in `lib.rs` is private to that module).
pub(crate) fn apply_nft_stdin(ruleset: &str) -> Result<()> {
    use std::io::Write;
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| crate::spawn_failed("nft", &e))?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(ruleset.as_bytes())
        .map_err(|e| Error::Command {
            context: "nft stdin",
            message: e.to_string(),
        })?;
    let out = child.wait_with_output().map_err(|e| Error::Command {
        context: "nft wait",
        message: e.to_string(),
    })?;
    if !out.status.success() {
        return Err(Error::Command {
            context: "nft -f",
            message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(())
}

/// Re-exports the slirp's tap0 IP (infra side) — the destination of the `add_hostfwd`s.
pub const INFRA_SLIRP_IP: &str = SLIRP_IP;

// ---- ingress internal DNS (own responder; dnsmasq doesn't run rootless) ----

/// **Ingress DNS server** — runs in a holder thread, listens on UDP `:53` on
/// ALL bridges (`0.0.0.0` in the infra netns → responds on each gateway).
/// Resolves names of ingress **containers and VMs** (→ IPv4); forwards the rest
/// to the upstream (the slirp's DNS). It's the functional equivalent of dnsmasq (which doesn't
/// work rootless).
/// Upper bound on DNS queries handled concurrently. UDP `:53` accepts
/// unauthenticated traffic from anyone on the ingress bridges — without a cap, a
/// flood of garbage queries would spawn one thread per packet, unbounded.
const DNS_MAX_INFLIGHT: usize = 64;
static DNS_INFLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn dns_server_main() {
    let sock = match std::net::UdpSocket::bind("0.0.0.0:53") {
        Ok(s) => s,
        Err(_) => return,
    };
    let sock = std::sync::Arc::new(sock);
    let mut buf = [0u8; 1500];
    loop {
        let (n, peer) = match sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(_) => continue,
        };
        if n < 12 {
            continue;
        }
        // BUG FIXED: `handle_dns` used to run INLINE here, in the single accept
        // loop. `forward_dns` can block up to ~3s (one upstream, 3s timeout) on a
        // slow/dead external resolver — one query for an unreachable domain
        // stalled DNS for the WHOLE node (including lookups of live
        // containers/VMs, which don't touch the network at all) for the duration
        // of that timeout. Each query now gets its own short-lived thread; a slow
        // forward blocks only its own client, not the node.
        use std::sync::atomic::Ordering;
        if DNS_INFLIGHT.load(Ordering::Relaxed) >= DNS_MAX_INFLIGHT {
            continue; // drop: the resolver on the other end retries/times out, same as an overloaded server would
        }
        DNS_INFLIGHT.fetch_add(1, Ordering::Relaxed);
        let q = buf[..n].to_vec();
        let sock2 = sock.clone();
        // The client's address decides WHAT it may resolve (ADR-0011). It was
        // available here all along and thrown away.
        let client = match peer.ip() {
            std::net::IpAddr::V4(a) => Some(a.octets()),
            std::net::IpAddr::V6(_) => None,
        };
        std::thread::spawn(move || {
            if let Some(r) = handle_dns(&q, client) {
                let _ = sock2.send_to(&r, peer);
            }
            DNS_INFLIGHT.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

const QTYPE_A: u16 = 1;
const QTYPE_AAAA: u16 = 28;
const RCODE_NOERROR: u8 = 0;
const RCODE_NXDOMAIN: u8 = 3;

/// Is this name inside the zone we are AUTHORITATIVE for? A name under
/// `.delonix.internal` is ours by construction and must NEVER be forwarded: the
/// upstream cannot know it, so forwarding only leaks every workload and
/// namespace name of every tenant to an external resolver (`SLIRP_DNS`) and
/// pays that resolver's latency to be told what we already know.
///
/// `.delonix.io` is deliberately NOT here: it is a real, publicly resolvable
/// domain, and claiming authority over it would blackhole it for containers.
fn is_internal_zone(name: &str) -> bool {
    let n = name.trim_end_matches('.').to_lowercase();
    n == "delonix.internal" || n.ends_with(".delonix.internal")
}

/// What to do with a query. PURE (no I/O), so the decision table is testable on
/// its own — the part that used to be wrong was the DECISION, not the encoding.
#[derive(Debug, PartialEq, Eq)]
enum DnsAction {
    /// We know this name and the query asks for `A`.
    Answer([u8; 4]),
    /// The name exists but has no record of the requested type. An empty
    /// NOERROR — NOT an error, and the distinction is the whole point: a
    /// resolver reads NODATA as "no address of this family, carry on" and a
    /// SERVFAIL as "the lookup failed", which makes `getaddrinfo()` fail the
    /// WHOLE resolution, `A` record included.
    NoData,
    /// Our zone, name unknown. Authoritative negative — never leaves the node.
    NxDomain,
    /// Not ours: forward upstream (unchanged behaviour).
    Forward,
}

/// BUG FIXED (both halves of the same defect): only `qtype == 1` was ever
/// answered locally, and NOTHING generated a negative reply — so every `AAAA`,
/// which `getaddrinfo()` emits ALONGSIDE the `A` for essentially every real
/// client (Go, Java, Node, Python, curl, nc, wget), was forwarded to the
/// upstream. For a bare container name the upstream answers SERVFAIL, and both
/// musl and glibc treat a SERVFAIL in either half as failure of the whole
/// lookup: measured live, `nslookup -type=a weba` returned the right address
/// while `wget http://weba:8080/` died with `bad address`. Service discovery
/// was therefore broken for every client that resolves the normal way, and only
/// worked for tools asking for `A` explicitly (`ping`, `getent`) — which is why
/// it survived manual testing.
/// `ours` answers "is this name ours to answer?" — it is a parameter rather
/// than a string test done in here because ownership grew past what a string
/// can decide: a short `<name>.<namespace>` is ours only when that namespace
/// exists on THIS node, which needs the index. The decision table stays pure
/// and testable, which is where the bugs were.
fn dns_action_owned(qtype: u16, ours: bool, resolved: Option<[u8; 4]>) -> DnsAction {
    if qtype == QTYPE_A {
        if let Some(ip) = resolved {
            return DnsAction::Answer(ip);
        }
    } else if resolved.is_some() {
        // Known name, other type (AAAA and everything else). IPv6 is disabled
        // node-wide by design (v0.37.1), so "no AAAA" is the TRUTH here, not a
        // gap — and saying it ourselves costs nothing and leaks nothing.
        return DnsAction::NoData;
    }
    if ours {
        return DnsAction::NxDomain;
    }
    DnsAction::Forward
}

/// Builds an answer-less reply (NODATA when `rcode` is 0, NXDOMAIN when 3),
/// echoing the question back as the RFC requires. `AA` is set because we really
/// are authoritative for what we answer this way; `RD` is copied from the query
/// rather than assumed, so we don't claim the client asked for recursion.
fn negative_reply(q: &[u8], qend: usize, rcode: u8) -> Vec<u8> {
    let mut r = Vec::with_capacity(qend);
    r.extend_from_slice(&q[0..2]); // original ID
    r.push(0x84 | (q[2] & 0x01)); // QR=1, AA=1, RD copied from the query
    r.push(0x80 | rcode); // RA=1 + rcode
    r.extend_from_slice(&[0x00, 0x01]); // QDCOUNT=1
    r.extend_from_slice(&[0x00, 0x00]); // ANCOUNT=0
    r.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // NSCOUNT=0, ARCOUNT=0
    r.extend_from_slice(&q[12..qend]); // original question
    r
}

/// The first question of a DNS query: its name, its QTYPE and the offset just
/// past it (QTYPE+QCLASS). `None` when the packet does not hold a well-formed
/// question, which [`handle_dns`] forwards untouched. PURE: the bytes come from
/// any container on the node, so this is the parser a hostile workload reaches
/// first, and it is fuzzed on its own (`dns_packet_fuzz`).
fn dns_question(q: &[u8]) -> Option<(String, u16, usize)> {
    // parse the 1st question (offset 12): labels until 0x00, then QTYPE+QCLASS.
    let mut i = 12usize;
    let mut name = String::new();
    while i < q.len() {
        let len = q[i] as usize;
        if len == 0 {
            i += 1;
            break;
        }
        if len > 63 || i + 1 + len > q.len() {
            return None;
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&String::from_utf8_lossy(&q[i + 1..i + 1 + len]));
        i += 1 + len;
    }
    if i + 4 > q.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([q[i], q[i + 1]]);
    let qend = i + 4; // end of the question (QTYPE+QCLASS)
    Some((name, qtype, qend))
}

/// Response to a DNS query: answers AUTHORITATIVELY for names we know and for
/// our own zone (positively, or with NODATA/NXDOMAIN); forwards the rest.
/// `client` is the query's source address — it scopes what may be resolved.
fn handle_dns(q: &[u8], client: Option<[u8; 4]>) -> Option<Vec<u8>> {
    let Some((name, qtype, qend)) = dns_question(q) else {
        return forward_dns(q);
    };
    // Only the address types (and our own zone) need the index consulted; an
    // `MX` for an external domain must not pay for a lookup that cannot match.
    let ours = dns_owns_name(&name);
    // `kind: Service` answers are a SEPARATE path, tried first and only for
    // `A` queries: a Service name is always fully-qualified
    // (`<name>.<namespace>.delonix.internal`), so it can never collide with a
    // container/VM name, and building the multi-record answer here keeps
    // `dns_action_owned`/the single-IP `Answer` branch below completely
    // unchanged for every other caller (ADR-0032's explicit design goal).
    if qtype == QTYPE_A {
        if let Some(ips) = dns_resolve_multi_for(&name, client) {
            let mut r = Vec::with_capacity(qend + 16 * ips.len());
            r.extend_from_slice(&q[0..2]); // original ID
            r.extend_from_slice(&[0x81, 0x80]); // flags: response + RA
            r.extend_from_slice(&[0x00, 0x01]); // QDCOUNT=1
            r.extend_from_slice(&(ips.len() as u16).to_be_bytes()); // ANCOUNT
            r.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // NSCOUNT=0, ARCOUNT=0
            r.extend_from_slice(&q[12..qend]); // original question
            for ip in &ips {
                r.extend_from_slice(&[0xc0, 0x0c]); // pointer to the name (offset 12)
                r.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]); // TYPE A, CLASS IN
                r.extend_from_slice(&[0x00, 0x00, 0x00, 0x1e]); // TTL 30s
                r.extend_from_slice(&[0x00, 0x04]); // RDLENGTH 4
                r.extend_from_slice(ip);
            }
            return Some(r);
        }
    }
    let resolved = if qtype == QTYPE_A || qtype == QTYPE_AAAA || ours {
        dns_resolve_for(&name, client)
    } else {
        None
    };
    match dns_action_owned(qtype, ours, resolved) {
        DnsAction::Answer(ip) => {
            let mut r = Vec::with_capacity(qend + 16);
            r.extend_from_slice(&q[0..2]); // original ID
            r.extend_from_slice(&[0x81, 0x80]); // flags: response + RA
            r.extend_from_slice(&[0x00, 0x01]); // QDCOUNT=1
            r.extend_from_slice(&[0x00, 0x01]); // ANCOUNT=1
            r.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // NSCOUNT=0, ARCOUNT=0
            r.extend_from_slice(&q[12..qend]); // original question
            r.extend_from_slice(&[0xc0, 0x0c]); // pointer to the name (offset 12)
            r.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]); // TYPE A, CLASS IN
            r.extend_from_slice(&[0x00, 0x00, 0x00, 0x1e]); // TTL 30s
            r.extend_from_slice(&[0x00, 0x04]); // RDLENGTH 4
            r.extend_from_slice(&ip);
            Some(r)
        }
        DnsAction::NoData => Some(negative_reply(q, qend, RCODE_NOERROR)),
        DnsAction::NxDomain => Some(negative_reply(q, qend, RCODE_NXDOMAIN)),
        DnsAction::Forward => {
            // External name: forwards and, if it's on an FQDN allowlist, learns the
            // response's A-records into the egress nft set (before returning it).
            let resp = forward_dns(q)?;
            if bare_name_upstream_servfail(&name, &resp) {
                let mut r = negative_reply(q, qend, RCODE_NXDOMAIN);
                r[2] &= !0x04; // not authoritative: the upstream decided
                return Some(r);
            }
            snoop_fqdn(&name, &resp);
            Some(resp)
        }
    }
}

/// Whether to pass an upstream SERVFAIL for `name` on as NXDOMAIN: only for a
/// single-label name (no dot), which is not ours, since the caller only asks
/// for forwarded names.
///
/// BUG FIXED (2026-12-10): `getaddrinfo()` reads SERVFAIL as a temporary
/// failure (EAI_AGAIN, "try again") and NXDOMAIN as "no such name"
/// (EAI_NONAME). The host's systemd-resolved answers SERVFAIL for every
/// single-label name by default (`ResolveUnicastSingleLabel=no`), so a
/// workload that looked up a peer that does not exist was told to retry,
/// while the same lookup on the host said the name does not exist. Measured
/// on this host: delonix, podman and docker on a user-defined network all
/// gave SERVFAIL; docker on its default bridge gave NXDOMAIN. The name is
/// still forwarded first, so a single-label name the upstream DOES resolve
/// (a LAN router's `nas`) keeps working; only the failure is translated. The
/// cost, accepted on 2026-12-10: with the upstream itself broken, a
/// single-label name reads "does not exist" instead of "try again". A dotted
/// name keeps the upstream's answer unchanged.
fn bare_name_upstream_servfail(name: &str, resp: &[u8]) -> bool {
    const RCODE_SERVFAIL: u8 = 2;
    let n = name.trim_end_matches('.');
    !n.is_empty()
        && !n.contains('.')
        && resp.len() >= 4
        && resp[2] & 0x80 != 0
        && resp[3] & 0x0f == RCODE_SERVFAIL
}

/// Forwards the raw query to the upstream — the slirp's DNS, which resolves
/// with the HOST's own resolver configuration — and returns the response.
///
/// There is no second upstream. A hard-coded `1.1.1.1` used to be tried when
/// the slirp's did not answer, which sent every workload name lookup on the
/// node to a public resolver the operator never chose, bypassing the host's
/// split-horizon and its egress policy, without a line saying so (2026-12-02
/// production review). A resolver that does not answer is a SERVFAIL the
/// workload can see and retry, not a reason to change where queries go.
fn forward_dns(q: &[u8]) -> Option<Vec<u8>> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .ok()?;
    // `connect()` + `send`/`recv` instead of `send_to`/`recv_from`: the
    // socket used to accept the FIRST datagram to reach its ephemeral port
    // from ANYONE (the source was read into `_`, and neither the transaction
    // id nor the question was checked against what we sent). Any container
    // able to guess the port within the 3s window could beat the upstream
    // and have its forged answer handed straight to another container — the
    // classic off-path poisoning shape. A connected UDP socket makes the
    // KERNEL drop anything not from this upstream, which costs nothing.
    sock.connect(format!("{}:53", crate::SLIRP_DNS)).ok()?;
    sock.send(q).ok()?;
    let mut buf = [0u8; 1500];
    let n = sock.recv(&mut buf).ok()?;
    Some(buf[..n].to_vec())
}

/// The standard service name of a workload: `<name>.<namespace>.svc.delonix.internal`
/// (ADR-0048). One spelling for every kind, derived from two facts the record already
/// holds — never stored, so it cannot drift from the workload.
pub fn service_fqdn(name: &str, namespace: &str) -> String {
    format!("{name}.{namespace}.svc.delonix.internal")
}

/// Resolves an ingress name (container OR VM) → IPv4. Accepts `name` and
/// `name.delonix.io`. Reads the containers' records and the VMs' metas.
/// Splits an internal DNS name into `(container, optional_namespace)`. Accepts the
/// schemes: `<name>`, `<name>.delonix.io` (legacy, any namespace) and
/// `<name>.<namespace>.delonix.internal` (with namespace verification). PURE
/// (testable). Returns `None` if it ends up empty.
pub fn parse_internal_name(name: &str) -> Option<(String, Option<String>)> {
    let n = name.trim_end_matches('.').to_lowercase();
    // The standard service name, `<name>.<namespace>.svc.delonix.internal` (ADR-0048).
    // Matched FIRST and only with exactly two labels before `.svc`: read the ordinary
    // way, `web.data.svc` would split as name `web.data` in namespace `svc`. One label
    // (`x.svc.delonix.internal`) is still the old form with a namespace called `svc`,
    // so an existing namespace of that name keeps working.
    if let Some(core) = n.strip_suffix(".svc.delonix.internal") {
        if let Some((cname, ns)) = core.rsplit_once('.') {
            if !cname.is_empty() && !cname.contains('.') && !ns.is_empty() {
                return Some((cname.to_string(), Some(ns.to_string())));
            }
        }
    }
    // ONLY `.delonix.internal` does namespace matching (`<name>.<namespace>`) — an
    // EXTERNAL domain `foo.com` CANNOT be hijacked by a container 'foo' in the
    // 'com' namespace. Container names have no `.`, so the last segment is the
    // namespace.
    if let Some(core) = n.strip_suffix(".delonix.internal") {
        if core.is_empty() {
            return None;
        }
        return match core.rsplit_once('.') {
            Some((cname, ns)) if !cname.is_empty() && !ns.is_empty() => {
                Some((cname.to_string(), Some(ns.to_string())))
            }
            _ => Some((core.to_string(), None)),
        };
    }
    // `.delonix.io` (legacy) and SIMPLE names: match the WHOLE name, without splitting into
    // namespace (preserves the old behavior — a `foo.com` with no container 'foo.com'
    // doesn't match and forwards).
    let core = n.strip_suffix(".delonix.io").unwrap_or(&n);
    if core.is_empty() {
        return None;
    }
    Some((core.to_string(), None))
}

/// How long a built ingress-DNS index is trusted before a query pays for a
/// rebuild. BUG FIXED: `dns_resolve` used to do a full directory scan + JSON
/// parse of EVERY container/VM record (plus, per VM lacking a static IP, its own
/// `ip neigh show` subprocess exec) on EVERY single query — including queries
/// for entirely external domains, since `parse_internal_name` never returns
/// `None` for a bare hostname. On a node running many containers this made
/// every DNS lookup (even a miss forwarded upstream) pay for an O(n) scan
/// first. The index is now rebuilt at most once per `DNS_INDEX_TTL`; each query
/// does an O(1) `HashMap` lookup instead. The age alone was not enough: a
/// lookup straight after `container rename` read the index built before it and
/// missed the new name (SERVFAIL, measured 9 in 10). Container changes now
/// invalidate the index at once through [`dns_containers_generation`]; this
/// limit remains for what that directory does not cover.
const DNS_INDEX_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// Namespaced key: only a query that explicitly asks for `<name>.<namespace>.
/// delonix.internal` matches this — mirrors the `continue`-past-mismatched-
/// namespace behavior the original per-query scan had (no silent fallback to a
/// same-named container in a DIFFERENT namespace).
fn dns_index_ns_key(name: &str, ns: &str) -> String {
    format!("{name}@{}", ns.to_lowercase())
}

/// VM key space, kept DISTINCT from the container key space (`vm:` prefix) so a
/// VM and a container that share a name never collide on one `by_key` entry — a
/// container `web` and a VM `web` are two resources, and the resolver tries the
/// container key first, then the VM key, for every lookup form (the same
/// container-first priority the original two-section scan had).
///
/// The bare form, the last-resort fallback.
fn dns_index_vm_key(name: &str) -> String {
    format!("vm:{name}")
}

/// The per-namespace VM key — the `vm:`-prefixed sibling of
/// [`dns_index_ns_key`]. Since ADR-0086 D7 a VM is keyed per namespace, so
/// `web@prod` and `web@staging` are two VMs; keeping the `vm:` prefix is what
/// stops a VM's `web@prod` from overwriting a container's `web@prod`.
fn dns_index_vm_ns_key(name: &str, ns: &str) -> String {
    format!("vm:{name}@{}", ns.to_lowercase())
}

/// The default (shared) namespace. Reachable from every namespace by design —
/// see ADR-0011 §5 for why that stays true and why it is not the leak.
const NS_DEFAULT: &str = "default";

/// Does a workload in this state still ANSWER to its name?
///
/// Only the states that still hold the address: `Running`, `Paused` (frozen
/// processes, the netns and the veth are untouched) and `Created` (attached,
/// about to start — excluding it would blank out a name during every start).
///
/// Everything else is dead and must NOT resolve. `Failed(code)` and the legacy
/// `Exited` serialize as OBJECTS rather than strings, so they arrive here as
/// `None` — which is also what a record with no state at all looks like, and
/// both should stop answering. Fail-closed is the right default for the
/// question "is this address still yours?": an NXDOMAIN makes a client fail
/// fast, a stale address makes it wait for a timeout against a service that is
/// gone — or reach whichever workload got that address next.
fn dns_state_serves(status: Option<&str>) -> bool {
    matches!(status, Some("Running") | Some("Paused") | Some("Created"))
}

/// Whether a container may be a backend of a `kind: Service`.
///
/// Running is not ready. A name resolves as soon as the container is alive (a
/// client of ONE container wants the address early); a Service load-spreads, so
/// handing out a member that is `Starting` or `Unhealthy` sends a share of the
/// traffic to something that cannot answer. A container with no health check
/// declared has nothing to wait for: it is ready when it runs. A paused or
/// not-yet-started one is never a backend.
pub(crate) fn service_member_ready(
    status: Option<&str>,
    has_health_check: bool,
    health: Option<&str>,
) -> bool {
    if status != Some("Running") {
        return false;
    }
    !has_health_check || health == Some("healthy")
}

/// One resolvable name, with everything needed to decide WHO may resolve it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DnsEntry {
    ip: [u8; 4],
    ns: String,
    /// Inbound-allow CIDRs already persisted in the workload's firewall — i.e.
    /// what a `kind: Dependency` opened. Carried here so the resolver can mirror
    /// the dataplane instead of keeping a second, drift-prone opinion about
    /// reachability (ADR-0011 §1).
    allow_in: Vec<(u32, u32)>,
    /// The workload's address on EACH network it is attached to: the primary
    /// one and every `network connect`. Empty when the record does not say
    /// (a VM), and then `ip` is answered as before. See [`dns_pick_addr`].
    nets: Vec<(String, [u8; 4])>,
}

/// The networks of the workload that owns a querying address: `via` is the
/// network that address sits on, `all` every network the workload is on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ClientNets {
    via: String,
    all: Vec<String>,
}

/// The built index: names to entries, plus the reverse map used to place the
/// CLIENT (its source address is all we get from `recv_from`).
#[derive(Default)]
struct DnsIndex {
    by_key: std::collections::HashMap<String, DnsEntry>,
    ns_of_ip: std::collections::HashMap<[u8; 4], String>,
    /// Every namespace with at least one workload on this node. Used to decide
    /// whether `<something>.<ns>` is a name of OURS — without it, a short
    /// qualified name that does not resolve would be forwarded upstream,
    /// carrying the tenant's namespace out of the node. Same reasoning as
    /// `.delonix.internal` never leaving.
    known_ns: std::collections::HashSet<String>,
    /// `kind: Service` entries, keyed the SAME way as a container's namespaced
    /// key (`dns_index_ns_key`) — a `Service` only ever resolves fully
    /// qualified (`<name>.<namespace>.delonix.internal`), so there is no bare
    /// form to also index.
    services: std::collections::HashMap<String, ServiceDnsEntry>,
    /// Per-CLIENT directed-DNS allowlist (`--knows`/`--knows-none`), keyed by
    /// the client's own address. ABSENT = no restriction (resolve everything,
    /// the default). `Some([])` = `--knows-none` (resolve no other peer).
    /// `Some([names])` = resolve only those. Persisted in the record as
    /// `dns_knows` and, until now, written and never read — the flag was
    /// accepted and silently did nothing, the failure shape this repo removes.
    /// A presence-in-map convention: only a RESTRICTED client appears here.
    knows_of_ip: std::collections::HashMap<[u8; 4], Vec<String>>,
    /// Which networks the workload owning an address is on — for every one of
    /// its addresses, so a multi-homed client is placed whichever interface it
    /// asks from.
    nets_of_ip: std::collections::HashMap<[u8; 4], ClientNets>,
}

/// Parses `a.b.c.d/len` into `(network, mask)`. A bare address is `/32`.
fn parse_cidr(s: &str) -> Option<(u32, u32)> {
    let s = s.trim();
    if s.is_empty() || s == "*" {
        return Some((0, 0)); // any
    }
    let (addr, len) = match s.split_once('/') {
        Some((a, l)) => (a, l.parse::<u32>().ok()?),
        None => (s, 32),
    };
    if len > 32 {
        return None;
    }
    let o = parse_v4(addr)?;
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    Some((u32::from_be_bytes(o) & mask, mask))
}

fn cidr_contains(cidr: (u32, u32), ip: [u8; 4]) -> bool {
    let (net, mask) = cidr;
    u32::from_be_bytes(ip) & mask == net
}

/// The CIDR of an inbound `allow`, as far as NAME VISIBILITY is concerned —
/// `None` when the rule must not widen it.
///
/// A rule allowing the whole world (`0.0.0.0/0`, `*`, empty) is a port-level
/// decision — "this port is open" — and NOT "publish this name to every
/// tenant". Letting it through would quietly restore the global visibility
/// ADR-0011 removes, through the single most common firewall rule there is.
/// Kept here, next to the parsing, so the index and the tests cannot disagree
/// about it.
fn scoping_allow_cidr(src: &str) -> Option<(u32, u32)> {
    parse_cidr(src).filter(|(_, mask)| *mask != 0)
}

/// May a client sitting in `client_ns` (at `client_ip`) resolve this entry?
/// PURE — the whole point of ADR-0011 is a decision that mirrors the dataplane,
/// and a decision worth trusting is one that can be tested as a table.
fn dns_scope_allows(entry: &DnsEntry, client_ns: &str, client_ip: [u8; 4]) -> bool {
    // Same namespace: the dataplane accepts (`@dlxns_<ns>`).
    if entry.ns.eq_ignore_ascii_case(client_ns) {
        return true;
    }
    // The shared namespace is reachable from anywhere, by design.
    if entry.ns.eq_ignore_ascii_case(NS_DEFAULT) {
        return true;
    }
    // Explicitly opened for this client — `kind: Dependency`. Without this, a
    // dependency that crosses namespaces would work by address and not by name,
    // which is the "accepted and then ignored" shape this repo keeps removing.
    entry.allow_in.iter().any(|c| cidr_contains(*c, client_ip))
}

/// Which of the entry's addresses THIS client gets — or `None` when it shares
/// no network with it. PURE, a table like [`dns_scope_allows`].
///
/// BUG FIXED (2026-12-10), two halves of one omission: the index held a single
/// address per workload and knew nothing about networks.
/// * A client on `d1` resolved a container that is only on `d2`, in the same
///   namespace, to an address it cannot reach — networks are isolated at L3,
///   so `ping` failed while the name answered. That publishes the inventory of
///   every network to every other one (`security-dns-across-networks`); docker
///   resolves names only inside a network.
/// * A container on `d1` that was `network connect`ed to `d2` resolved, from
///   `d2`, to its `d1` address, which `d2` cannot reach either. docker answers
///   the address on the shared network.
///
/// Rules, in order: an entry that does not list its networks (a VM) or a
/// client we cannot place keeps the old answer; the client's own address is
/// itself; the address on the network the query came from; any network the two
/// share; an inbound allow opened for this client (`kind: Dependency`) keeps
/// the primary address; otherwise nothing, which the caller answers NXDOMAIN.
fn dns_pick_addr(
    entry: &DnsEntry,
    client_ip: [u8; 4],
    client: Option<&ClientNets>,
) -> Option<[u8; 4]> {
    let Some(client) = client else {
        return Some(entry.ip);
    };
    if entry.nets.is_empty() {
        return Some(entry.ip);
    }
    if entry.nets.iter().any(|(_, a)| *a == client_ip) {
        return Some(client_ip);
    }
    if let Some((_, a)) = entry.nets.iter().find(|(n, _)| *n == client.via) {
        return Some(*a);
    }
    if let Some((_, a)) = entry.nets.iter().find(|(n, _)| client.all.contains(n)) {
        return Some(*a);
    }
    if entry.allow_in.iter().any(|c| cidr_contains(*c, client_ip)) {
        return Some(entry.ip);
    }
    None
}

/// DIRECTED-DNS filter (`--knows`/`--knows-none`): may THIS client resolve the
/// peer it is asking for? A SECOND gate after `dns_scope_allows` and, unlike it,
/// a restriction the CLIENT places on itself rather than one the target places
/// on who may see it.
///
/// `knows` is the client's allowlist as stored in its record: `None` (absent
/// from the index) = no restriction, resolve everything (the default);
/// `Some([])` = `--knows-none`, resolve no other peer; `Some([names])` = resolve
/// only those names. A client always resolves ITSELF (`target_ip == client_ip`)
/// — `--knows-none` means "no OTHER container", and a workload looking itself up
/// by name must not break. Matching is on the peer's bare container label, so
/// both the bare query (`db`) and a qualified one (`db.prod`, whose `cname` is
/// `db.prod`) check against `knows=[db]`. PURE, so the decision is a test table.
fn dns_knows_allows(
    knows: Option<&Vec<String>>,
    target_cname: &str,
    target_ip: [u8; 4],
    client_ip: [u8; 4],
) -> bool {
    let Some(list) = knows else {
        return true; // no restriction
    };
    if target_ip == client_ip {
        return true; // always resolve oneself
    }
    // The peer's bare label: `db.prod` → `db`, `db` → `db`. The allowlist names
    // containers, which carry no dots of their own.
    let bare = target_cname.split('.').next().unwrap_or(target_cname);
    list.iter()
        .any(|k| k.eq_ignore_ascii_case(bare) || k.eq_ignore_ascii_case(target_cname))
}

/// Parses `ip -o neigh show` output into `(lowercased line, ip)` pairs — same
/// substring-match semantics `neigh_ip_local` always used, just decomposed so
/// the table is fetched ONCE per index build instead of once per VM per query.
fn parse_neigh_table(raw: &str) -> Vec<(String, String)> {
    raw.lines()
        .filter_map(|line| {
            let ip = line.split_whitespace().next()?;
            ip.contains('.')
                .then(|| (line.to_lowercase(), ip.to_string()))
        })
        .collect()
}

fn neigh_table_lookup(table: &[(String, String)], mac: &str) -> Option<String> {
    let mac = mac.to_lowercase();
    table
        .iter()
        .find(|(line, _)| line.contains(&mac))
        .map(|(_, ip)| ip.clone())
}

/// Builds the full ingress-DNS index from disk (containers + VMs). Real
/// filesystem/subprocess I/O — called at most once per `DNS_INDEX_TTL` by
/// [`dns_index`], never directly from a query.
fn build_dns_index() -> DnsIndex {
    let mut idx = DnsIndex::default();
    // Collected alongside the container loop below, for the `kind: Service`
    // pass at the end — a SECOND directory read would just re-parse the same
    // files this loop already opened.
    // What `service_lb::service_backends` needs of each serving container — the
    // ONE evaluation of a Service's selector, shared with the VIP dataplane
    // (ADR-0066 D7).
    let mut container_summaries: Vec<crate::service_lb::Member> = Vec::new();
    // containers: <base>/containers/*.json (name + ip [+ namespace + firewall])
    if let Ok(rd) = std::fs::read_dir(base_root().join("containers")) {
        for e in rd.flatten() {
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(e.path()).unwrap_or_default(),
            ) else {
                continue;
            };
            let Some(name) = v["name"].as_str().map(|s| s.to_lowercase()) else {
                continue;
            };
            let Some(ip) = v["ip"].as_str().and_then(parse_v4) else {
                continue;
            };
            let ns = v["namespace"].as_str().unwrap_or(NS_DEFAULT).to_string();
            // What an explicit inbound `allow` opened for this workload — the
            // only thing that lets a client in ANOTHER namespace resolve it
            // (ADR-0011 §1). Read straight from the persisted firewall so there
            // is no second opinion about reachability to drift from.
            let allow_in: Vec<(u32, u32)> = v["firewall"]["rules"]
                .as_array()
                .map(|rules| {
                    rules
                        .iter()
                        .filter(|r| {
                            r["dir"].as_str().unwrap_or("in") == "in"
                                && r["action"].as_str().unwrap_or("allow") == "allow"
                        })
                        .filter_map(|r| scoping_allow_cidr(r["src"].as_str().unwrap_or_default()))
                        .collect()
                })
                .unwrap_or_default();
            // A DEAD workload must not keep answering. Measured before the fix:
            // a container that exited on its own kept `ip` in its record and
            // `nslookup` kept handing that address out — so a caller connected
            // to a service that no longer exists and waited for a timeout
            // instead of failing fast on NXDOMAIN. Worse, the lease is released
            // back to the IPAM, so the name of a dead service can come to point
            // at whatever workload is given that address next.
            if !dns_state_serves(v["status"].as_str()) {
                continue;
            }
            // A `Service` selects live containers only — same "must actually
            // be serving" rule as everything else in this index. Read from
            // the persisted labels, not from the `kind: Service` document:
            // the document names a SELECTOR, and what it selects lives on
            // the container's own record.
            let container_labels: std::collections::BTreeMap<String, String> = v["labels"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let ready = service_member_ready(
                v["status"].as_str(),
                !v["health"].is_null(),
                v["health_state"]["health"].as_str(),
            );
            container_summaries.push(crate::service_lb::Member {
                name: name.clone(),
                namespace: ns.clone(),
                ip: std::net::Ipv4Addr::from(ip).to_string(),
                labels: container_labels,
                serving: ready,
                has_health_check: !v["health"].is_null(),
                health: v["health_state"]["health"].as_str().map(str::to_string),
                running: v["status"].as_str() == Some("Running"),
            });
            // Every network this container is on, with its address there.
            let mut nets: Vec<(String, [u8; 4])> = Vec::new();
            if let Some(n) = v["network"].as_str().filter(|n| !n.is_empty()) {
                nets.push((n.to_string(), ip));
            }
            if let Some(extra) = v["extra_networks"].as_array() {
                for x in extra {
                    if let (Some(n), Some(a)) =
                        (x["network"].as_str(), x["ip"].as_str().and_then(parse_v4))
                    {
                        nets.push((n.to_string(), a));
                    }
                }
            }
            let all: Vec<String> = nets.iter().map(|(n, _)| n.clone()).collect();
            for (n, a) in &nets {
                idx.nets_of_ip.entry(*a).or_insert(ClientNets {
                    via: n.clone(),
                    all: all.clone(),
                });
                // An extra interface's address is this namespace's too: a
                // query from it was placed nowhere and scoped as `default`.
                idx.ns_of_ip.entry(*a).or_insert(ns.clone());
            }
            let entry = DnsEntry {
                ip,
                ns: ns.clone(),
                allow_in,
                nets,
            };
            // Bare key: with names now unique per (namespace, name), a bare
            // collision is possible ON PURPOSE — two tenants may both own `db`.
            // Both are indexed under the namespaced key, and the scope check is
            // what picks the right one for the asker; the bare key keeps only
            // the first as a fallback for clients we cannot place.
            idx.by_key.entry(name.clone()).or_insert(entry.clone());
            idx.by_key
                .entry(dns_index_ns_key(&name, &ns))
                .or_insert(entry.clone());
            // Reverse map: the client is identified by its source address.
            idx.ns_of_ip.entry(ip).or_insert(ns.clone());
            idx.known_ns.insert(ns.to_lowercase());
            // Directed-DNS allowlist (`--knows`/`--knows-none`): what THIS
            // container, as a CLIENT, is allowed to resolve. Only recorded when
            // the field is an array — `null`/absent means no restriction and
            // stays out of the map. An empty array is `--knows-none`.
            if let Some(arr) = v["dns_knows"].as_array() {
                let list: Vec<String> = arr
                    .iter()
                    .filter_map(|x| x.as_str())
                    .map(|s| s.to_lowercase())
                    .collect();
                idx.knows_of_ip.entry(ip).or_insert(list);
            }
            // Network aliases (`--network-alias`, `networkAlias:`). They were
            // persisted from the start and NOTHING ever read them: the option
            // was accepted and silently did nothing, which is the failure shape
            // this repo keeps removing. Same scoping as the real name, and
            // `or_insert` so an alias can never displace a container that
            // genuinely owns that name.
            if let Some(aliases) = v["net_aliases"].as_array() {
                for a in aliases.iter().filter_map(|a| a.as_str()) {
                    let a = a.to_lowercase();
                    idx.by_key.entry(a.clone()).or_insert(entry.clone());
                    idx.by_key
                        .entry(dns_index_ns_key(&a, &ns))
                        .or_insert(entry.clone());
                }
            }
            // A pod resolves by its OWN name too (ADR-0011 §6): every member
            // shares the address, and the pod is the thing that owns it. The
            // name comes from the label the creator writes, not from parsing
            // the netns name.
            if let Some(pod) = v["labels"]["delonix.io/pod"].as_str() {
                let pod = pod.to_lowercase();
                idx.by_key.entry(pod.clone()).or_insert(entry.clone());
                idx.by_key
                    .entry(dns_index_ns_key(&pod, &ns))
                    .or_insert(entry);
            }
        }
    }
    // VMs: <base>/vms/*.json for `default`, plus <base>/vms/<ns>/*.json for every
    // other namespace (ADR-0086 D7) → IP via the neigh table (fetched once). A
    // `default` VM's seed dir (`vms/<name>/`) holds no `*.json`, so scanning the
    // subdirectories for records never mistakes a seed dir for a namespace.
    {
        let vms_dir = base_root().join("vms");
        let mut vm_records: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&vms_dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("json") {
                    vm_records.push(p);
                } else if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    if let Ok(sub) = std::fs::read_dir(&p) {
                        for se in sub.flatten() {
                            let sp = se.path();
                            if sp.extension().and_then(|x| x.to_str()) == Some("json") {
                                vm_records.push(sp);
                            }
                        }
                    }
                }
            }
        }
        let neigh_table: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
        for vm_path in vm_records {
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(&vm_path).unwrap_or_default(),
            ) else {
                continue;
            };
            let Some(name) = v["name"].as_str().map(|s| s.to_lowercase()) else {
                continue;
            };
            // Same rule as containers: a stopped VM keeps its recorded address
            // and must not keep answering to its name.
            if !dns_state_serves(v["status"].as_str()) {
                continue;
            }
            // Recorded IP first: a libvirt nat/bridge VM lives on the HOST's
            // virbr0 — its MAC never shows up in the holder's neigh table, so
            // without this branch those VMs simply didn't resolve.
            let ip = v["ip"]
                .as_str()
                .filter(|s| !s.is_empty())
                .and_then(parse_v4)
                .or_else(|| {
                    let mac = v["mac"].as_str()?;
                    let table = neigh_table.get_or_init(|| {
                        let raw =
                            crate::capture("ip", &["-o", "neigh", "show"]).unwrap_or_default();
                        parse_neigh_table(&raw)
                    });
                    neigh_table_lookup(table, mac).as_deref().and_then(parse_v4)
                });
            if let Some(ip) = ip {
                let ns = v["namespace"].as_str().unwrap_or(NS_DEFAULT).to_string();
                let entry = DnsEntry {
                    ip,
                    ns: ns.clone(),
                    allow_in: Vec::new(),
                    nets: Vec::new(),
                };
                // A VM is keyed PER NAMESPACE (ADR-0086 D7) in its OWN `vm:` key
                // space, so `web@prod` and `web@staging` resolve to their own VM
                // and neither overwrites a container of the same name. The bare
                // `vm:<name>` stays as the last-resort fallback (first-wins only
                // among same-bare-name VMs, which the namespaced key
                // disambiguates for any scoped query).
                idx.by_key
                    .entry(dns_index_vm_ns_key(&name, &ns))
                    .or_insert(entry.clone());
                idx.by_key.entry(dns_index_vm_key(&name)).or_insert(entry);
                idx.ns_of_ip.entry(ip).or_insert(ns);
            }
        }
    }
    // `kind: Service` (ADR-0032): each declared Service's selector is
    // evaluated against the live container set collected above — the SAME
    // freshness the rest of this index has (re-evaluated on every rebuild,
    // at most once per `DNS_INDEX_TTL`), which is MORE live than
    // `FirewallPolicy`'s own selector will be (apply-triggered only).
    for def in service_list() {
        // A `VirtualIP` Service answers ONE `A`, its VIP, whatever its backends
        // are doing (ADR-0066 D1): with none ready the VIP itself refuses, which
        // is the predictable unavailability the ADR asks for.
        let ips: Vec<[u8; 4]> = if def.service_type == crate::service_lb::ServiceType::VirtualIp {
            def.vip.as_deref().and_then(parse_v4).into_iter().collect()
        } else {
            crate::service_lb::service_backends(
                &def.namespace,
                &def.match_labels,
                &container_summaries,
            )
            .iter()
            .filter_map(|m| parse_v4(&m.ip))
            .collect()
        };
        // An empty match is not an error here (ADR-0032: "applies to nothing,
        // warns loudly, succeeds") — the warning is the CALLER's job (the
        // Kind's `apply`, which runs once and can log); the index just
        // reflects reality, which is an entry with zero backends.
        idx.services.insert(
            dns_index_ns_key(&def.name, &def.namespace),
            ServiceDnsEntry {
                ips,
                ns: def.namespace,
            },
        );
    }
    idx
}

/// Shortest gap between two forced rebuilds triggered by an unplaceable client.
/// A rebuild is a directory scan, so an unknown source must not be able to turn
/// DNS traffic into filesystem load; 200ms is far below the TTL and still makes
/// a container that started milliseconds ago resolvable on its FIRST lookup.
const DNS_INDEX_MIN_REBUILD: std::time::Duration = std::time::Duration::from_millis(200);

/// When the cached index was built, the generation of the containers
/// directory it was built from (see [`dns_containers_generation`]), and the
/// index itself.
type DnsCache = std::sync::Mutex<
    Option<(
        std::time::Instant,
        Option<std::time::SystemTime>,
        std::sync::Arc<DnsIndex>,
    )>,
>;

fn dns_index_cell() -> &'static DnsCache {
    static CACHE: std::sync::OnceLock<DnsCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn dns_index() -> std::sync::Arc<DnsIndex> {
    dns_index_within(DNS_INDEX_TTL)
}

/// The modification time of `<base>/containers`, or `None` when it cannot be
/// read. Every container record is written by `write_atomic` — a temporary
/// file in that same directory renamed over the record — so ANY change to any
/// container (a `rename`, a start, a stop, a new one, a removal) changes this
/// value. One `stat` per query is what lets the index follow those changes
/// immediately instead of up to `DNS_INDEX_TTL` late.
fn dns_containers_generation() -> Option<std::time::SystemTime> {
    std::fs::metadata(base_root().join("containers"))
        .and_then(|m| m.modified())
        .ok()
}

/// Whether a cached index may still be served: young enough AND built from the
/// containers directory as it is now.
///
/// BUG FIXED (2026-12-10): age was the only test. Right after `container
/// rename`, a query inside the 2 s window still read the index built before
/// the rename, so the NEW name was not in it — a bare name the index does not
/// know is forwarded upstream, which answers SERVFAIL — and the OLD name kept
/// resolving. Measured with an isolated root: 9 renames out of 10 gave
/// SERVFAIL for the new name on the lookup straight after. docker answers the
/// new name at once. The age limit stays for what the containers directory
/// does not cover (VM addresses learnt from `ip neigh`, `kind: Service`
/// documents).
fn dns_index_fresh(
    age: std::time::Duration,
    max_age: std::time::Duration,
    built_from: Option<std::time::SystemTime>,
    now: Option<std::time::SystemTime>,
) -> bool {
    age < max_age && built_from == now
}

/// The index, rebuilt if the cached one is older than `max_age` or the
/// containers directory changed since it was built.
fn dns_index_within(max_age: std::time::Duration) -> std::sync::Arc<DnsIndex> {
    let mut guard = dns_index_cell().lock().unwrap();
    // Read BEFORE the rebuild scans the directory: a write that lands during
    // the scan then leaves a generation that differs from this one, and the
    // next query rebuilds again instead of keeping a half-old index.
    let generation = dns_containers_generation();
    let fresh = guard
        .as_ref()
        .map(|(built_at, built_from, _)| {
            dns_index_fresh(built_at.elapsed(), max_age, *built_from, generation)
        })
        .unwrap_or(false);
    if !fresh {
        *guard = Some((
            std::time::Instant::now(),
            generation,
            std::sync::Arc::new(build_dns_index()),
        ));
    }
    guard.as_ref().unwrap().2.clone()
}

/// Which namespace a querying address belongs to. An address we cannot place is
/// scoped to the shared namespace — NEVER to the old unrestricted behaviour,
/// which is the leak this exists to close.
///
/// "Not in the index" is also what a container started INSIDE the TTL window
/// looks like, and the first thing a workload does is resolve; so an unplaceable
/// client buys one forced rebuild before we answer. Without it the isolation
/// would surface as start-up flakiness, and flaky isolation gets turned off.
fn dns_client_ns(client: Option<[u8; 4]>) -> String {
    let Some(ip) = client else {
        return NS_DEFAULT.to_string();
    };
    if let Some(ns) = dns_index().ns_of_ip.get(&ip) {
        return ns.clone();
    }
    if let Some(ns) = dns_index_within(DNS_INDEX_MIN_REBUILD).ns_of_ip.get(&ip) {
        return ns.clone();
    }
    NS_DEFAULT.to_string()
}

/// Resolves a name FOR A GIVEN CLIENT. `client` is the query's source address;
/// `None` means "caller could not tell", which is scoped like `default`.
///
/// BUG FIXED (ADR-0011): this used to take the name alone. The server had the
/// source address all along — `recv_from` returns it — and dropped it, so any
/// tenant could enumerate and address every workload of every other tenant by
/// name while the dataplane correctly refused the packets. Measured before the
/// fix: `client`@teamA resolved `webb`@teamB to its exact address, and the
/// resulting connection then hung, which is the worst of both outcomes.
/// Is this a name we are authoritative for? Either our own zone, or the short
/// `<name>.<namespace>` form naming a namespace that exists on this node. The
/// second half is why a short qualified miss answers NXDOMAIN instead of being
/// forwarded with the tenant's namespace attached.
fn dns_owns_name(name: &str) -> bool {
    if is_internal_zone(name) {
        return true;
    }
    let n = name.trim_end_matches('.').to_lowercase();
    match n.split_once('.') {
        // Only a SINGLE label before the namespace: `api.loja` is ours to
        // answer, `api.github.com` is not, and a container called `api` in a
        // namespace called `com` must never make us claim `github.com`.
        Some((head, ns)) => {
            !head.is_empty() && !ns.contains('.') && dns_index().known_ns.contains(ns)
        }
        None => false,
    }
}

fn dns_resolve_for(name: &str, client: Option<[u8; 4]>) -> Option<[u8; 4]> {
    let (cname, want_ns) = parse_internal_name(name)?;
    // `dns_client_ns` FIRST: it forces an index rebuild when the client is not
    // yet placed (a container's first lookup, inside the TTL window). Capturing
    // `idx` only after means the directed-DNS allowlist below reads the SAME
    // fresh index — otherwise a just-started `--knows-none` client would miss
    // its own allowlist and resolve everything on its first query.
    let client_ns = dns_client_ns(client);
    let idx = dns_index();
    let client_ip = client.unwrap_or([0, 0, 0, 0]);
    // The client's directed-DNS allowlist (`--knows`). Absent = no restriction.
    let client_knows = idx.knows_of_ip.get(&client_ip);
    let client_nets = idx.nets_of_ip.get(&client_ip);
    // The address this client gets for a peer it may know about, or `None`.
    let reach = |e: &DnsEntry| {
        dns_pick_addr(e, client_ip, client_nets)
            .filter(|a| dns_knows_allows(client_knows, &cname, *a, client_ip))
    };
    let answer = |e: &DnsEntry| {
        if dns_scope_allows(e, &client_ns, client_ip) {
            reach(e)
        } else {
            None
        }
    };

    if let Some(ns) = &want_ns {
        // Fully-qualified: the namespace is named, so it must BE the one asked
        // for — and the asker must be allowed to see it. Container first, then
        // the VM in that namespace (distinct `vm:` key, ADR-0086 D7).
        return idx
            .by_key
            .get(&dns_index_ns_key(&cname, ns))
            .or_else(|| idx.by_key.get(&dns_index_vm_ns_key(&cname, ns)))
            .and_then(answer);
    }
    // `<name>.<namespace>` — the SHORT qualified form. k8s gives it through
    // `search` domains in `resolv.conf`; doing it here instead keeps the
    // container's `resolv.conf` a single line and, more importantly, avoids
    // search-domain expansion appending our suffix to every external lookup
    // that misses. Only tried when the whole string did not already resolve as
    // a name of its own, so a container legitimately named `api.loja` (names
    // cannot contain dots, but a VM's can) is never shadowed.
    if let Some((short, ns)) = cname.split_once('.') {
        if !idx.by_key.contains_key(&cname) {
            if let Some(a) = idx
                .by_key
                .get(&dns_index_ns_key(short, ns))
                .or_else(|| idx.by_key.get(&dns_index_vm_ns_key(short, ns)))
                .and_then(answer)
            {
                return Some(a);
            }
        }
    }
    // Bare name: the asker's OWN namespace first. This is what makes two tenants
    // able to both own `db` and each get their own — container, then VM. Scope
    // is implicit (same namespace), but the client's `--knows` allowlist still
    // applies: `--knows-none` must not resolve a same-namespace peer either.
    if let Some(e) = idx
        .by_key
        .get(&dns_index_ns_key(&cname, &client_ns))
        .or_else(|| idx.by_key.get(&dns_index_vm_ns_key(&cname, &client_ns)))
    {
        // Found in the asker's own namespace: that is THE answer. Not falling
        // through to the bare key, which could hand back the same name from
        // another namespace when this one is on another network.
        return reach(e);
    }
    if let Some(a) = idx.by_key.get(&cname).and_then(answer) {
        return Some(a);
    }
    idx.by_key.get(&dns_index_vm_key(&cname)).and_then(answer)
}

/// Resolves a `kind: Service` name to its FULL backend set (ADR-0032) —
/// kept as a sibling to `dns_resolve_for` rather than folded into it, so the
/// container/VM path above (one IP, one shape of caller) never has to change
/// to accommodate a multi-IP answer it does not need. Only the fully-qualified
/// `<service>.<namespace>.delonix.internal` form resolves a Service — there is
/// no bare or short-qualified form, unlike a container/VM name.
///
/// Cross-namespace resolution is refused, same as any other DNS entry
/// (ADR-0011): a `Service` is not an exemption from the isolation model, and
/// v1 has nothing equivalent to `kind: Dependency` to widen it explicitly.
fn dns_resolve_multi_for(name: &str, client: Option<[u8; 4]>) -> Option<Vec<[u8; 4]>> {
    let (cname, Some(ns)) = parse_internal_name(name)? else {
        return None;
    };
    // `dns_client_ns` first (forces a rebuild for an unplaced client), then a
    // fresh index — same ordering reason as `dns_resolve_for`.
    let client_ns = dns_client_ns(client);
    let idx = dns_index();
    let entry = idx.services.get(&dns_index_ns_key(&cname, &ns))?;
    if !entry.ns.eq_ignore_ascii_case(&client_ns) && !entry.ns.eq_ignore_ascii_case(NS_DEFAULT) {
        return None;
    }
    // A client's `--knows` allowlist gates Services too: a multi-IP answer never
    // carries a self-match, so `--knows-none` resolves no Service and `--knows`
    // resolves only a named one.
    let client_ip = client.unwrap_or([0, 0, 0, 0]);
    if !dns_knows_allows(
        idx.knows_of_ip.get(&client_ip),
        &cname,
        [0, 0, 0, 0],
        client_ip,
    ) {
        return None;
    }
    if entry.ips.is_empty() {
        return None;
    }
    // Rotated by a counter so consecutive queries do not always favor the
    // same backend (ADR-0032) — a client that resolves once and holds a
    // long-lived connection does not get rebalanced mid-connection, the same
    // limitation any DNS-based load balancing has (k8s headless Service
    // included), and an explicit trade-off rather than a silent one.
    static ROTATE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let start = ROTATE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % entry.ips.len();
    let mut rotated = entry.ips[start..].to_vec();
    rotated.extend_from_slice(&entry.ips[..start]);
    Some(rotated)
}

fn parse_v4(s: &str) -> Option<[u8; 4]> {
    let o: Vec<u8> = s.split('.').filter_map(|p| p.parse().ok()).collect();
    if o.len() == 4 {
        Some([o[0], o[1], o[2], o[3]])
    } else {
        None
    }
}

// ---- IPv6 SLAAC: Router Advertisements emitter (no radvd, which isn't there) ----

/// **Router Advertisements emitter** — runs in a holder thread; every ~8s
/// sends an RA (ICMPv6 type 134) to `ff02::1` on EACH ingress bridge, with the
/// network's ULA `/64` prefix (flags A+L → SLAAC). VMs and containers auto-configure
/// an IPv6 from the prefix. Replaces radvd (nonexistent/rootless-hostile).
///
/// Started ONLY under `DELONIX_ENABLE_IPV6=1` — [`control_plane_threads`] is the
/// gate and carries the reasoning. Reaching this function at all means someone
/// accepted an IPv6 dataplane that no firewall rule governs.
fn ra_sender_main() {
    // SAFETY: creates a raw ICMPv6 socket (CAP_NET_RAW in the infra netns).
    let fd = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_RAW, libc::IPPROTO_ICMPV6) };
    if fd < 0 {
        return;
    }
    let hops: libc::c_int = 255; // RA requires hop limit 255
                                 // SAFETY: setsockopt on a valid fd with an integer.
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IPV6,
            libc::IPV6_MULTICAST_HOPS,
            &hops as *const _ as *const libc::c_void,
            4,
        );
    }
    loop {
        // Read each round: the host can gain or lose its v6 uplink while the
        // holder runs, and the next RA (8 s) carries the change.
        let lifetime =
            ra_router_lifetime(std::fs::read_to_string(HOST_IPV6_ROUTES).ok().as_deref());
        let mtus = overlay_mtus();
        for (br, prefix) in ra_bridges() {
            let cname = match std::ffi::CString::new(br.clone()) {
                Ok(c) => c,
                Err(_) => continue,
            };
            // SAFETY: if_nametoindex with a valid C name.
            let idx = unsafe { libc::if_nametoindex(cname.as_ptr()) };
            if idx == 0 {
                continue;
            }
            // SAFETY: sets the multicast output interface.
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::IPPROTO_IPV6,
                    libc::IPV6_MULTICAST_IF,
                    &idx as *const _ as *const libc::c_void,
                    4,
                );
            }
            let pkt = build_ra(&prefix, lifetime, mtus.get(&br).copied());
            // sockaddr_in6 for ff02::1 (all-nodes).
            // SAFETY: zeroes and fills a valid sockaddr_in6; sendto with correct sizes.
            unsafe {
                let mut dst: libc::sockaddr_in6 = std::mem::zeroed();
                dst.sin6_family = libc::AF_INET6 as u16;
                dst.sin6_addr.s6_addr =
                    std::net::Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1).octets();
                libc::sendto(
                    fd,
                    pkt.as_ptr() as *const libc::c_void,
                    pkt.len(),
                    0,
                    &dst as *const _ as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in6>() as u32,
                );
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(8));
    }
}

/// Ingress bridges + their ULA `/64` prefix (16 bytes, host zeroed), read from the
/// infra netns's address table.
fn ra_bridges() -> Vec<(String, [u8; 16])> {
    let mut out = Vec::new();
    let links = crate::capture("ip", &["-o", "link", "show", "type", "bridge"]).unwrap_or_default();
    for line in links.lines() {
        let name = line
            .split(':')
            .nth(1)
            .map(|s| s.trim().split('@').next().unwrap_or("").trim())
            .unwrap_or("");
        if name != INFRA_BRIDGE && !name.starts_with("dlxn") {
            continue;
        }
        let addrs =
            crate::capture("ip", &["-6", "-o", "addr", "show", "dev", name]).unwrap_or_default();
        // Every ULA `/64` on the bridge: the derived `fd00:<group>::/64` and, since
        // ADR-0112 step 2, the network's own prefix — a bridge carries both while
        // workloads from before the upgrade are still attached to it.
        for tok in addrs.split_whitespace() {
            let ipstr = tok.split('/').next().unwrap_or("");
            if let Ok(v6) = ipstr.parse::<std::net::Ipv6Addr>() {
                if v6.segments()[0] & 0xfe00 != 0xfc00 {
                    continue;
                }
                let mut b = v6.octets();
                for x in b.iter_mut().skip(8) {
                    *x = 0; // only the /64
                }
                if !out.iter().any(|(n, p)| n == name && *p == b) {
                    out.push((name.to_string(), b));
                }
            }
        }
    }
    out
}

/// The HOST's IPv6 routing table, read from inside the holder. The holder
/// unshares the user, net and mount namespaces but not the pid one, so pid 1
/// is still the host's init and its `net/` is the host's network namespace —
/// the one slirp4netns sends v6 egress out of.
const HOST_IPV6_ROUTES: &str = "/proc/1/net/ipv6_route";

/// The default-router lifetime to announce, in seconds. PURE.
///
/// e2e 2026-12-08: a VM got a default v6 route from this RA on a host with no
/// v6 uplink, so outbound v6 went into a black hole (`curl -6` hung until its
/// timeout instead of failing at once and letting the client fall back to v4).
/// The RA said «I am your default router» for a path that leads nowhere. With
/// no usable default route on the host, the lifetime is 0: RFC 4861 §4.2, the
/// node is not a default router. The prefix option is untouched, so SLAAC,
/// east-west v6 and v6 to the holder keep working; only the Internet route
/// goes, and comes back on the next RA once the host has one.
///
/// `None` (the table could not be read) keeps the old 1800: not knowing is not
/// evidence that the uplink is missing.
fn ra_router_lifetime(host_ipv6_routes: Option<&str>) -> u16 {
    match host_ipv6_routes {
        Some(table) if !has_default_v6_route(table) => 0,
        _ => 1800,
    }
}

/// Whether a `/proc/net/ipv6_route` table holds a default route that can carry
/// traffic. PURE. Columns: destination, its length, source, its length, next
/// hop, metric, refcount, use, flags, device. The kernel always lists a `::/0`
/// REJECT route on `lo` (flags `0x0200`) when there is no real one — that one
/// is the absence of a default route, not a default route.
fn has_default_v6_route(table: &str) -> bool {
    const RTF_UP: u32 = 0x0001;
    const RTF_REJECT: u32 = 0x0200;
    table.lines().any(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 {
            return false;
        }
        let Ok(flags) = u32::from_str_radix(f[8], 16) else {
            return false;
        };
        f[0].bytes().all(|b| b == b'0')
            && f[1] == "00"
            && flags & RTF_UP != 0
            && flags & RTF_REJECT == 0
            && f[9] != "lo"
    })
}

/// Builds a Router Advertisement (ICMPv6 134) with a Prefix Information option
/// (A+L → SLAAC on-link). The ICMPv6 checksum is filled in by the kernel (raw socket).
/// `router_lifetime` 0 announces the prefix without offering a default route
/// ([`ra_router_lifetime`]).
fn build_ra(prefix: &[u8; 16], router_lifetime: u16, mtu: Option<u32>) -> Vec<u8> {
    let mut p = vec![134u8, 0, 0, 0]; // type=RA, code=0, checksum=0 (kernel)
    p.push(64); // cur hop limit
    p.push(0); // flags M/O = 0 (SLAAC, no DHCPv6)
    p.extend_from_slice(&router_lifetime.to_be_bytes()); // router lifetime (0 = not a default router)
    p.extend_from_slice(&0u32.to_be_bytes()); // reachable time
    p.extend_from_slice(&0u32.to_be_bytes()); // retrans timer
                                              // Prefix Information option (type 3, len 4×8=32 bytes)
    p.push(3);
    p.push(4);
    p.push(64); // prefix length
    p.push(0xc0); // flags: L (on-link) + A (autonomous/SLAAC)
    p.extend_from_slice(&86400u32.to_be_bytes()); // valid lifetime
    p.extend_from_slice(&14400u32.to_be_bytes()); // preferred lifetime
    p.extend_from_slice(&0u32.to_be_bytes()); // reserved
    p.extend_from_slice(prefix); // 16 bytes of the prefix
    if let Some(mtu) = mtu {
        p.extend_from_slice(&[5, 1, 0, 0]); // MTU option (8 bytes)
        p.extend_from_slice(&mtu.to_be_bytes());
    }
    p
}

/// The IPv6 ULA a container on `ip4` has ([`v6_for`]). For display in the
/// UI/CLI.
pub fn container_ip6(ip4: &str) -> Option<String> {
    v6_for(ip4)
}

/// IPv6 of a MAC via the infra netns's v6 `neigh` table (via nsenter, from the host).
/// To display a VM's (SLAAC) IPv6. `None` if it hasn't appeared yet.
pub fn dhcp_ip6_for_mac(_net: &str, mac: &str) -> Option<String> {
    let holder = read_pid_verified(PidKind::Pin, &holder_pid_path())?;
    let mac = mac.to_lowercase();
    let out = crate::capture(
        "nsenter",
        &[
            "-t",
            &holder.to_string(),
            "-U",
            "-n",
            "--preserve-credentials",
            "ip",
            "-6",
            "neigh",
            "show",
        ],
    )
    .ok()?;
    for line in out.lines() {
        if line.to_lowercase().contains(&mac) {
            if let Some(ip) = line.split_whitespace().next() {
                if ip.starts_with("fd00") {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{build_cni_add_cmd, parse_cni_add, publish_control_lines};

    /// A publication clears the port's old DNAT BEFORE adding its own, and only
    /// for its protocol. The holder appends and the first matching rule wins, so
    /// the other order would leave an orphan in front, as before; and the
    /// 2-token `unpublish` would take a `udp` publication on the same number with
    /// it. Both lines keep the shapes the holder's dispatcher matches.
    #[test]
    fn a_publication_first_clears_the_old_dnat_of_its_own_protocol() {
        let [clear, publish] = publish_control_lines("tcp", "36451", "10.248.229.23", "6443");
        assert_eq!(clear, "unpublish 36451 tcp");
        assert_eq!(publish, "publish tcp 36451 10.248.229.23 6443");
        assert_eq!(
            clear.split_whitespace().count(),
            3,
            "the per-proto unpublish"
        );
        assert_eq!(publish.split_whitespace().count(), 5);
        let [clear, _] = publish_control_lines("udp", "53", "10.1.0.2", "53");
        assert_eq!(clear, "unpublish 53 udp");
    }

    /// The rootless CNI path carries the pod-identity `CNI_ARGS` to the holder
    /// as a fifth hex token, and the holder parses it back verbatim — `;`/`=`
    /// and all — so a pod-aware plugin (Cilium) resolves the endpoint instead
    /// of leaving it in `reserved:init`. Round-trip, and the no-args shape stays
    /// four tokens (back-compatible).
    #[test]
    fn cni_add_control_line_round_trips_the_pod_identity_args() {
        let args = "IgnoreUnknown=1;K8S_POD_NAMESPACE=kube-system;K8S_POD_NAME=cilium-abc;\
                    K8S_POD_INFRA_CONTAINER_ID=cri-dead";
        let cmd = build_cni_add_cmd("cri-dead", "eth0", "deadbeef", Some(args));
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        let (netns, id, ifname, hex, parsed) =
            parse_cni_add(&parts).expect("the five-token line must parse");
        assert_eq!(
            (netns, id, ifname, hex),
            ("cri-dead", "cri-dead", "eth0", "deadbeef")
        );
        assert_eq!(
            parsed.as_deref(),
            Some(args),
            "args survive the hex round-trip"
        );

        // No args → four tokens, and parses with None (older host / no identity).
        let cmd0 = build_cni_add_cmd("cri-x", "eth0", "ab12", None);
        assert_eq!(cmd0, "cni-add cri-x cri-x eth0 ab12");
        let parts0: Vec<&str> = cmd0.split_whitespace().collect();
        assert_eq!(parse_cni_add(&parts0).unwrap().4, None);

        // An empty args string is treated as absent (no stray fifth token).
        let cmd_empty = build_cni_add_cmd("cri-y", "eth0", "cd34", Some(""));
        assert_eq!(cmd_empty.split_whitespace().count(), 5);
    }

    #[test]
    fn a_service_member_must_be_ready_not_merely_running() {
        assert!(service_member_ready(Some("Running"), false, None));
        assert!(service_member_ready(Some("Running"), true, Some("healthy")));
        assert!(!service_member_ready(
            Some("Running"),
            true,
            Some("starting")
        ));
        assert!(!service_member_ready(Some("Running"), true, None));
        assert!(!service_member_ready(
            Some("Running"),
            true,
            Some("unhealthy")
        ));
        assert!(!service_member_ready(Some("Paused"), false, None));
        assert!(!service_member_ready(Some("Created"), false, None));
    }
    #[test]
    fn deleting_an_absent_route_element_is_success_but_add_is_not() {
        let enoent = "Error: Could not process rule: No such file or directory";
        assert!(netroute_delete_already_absent("delete", enoent));
        assert!(!netroute_delete_already_absent("add", enoent));
        assert!(!netroute_delete_already_absent(
            "delete",
            "Error: Operation not permitted"
        ));
    }

    /// The network lock fails CLOSED. Forced deterministically — as any uid, root
    /// included — by putting a FILE where the `ingress/` directory must be: the lock
    /// cannot be created, and then nothing may change the infra. Before, `acquire`
    /// returned a lock holding fd -1 and every caller carried on unlocked, and
    /// `delonix net netns down` printed «DOWN» for a teardown it had not locked.
    #[test]
    fn without_the_network_lock_nothing_changes_the_infra() {
        let tmp = crate::testenv::TempRoot::new();
        let root = tmp.path();
        std::fs::write(root.join("ingress"), b"not a directory").expect("blocker file");

        let e = teardown().expect_err("teardown must refuse without the lock");
        assert!(e.to_string().contains("network lock"), "{e}");
        let e = acquire("dlx-test").expect_err("acquire must refuse without the lock");
        assert!(e.to_string().contains("network lock"), "{e}");
        let live = std::collections::HashSet::new();
        assert_eq!(
            reap_orphan_refs(&live),
            0,
            "a reaper without the lock reaps nothing"
        );
        // `release` has no error to return; what it must not do is create state.
        release("dlx-test");
        assert!(
            root.join("ingress").is_file(),
            "the blocker must be untouched"
        );
        tmp.close();
    }

    /// **An `accept` is NOT terminal between base chains**, and forgetting it broke
    /// traffic within the network itself.
    ///
    /// The exemption in `fwdeny` (priority -10) prevents the drop THERE, but the packet
    /// continues to `forward` (priority 0), which has `policy drop` — and the old
    /// mesh handled that with an `accept` per bridge IN THAT chain. By moving the
    /// exemption only to `fwdeny`, two containers on the SAME network could no longer
    /// reach each other: measured live, 100% loss. The same map has to be
    /// consulted in BOTH chains, and that is the assertion here.
    #[test]
    fn the_exemption_is_consulted_in_both_chains_because_accept_is_not_terminal() {
        let rs = ingress_table_ruleset();
        assert_eq!(
            rs.matches("vmap @netpair").count(),
            2,
            "the exemption has to be consulted in both fwdeny AND forward: {rs}"
        );
        // And the `forward` one has to come after the delonix0 accept, which is the
        // equivalent case already handled by hand for the infra bridge.
        let fwd = rs.find("chain forward").expect("no forward chain");
        assert!(
            rs[fwd..].contains("vmap @netpair"),
            "forward does not consult the exemption: {rs}"
        );
    }

    /// Isolation now costs TWO elements per network, and nothing per PAIR.
    ///
    /// The mesh this replaces emitted `2(n-1)` rules when creating the n-th
    /// network — measured on a live host: 8 bridges, 73 rules, all traversed
    /// linearly for each forwarded packet. And it was not testable: it was born of a
    /// loop of `run_ok` inside `network_create_with`, so the only
    /// question that matters (does a new network end up isolated from the others?) could only be
    /// answered by bringing up a holder.
    #[test]
    fn a_network_enters_isolation_with_two_elements_and_zero_per_pair() {
        let e = isolation_elements("dlxnabc123");
        assert_eq!(e.len(), 2, "{e:?}");
        // Itself in the set of bridges — this is what makes it fall into the drop
        // against ANY other, without a rule per pair.
        assert_eq!(e[0].0, DLXBR_SET);
        assert!(e[0].1.contains("dlxnabc123"), "{:?}", e[0]);
        // And the pair with itself exempted — the intra-network traffic, which the mesh
        // expressed with an `accept` per bridge.
        assert_eq!(e[1].0, NETPAIR_MAP);
        assert!(e[1].1.contains("accept"), "{:?}", e[1]);
        assert!(
            e[1].1.matches("dlxnabc123").count() == 2,
            "the pair has to be (it, it): {:?}",
            e[1]
        );
        // The cost does NOT depend on how many networks already exist.
        assert_eq!(isolation_elements("dlxnzzz999").len(), 2);
    }

    /// The two fixed rules of `fwdeny`, and the order between them.
    ///
    /// The exemption has to be consulted BEFORE the drop, otherwise the traffic within the
    /// network itself was cut — which is exactly what the mesh had to solve
    /// with an `accept` per bridge. And the drop carries a `counter`, which the mesh did not
    /// have: without it "has this pair ever tried to talk?" has no answer.
    #[test]
    fn fwdeny_consults_the_exemption_before_dropping_and_the_drop_counts() {
        let rs = ingress_table_ruleset();
        let exemption = rs
            .find("vmap @netpair")
            .expect("missing the exemption lookup");
        let drop = rs
            .find("iifname @dlxbr oifname @dlxbr counter drop")
            .expect("missing the drop with counter");
        assert!(
            exemption < drop,
            "the exemption has to come before the drop"
        );
        // And the set/map pair has to be DECLARED, otherwise the chain does not load.
        assert!(rs.contains("set dlxbr"), "{rs}");
        assert!(rs.contains("map netpair"), "{rs}");
    }

    /// The read-only verbs are what keep the node OBSERVABLE while a
    /// mutation is stuck: they can be served outside the serialized worker because
    /// they do not touch the netns/veth/nft factory.
    ///
    /// Fail-closed on purpose: a verb added tomorrow is treated as
    /// mutating until someone decides otherwise, instead of running in parallel with
    /// the factory by default.
    #[test]
    fn only_the_read_verbs_leave_the_serialized_worker() {
        for ro in [
            "ping",
            "has-netns abc123",
            "fwstats 10.0.0.5",
            "egress-show delonix0",
        ] {
            assert!(super::is_readonly_verb(ro), "{ro:?} should be read-only");
        }
        // Everything that changes state MUST go through the worker.
        for mutating in [
            "attach ns 10.0.0.5 br gw",
            "attach-extra ns eth1 10.0.0.6 br gw",
            "detach ns",
            "publish 10.0.0.5 8080:80",
            "unpublish 8080",
            "firewall id 10.0.0.5 aabb",
            "cni-add ns id eth0 aabb",
            "cni-del ns id eth0 aabb",
        ] {
            assert!(
                !super::is_readonly_verb(mutating),
                "{mutating:?} must NOT escape serialization"
            );
        }
        // An unknown verb (future) is serialized by default.
        assert!(!super::is_readonly_verb("some-new-verb x y"));
        assert!(!super::is_readonly_verb(""));
        // A similar prefix does not fool the matcher.
        assert!(!super::is_readonly_verb("pingx"));
        assert!(!super::is_readonly_verb("has-netns-evil"));
    }

    /// REGRESSION (availability): a control connection that never completes its
    /// command line must NOT block the holder forever.
    ///
    /// `control_loop` serves one connection at a time by design, so an unbounded
    /// `read_line` there takes down the control plane of every container on the
    /// node — no attach/detach/publish/firewall — with nothing to ever recover
    /// it. Reverting `read_control_line`'s `set_read_timeout` makes this test
    /// fail.
    ///
    /// The read runs on its own thread with a `recv_timeout` well above
    /// `CONTROL_IO_TIMEOUT`, so a regression FAILS CLEANLY (assert on a closed
    /// channel) instead of hanging `cargo test` — the whole point being that the
    /// unfixed code never returns at all.
    #[test]
    fn read_control_line_gives_up_on_a_peer_that_never_writes() {
        use std::io::Write;
        use std::os::unix::net::{UnixListener, UnixStream};

        // Under CI's TMPDIR this is about 52 bytes, well inside `sun_path`.
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("ctl.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        // A peer that connects and sends NOTHING — held open for the whole test,
        // which is exactly the wedge: the fd stays valid, so there is no EOF to
        // unblock the read.
        let silent = UnixStream::connect(&sock).unwrap();
        let (server_side, _) = listener.accept().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let got = super::read_control_line(&server_side);
            let _ = tx.send((got, started.elapsed()));
        });

        let grace = super::CONTROL_IO_TIMEOUT * 3;
        let (got, elapsed) = rx.recv_timeout(grace).expect(
            "read_control_line NEVER returned — the holder stays stuck forever \
             on a peer that does not write (this is the bug)",
        );
        assert!(
            got.is_none(),
            "a peer that sent nothing cannot produce a command: {got:?}"
        );
        assert!(
            elapsed < grace,
            "it returned, but only after {elapsed:?} — the deadline is not being applied"
        );

        // Does not regress the happy path: a complete command is still read.
        let mut client = UnixStream::connect(&sock).unwrap();
        let (server_side2, _) = listener.accept().unwrap();
        client.write_all(b"ping\n").unwrap();
        assert_eq!(
            super::read_control_line(&server_side2).as_deref(),
            Some("ping\n"),
            "a complete command has to keep being served"
        );

        drop(silent);
    }

    /// A newline-less flood is refused at the cap instead of growing without end.
    #[test]
    fn read_control_line_refuses_a_line_over_the_cap() {
        use std::io::Write;
        let (server, mut client) = std::os::unix::net::UnixStream::pair().unwrap();
        let w = std::thread::spawn(move || {
            let chunk = [b'a'; 8192];
            for _ in 0..32 {
                if client.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
        assert_eq!(super::read_control_line(&server), None);
        drop(server);
        let _ = w.join();
    }

    /// REGRESSION: the traffic total must cover EVERY interface, not just
    /// `eth0`.
    ///
    /// A multi-homed container (`container update --net-connect`) carries its
    /// second network on `eth1`; the old implementation read a hardcoded
    /// `/sys/class/net/eth0/...` and silently reported only half the traffic —
    /// while still returning `Some`, so the collector counted it as fully
    /// measured. Header lines and `lo` must be excluded, and an unusable dump
    /// must be `None` (unmeasured), never `Some(0)`.
    ///
    /// A VM's per-tap read picks ONE interface out of the holder's many
    /// (bridge + every VM's tap + veths) — the sum would be meaningless. The
    /// parser returns the tap's OWN (host-side) counters; `vm_tap_net_bytes`
    /// then swaps them to the guest's perspective (host rx = guest tx).
    #[test]
    fn parse_iface_picks_one_tap_and_ignores_the_rest() {
        let dump = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 487295143 1281691    0    0    0     0          0         0 487295143 1281691    0    0    0     0       0          0
 dlxbr0: 999999999 9999    0    0    0     0          0         0 888888888 9999    0    0    0     0       0          0
 tapdeadbeef: 13058207 101175 0 0 0 0 0 0 3728721 31476 0 0 0 0 0 0
";
        // The parser returns the tap's own host-side counters, un-swapped.
        let (tap_rx, tap_tx) =
            super::parse_iface_proc_net_dev(dump, "tapdeadbeef").expect("the tap line parses");
        assert_eq!(tap_rx, 13_058_207);
        assert_eq!(tap_tx, 3_728_721);
        // `vm_tap_net_bytes` reports `(tap_tx, tap_rx)` — so the guest sees
        // rx=3_728_721 (what the host sent it), tx=13_058_207 (what it sent out).
        assert_eq!((tap_tx, tap_rx), (3_728_721, 13_058_207));
        // Only the named tap is read — the bridge's huge counters never leak in.
        assert_ne!(tap_tx, 888_888_888);
        // An absent interface is UNKNOWN, not zero.
        assert_eq!(super::parse_iface_proc_net_dev(dump, "tapmissing"), None);
    }

    /// Several VMs read from ONE holder dump: each tap gets its own counters,
    /// swapped to the guest's view, and a tap the dump does not carry is
    /// absent — unmeasured, not zero.
    #[test]
    fn guest_bytes_by_tap_reads_each_tap_swapped_and_skips_the_missing() {
        let dump = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 487295143 1281691    0    0    0     0          0         0 487295143 1281691    0    0    0     0       0          0
 dlxbr0: 999999999 9999    0    0    0     0          0         0 888888888 9999    0    0    0     0       0          0
 tapaaaa: 13058207 101175 0 0 0 0 0 0 3728721 31476 0 0 0 0 0 0
 tapbbbb: 500 5 0 0 0 0 0 0 7000 7 0 0 0 0 0 0
";
        let got = super::guest_bytes_by_tap(dump, &["tapaaaa", "tapbbbb", "tapgone"]);
        assert_eq!(got.get("tapaaaa"), Some(&(3_728_721, 13_058_207)));
        assert_eq!(got.get("tapbbbb"), Some(&(7_000, 500)));
        assert_eq!(got.get("tapgone"), None);
        assert_eq!(got.len(), 2);
    }

    /// The header/column layout below is verbatim from a real `/proc/net/dev`
    /// on this host — parsing a shape invented for the test would prove nothing.
    #[test]
    fn container_net_bytes_sums_all_interfaces_not_just_eth0() {
        let dump = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 487295143 1281691    0    0    0     0          0         0 487295143 1281691    0    0    0     0       0          0
  eth0: 13058207  101175    0    0    0     0          0         0  3728721   31476    0   31    0     0       0          0
  eth1:  5000000   40000    0    0    0     0          0         0  1000000   10000    0    0    0     0       0          0
";
        let (rx, tx) = super::parse_proc_net_dev(dump).expect("a valid dump has to measure");
        assert_eq!(
            rx,
            13_058_207 + 5_000_000,
            "the rx of the 2nd network (eth1) has to count in the sum"
        );
        assert_eq!(tx, 3_728_721 + 1_000_000, "same for tx");

        // `lo` is left out: loopback traffic is not network usage, and on this
        // host it measures 487 GB against 13 GB of the real interface — summing it would make
        // the metric useless.
        assert!(rx < 487_295_143, "loopback must not count in the sum");

        // A reading with no interfaces at all is UNKNOWN, not "zero
        // bytes" — the same distinction `network_unmeasured_containers` makes.
        assert_eq!(super::parse_proc_net_dev(""), None);
        assert_eq!(
            super::parse_proc_net_dev("Inter-|   Receive\n face |bytes\n"),
            None,
            "headers alone are not a measurement"
        );
        // A container with only loopback also has no measurable network traffic.
        assert_eq!(
            super::parse_proc_net_dev("    lo: 100 1 0 0 0 0 0 0 100 1 0 0 0 0 0 0\n"),
            None
        );
    }

    /// The IP computed by `dhcp_ip_for_mac` MUST match what
    /// `dhcp_serve` assigns — same formula. If one of the two changes without the other,
    /// VMs show an IP they don't respond to. Locks the shared formula.
    #[test]
    fn dhcp_ip_matches_server_formula() {
        let mac = "52:54:00:ab:cd:ef";
        // The server's formula (dhcp_serve): host = 10 + fnv32(mac)%240.
        let host = 10 + (crate::fnv32(mac) % 240) as u8;
        let expected = format!("10.200.254.{host}");
        // The default (delonix0/10.200) resolves without a holder — uses the fixed prefix.
        // (resolve_net("ingress") returns INFRA_PREFIX without touching disk.)
        let prefix = super::resolve_net("ingress").unwrap().prefix;
        let oct: Vec<u8> = prefix.split('.').filter_map(|x| x.parse().ok()).collect();
        let got = format!("{}.{}.254.{host}", oct[0], oct[1]);
        assert_eq!(got, expected);
        assert!((10..=249).contains(&host), "outside the .10-.249 pool");
    }

    #[test]
    fn parse_a_records_extracts_ipv4_answers() {
        // DNS response for `example.com` with two A-records (name compression in the
        // answer via 0xc00c pointer), plus an AAAA that should be ignored.
        let resp: Vec<u8> = vec![
            0x12, 0x34, 0x81, 0x80, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00,
            0x00, // header: QD=1 AN=3
            7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0, 0x00, 0x01, 0x00,
            0x01, // Q
            0xc0, 0x0c, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x1e, 0x00, 0x04, 93, 184, 216,
            34, // A
            0xc0, 0x0c, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x1e, 0x00, 0x04, 1, 2, 3,
            4, // A
            0xc0, 0x0c, 0x00, 0x1c, 0x00, 0x01, 0x00, 0x00, 0x00, 0x1e, 0x00,
            0x10, // AAAA (16 bytes rdata)
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
        ];
        let ips = super::parse_a_records(&resp);
        assert_eq!(ips, vec![[93, 184, 216, 34], [1, 2, 3, 4]]);
    }

    #[test]
    /// The three ways a reply can fail to name a port, and the two shapes it
    /// can arrive in. A port that is absent, not a number, or outside u16 is
    /// dropped: `port_free` asks this "which ports are forwarded", and an
    /// entry that cannot answer must not be invented into one that can.
    fn hostfwd_ports_reads_both_forms_and_drops_what_it_cannot_name() {
        let wrapped = serde_json::json!({"return": {"entries": [
            {"id": 1, "host_port": 6443},
            {"id": 2, "host_port": 36443}
        ]}});
        let mut got: Vec<u16> = super::hostfwd_ports(&wrapped).into_iter().collect();
        got.sort_unstable();
        assert_eq!(got, vec![6443, 36443]);

        let flat = serde_json::json!({"entries": [{"id": 1, "host_port": 8080}]});
        assert!(super::hostfwd_ports(&flat).contains(&8080));

        let unusable = serde_json::json!({"entries": [
            {"id": 1},
            {"id": 2, "host_port": "8080"},
            {"id": 3, "host_port": 70000}
        ]});
        assert!(
            super::hostfwd_ports(&unusable).is_empty(),
            "an entry with no usable port must not become one"
        );

        assert!(super::hostfwd_ports(&serde_json::Value::Null).is_empty());
    }

    #[test]
    fn hostfwd_entries_accepts_both_forms() {
        // slirp4netns 1.2.1: {"entries":[…]} (no wrapper). Other versions may
        // wrap it in {"return":{"entries":[…]}}. Both have to work, otherwise the
        // remove never finds the id → stuck port.
        let a: serde_json::Value =
            serde_json::from_str(r#"{"entries":[{"id":1,"host_port":6443}]}"#).unwrap();
        let b: serde_json::Value =
            serde_json::from_str(r#"{"return":{"entries":[{"id":2,"host_port":80}]}}"#).unwrap();
        assert_eq!(super::hostfwd_entries(&a).map(|e| e.len()), Some(1));
        assert_eq!(super::hostfwd_entries(&b).map(|e| e.len()), Some(1));
        let empty: serde_json::Value = serde_json::from_str("{}").unwrap();
        assert!(super::hostfwd_entries(&empty).is_none());
    }

    use super::*;

    /// Unique temporary dir, removed when the guard drops — the test runs
    /// WITHOUT privilege: it only touches marker files, never namespaces.
    fn tmp_refs_dir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("refs");
        (tmp, dir)
    }

    /// STRESS test of the ref-count (set model): create→destroy of N resources at
    /// the level of the infra markers, without privilege. Asserts that the "refcount"
    /// (set cardinality) ALWAYS returns to 0 and that the deterministic reaper
    /// catches the orphans left by abrupt deaths, preserving the live ones.
    #[test]
    fn stress_refcount_returns_to_zero_and_reaper_catches_orphans() {
        use std::collections::HashSet;
        const N: usize = 500;
        let (_tmp, dir) = tmp_refs_dir();

        // 1) Balanced cycle: each id attaches and detaches — refcount returns to 0.
        for i in 0..N {
            ref_add_in(&dir, &format!("c{i}"));
        }
        assert_eq!(refs_in(&dir).len(), N, "N attaches → N markers");
        for i in 0..N {
            ref_remove_in(&dir, &format!("c{i}"));
        }
        assert_eq!(refs_in(&dir).len(), 0, "N balanced detaches → 0");

        // 2) Idempotency: attaching/detaching double (stop+rm of the same id) doesn't
        //    misalign the counter nor tear down the infra too early.
        ref_add_in(&dir, "x");
        ref_add_in(&dir, "x");
        assert_eq!(
            refs_in(&dir).len(),
            1,
            "attaching the same id 2x counts as 1"
        );
        ref_remove_in(&dir, "x");
        ref_remove_in(&dir, "x"); // 2nd detach is a no-op
        assert_eq!(refs_in(&dir).len(), 0, "idempotent detach");

        // 3) Abrupt deaths: N attach and NONE detaches (the `pid` went to None without
        //    going through `stop`/`rm`). The reaper crosses with the live ones and frees only the
        //    orphans. `alive` and the CRI pod `cri-pod1` have to survive.
        for i in 0..N {
            ref_add_in(&dir, &format!("dead{i}"));
        }
        ref_add_in(&dir, "alive");
        ref_add_in(&dir, "cri-pod1");
        let live: HashSet<String> = ["alive".to_string(), "cri-pod1".to_string()]
            .into_iter()
            .collect();
        let orphans = orphan_refs(&refs_in(&dir), &live);
        assert_eq!(orphans.len(), N, "every `dead*` is an orphan");
        for id in &orphans {
            ref_remove_in(&dir, id);
        }
        let remaining: HashSet<String> = refs_in(&dir).into_iter().collect();
        assert_eq!(remaining.len(), 2, "only the live ones stay");
        assert!(remaining.contains("alive"), "live container preserved");
        assert!(remaining.contains("cri-pod1"), "live CRI pod preserved");

        // 4) Round-trip of the id via the marker's hex (long ids/with `-` don't collide
        //    nor get truncated — the reaper needs the EXACT id to cross).
        let long = "cri-9f8e7d6c5b4a39281706abcdef0123456789";
        ref_add_in(&dir, long);
        assert!(
            refs_in(&dir).iter().any(|s| s == long),
            "id survives the round-trip"
        );
    }

    #[test]
    fn marker_within_grace_spares_recent_markers() {
        // BUG regression guard: `system prune` racing `attach_container`'s
        // acquire-before-store-save window used to reap (and, if it was the
        // last marker, TEAR DOWN THE WHOLE HOLDER) a container that was
        // still mid-creation. A grace period on the marker's own mtime
        // closes it without needing to reorder container creation.
        let now = std::time::SystemTime::now();
        let grace = std::time::Duration::from_secs(15);
        // Just written (in-flight creation) → spared regardless of `live`.
        assert!(super::marker_within_grace(now, now, grace));
        assert!(super::marker_within_grace(
            now - std::time::Duration::from_secs(5),
            now,
            grace
        ));
        // Old enough → no longer spared, a genuine orphan gets reaped.
        assert!(!super::marker_within_grace(
            now - std::time::Duration::from_secs(30),
            now,
            grace
        ));
        // Clock skew (mtime "in the future" relative to `now`) fails closed —
        // never reap on an unreliable duration_since.
        assert!(super::marker_within_grace(
            now + std::time::Duration::from_secs(5),
            now,
            grace
        ));
    }

    #[test]
    fn ruleset_has_pre_and_post_chains() {
        let rs = ingress_table_ruleset();
        assert!(rs.contains(&format!("table {INGRESS_FAMILY} {INGRESS_TABLE}")));
        assert!(rs.contains("chain pre"));
        assert!(rs.contains("hook prerouting"));
        assert!(rs.contains("chain post"));
        assert!(rs.contains("oifname \"tap0\" masquerade"));
    }

    /// ADR-0082: the holder's firewall is ONE `inet` table that carries both families.
    /// The v4 side is exactly what it was — a dual-stack table matches v4 packets with
    /// the same `ip saddr`/`ipv4_addr` rules an `ip` table did — and the per-container
    /// v6 GOVERNANCE sets/maps are PRESENT but start EMPTY: declared with no elements,
    /// filled per container via `add element`. The only v6 ADDRESSES in the base table
    /// are the unconditional fwguard denials (metadata/loopback), which phase 4 added
    /// for the same reason their v4 twins exist (S2). Pins v6 ON for determinism.
    #[test]
    fn the_ingress_table_is_dual_family_with_an_empty_v6_side() {
        let mut env = crate::testenv::lock();
        env.unset("DELONIX_DISABLE_IPV6"); // v6 on (the default) — makes the guard deterministic
        let rs = ingress_table_ruleset();
        // One `inet` table, not the old v4-only `table ip`.
        assert!(
            rs.contains(&format!("table {INGRESS_FAMILY} {INGRESS_TABLE}")),
            "{rs}"
        );
        assert_eq!(INGRESS_FAMILY, "inet");
        assert!(!rs.contains("table ip "), "no v4-only table remains: {rs}");
        // The v4 address sets stay exactly as they were.
        assert!(
            rs.contains(&format!("set {DLXALL_SET} {{ type ipv4_addr; }}")),
            "{rs}"
        );
        assert!(
            rs.contains(&format!("map {FWMAP} {{ type ipv4_addr : verdict; }}")),
            "{rs}"
        );
        // The v6 address sets sit alongside them, of the v6 element type.
        assert!(
            rs.contains(&format!("set {DLXALL6_SET} {{ type ipv6_addr; }}")),
            "{rs}"
        );
        assert!(
            rs.contains(&format!("map {FWMAP6} {{ type ipv6_addr : verdict; }}")),
            "{rs}"
        );
        // The v6 dispatch chains sit alongside the v4 pair, anchored on `ip6`.
        assert!(rs.contains(&format!("ip6 saddr vmap @{FWMAP6}")), "{rs}");
        assert!(rs.contains(&format!("ip6 daddr vmap @{FWMAP6}")), "{rs}");
        // EMPTY: the base ruleset declares every set by TYPE and never writes an
        // element (elements arrive later, via `add element`). So no `elements` block
        // anywhere is the proof that the v6 sets — and the v4 ones — start empty.
        assert!(
            !rs.contains("elements"),
            "the base ruleset seeds no set: {rs}"
        );
        // The per-container v6 GOVERNANCE writes no address (no ULA seeded as a source):
        // those arrive per container via `add element`.
        assert!(!rs.contains("fd00:1"), "no container ULA is seeded: {rs}");
        // The ONLY v6 addresses present are the UNCONDITIONAL fwguard denials (S2): with
        // v6 on by default (ADR-0082 phase 4), the metadata/credentials endpoint and the
        // host loopback have v6 twins the v4-only guard never covered.
        assert!(
            rs.contains("ip6 daddr fd00:ec2::254 counter drop")
                && rs.contains("ip6 daddr ::1 counter drop"),
            "the fwguard must carry the v6 metadata/loopback denials: {rs}"
        );
        // Neither family's dispatch shares a forward-hook priority with the other:
        // equal priorities have no defined order between chains.
        let v4: Vec<i32> = fw_dispatch_chains().iter().map(|c| c.1).collect();
        let v6: Vec<i32> = fw_dispatch_chains_v6().iter().map(|c| c.1).collect();
        assert!(
            v6.iter().all(|p| !v4.contains(p)),
            "v4 {v4:?} shares a priority with v6 {v6:?}"
        );
    }

    /// The holder's mount namespace propagates as SLAVE and never as private.
    ///
    /// Pins a decision whose cost is invisible from the code: with `private`,
    /// the `mount -t nfs` the engine makes on the host for a network
    /// `kind: Volume` never reaches the holder, and every Pod member — which
    /// runs inside it and CANNOT mount a network filesystem there, the kernel
    /// refusing it in a user namespace — fails to start. `shared` would be
    /// wrong in the other direction: the holder's `/run` tmpfs and its
    /// `/run/netns` binds would leak back out onto the host.
    #[test]
    fn the_holder_root_propagation_is_slave() {
        assert_eq!(HOLDER_ROOT_PROPAGATION, "--make-rslave");
    }

    /// A mount made on the host AFTER a slave mount namespace exists is visible
    /// inside it, and one made after a private namespace exists is not — the
    /// kernel behaviour the holder's propagation rests on, checked rather than
    /// assumed.
    ///
    /// Needs real root in the initial user namespace and a shared `/` (what
    /// systemd leaves at boot); anywhere else — every rootless runner — it
    /// returns without checking, like the `nft` tests above.
    #[test]
    fn a_host_mount_reaches_a_slave_namespace_and_not_a_private_one() {
        // SAFETY: `geteuid` reads the calling process's own id; no arguments, no state.
        if unsafe { libc::geteuid() } != 0 || !delonix_node::in_initial_userns() {
            return;
        }
        let shared = std::process::Command::new("findmnt")
            .args(["-no", "PROPAGATION", "/"])
            .output();
        match shared {
            Ok(o) if String::from_utf8_lossy(&o.stdout).trim() == "shared" => {}
            _ => return,
        }
        for (propagation, expect_visible) in [("slave", true), ("private", false)] {
            // The probe directory is created BEFORE the namespace and mounted
            // AFTER it: a directory mounted first would be inherited as a copy
            // and both cases would look visible (measured — it is how the first
            // run of this experiment lied).
            let dir = std::env::temp_dir().join(format!(
                "delonix-propagation-{propagation}-{}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            let mut ns = match std::process::Command::new("unshare")
                .args(["-m", &format!("--propagation={propagation}"), "sleep", "20"])
                .spawn()
            {
                Ok(c) => c,
                Err(_) => return, // no `unshare(1)` on this host
            };
            std::thread::sleep(std::time::Duration::from_millis(300));
            let mounted = std::process::Command::new("mount")
                .args(["-t", "tmpfs", "none"])
                .arg(&dir)
                .status()
                .is_ok_and(|st| st.success());
            let seen = mounted
                && std::process::Command::new("nsenter")
                    .args(["-t", &ns.id().to_string(), "-m", "findmnt", "-no", "FSTYPE"])
                    .arg(&dir)
                    .output()
                    .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "tmpfs");
            let _ = std::process::Command::new("umount").arg(&dir).status();
            let _ = ns.kill();
            let _ = ns.wait();
            let _ = std::fs::remove_dir(&dir);
            if !mounted {
                return; // the runner refuses a tmpfs mount; nothing to conclude
            }
            assert_eq!(
                seen, expect_visible,
                "a host mount made after a `{propagation}` namespace: visible={seen}, \
                 expected {expect_visible}"
            );
        }
    }

    /// The dual-family base ruleset AND the v6 refusal are a script `nft` accepts,
    /// loaded together — the `inet dlxing` table (v4 rules + empty v6 sets + v6
    /// dispatch) and the `ip6 dlxing` refusal coexist, same name, different family.
    /// Needs `nft` and an unprivileged user namespace (`unshare -rn`); where the
    /// runner blocks that it returns without checking, like the other nft tests.
    #[test]
    fn nft_accepts_the_dual_family_base_ruleset() {
        let probe = std::process::Command::new("unshare")
            .args(["-rn", "nft", "--version"])
            .output();
        if !matches!(probe, Ok(ref o) if o.status.success()) {
            return;
        }
        let script = format!(
            "{}{}",
            ingress_table_ruleset(),
            ingress_v6_refusal_ruleset()
        );
        let mut child = std::process::Command::new("unshare")
            .args(["-rn", "nft", "--check", "-f", "-"])
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "nft refused the dual-family ruleset\n{script}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn vh_name_is_short_and_deterministic() {
        let a = vh_name("0123456789ab");
        assert_eq!(a, vh_name("0123456789ab")); // deterministic
        assert!(a.starts_with("vh"));
        assert!(a.len() <= 15, "IFNAMSIZ: {a}"); // 'vh' + 8 hex = 10
        assert_ne!(a, vh_name("ffffffffffff")); // different ids → different names
    }

    #[test]
    fn egress_specs_compoem_cidrs_e_fqdn() {
        use super::EgressState;
        let st = |policy: Option<&str>, hosts: &[&str]| EgressState {
            policy: policy.map(String::from),
            hosts: hosts.iter().map(|s| s.to_string()).collect(),
        };
        // allow, no hosts → no rules (default-allow).
        assert!(super::egress_specs("dlx1", &st(None, &[])).is_empty());
        // deny, no hosts → the replies of a published port, then the drop (#1789).
        let d = super::egress_specs("dlx1", &st(Some("deny"), &[]));
        assert_eq!(d.len(), 2);
        assert!(d[0].contains(&"established,related".to_string()));
        assert_eq!(d[1].last().unwrap(), "drop");
        // Regression guard: the rule's family MUST be INGRESS_FAMILY (`inet`),
        // not `ip` — a literal `ip` here made nftables refuse every egress rule
        // after the table moved to `inet` (IPv6 phase 4), and the shape-only
        // asserts above never noticed. `insert rule <family> <table> <chain> …`.
        assert_eq!(d[0][0], "insert");
        assert_eq!(d[0][2], super::INGRESS_FAMILY, "egress rule family");
        assert_eq!(d[0][3], super::INGRESS_TABLE);
        // allowlist + host COMPOSE: 2xDNS + 1 valid CIDR + @set + drop (bad CIDR skipped).
        let a = super::egress_specs(
            "dlx1",
            &st(Some("allowlist:1.1.1.0/24,lixo;rm"), &["github.com"]),
        );
        assert_eq!(a.len(), 6, "replies + 2xDNS + 1 CIDR + @set FQDN + drop");
        assert!(a[0].contains(&"established,related".to_string()));
        assert!(a[3].contains(&"1.1.1.0/24".to_string()));
        assert!(
            a[4].iter().any(|x| x.starts_with("@dlxfq")),
            "the FQDN @set rule is present"
        );
        assert_eq!(a[5].last().unwrap(), "drop");
        // host only (no CIDR policy) → replies + 2xDNS + @set + drop.
        let h = super::egress_specs("dlx1", &st(None, &["example.com"]));
        assert_eq!(h.len(), 5);
        assert!(h[3].iter().any(|x| x.starts_with("@dlxfq")));
    }

    #[test]
    fn is_global_egress_drop_line_does_not_catch_per_network_rules() {
        // BUG regression guard: a global `egress deny`/`allow` used to also
        // match and delete PER-NETWORK egress rules (real `nft -a list
        // chain` line shapes below), silently reopening a network's egress
        // that had been explicitly denied/allowlisted.
        assert!(super::is_global_egress_drop_line(
            "\t\toifname \"tap0\" drop # handle 12"
        ));
        assert!(!super::is_global_egress_drop_line(
            "\t\tiifname \"dlxn1a2b\" oifname \"tap0\" drop # handle 7"
        ));
        assert!(!super::is_global_egress_drop_line(
            "\t\tiifname \"dlxn1a2b\" oifname \"tap0\" ip daddr @dlxfq1a2b accept # handle 5"
        ));
        // A line with neither substring, or only one, is never a match either way.
        assert!(!super::is_global_egress_drop_line(
            "\t\tiifname \"dlxn1a2b\" oifname \"tap0\" udp dport 53 accept # handle 3"
        ));
        assert!(!super::is_global_egress_drop_line(
            "\t\tcounter packets 0 bytes 0"
        ));
    }

    #[test]
    fn sanitize_strips_unsafe_and_caps_length() {
        assert_eq!(sanitize("abc; rm -rf /"), "abcrm-rf"); // no spaces/`;`/`/`
        assert_eq!(sanitize("0123456789abcdef").len(), 12); // <= 12
        assert_eq!(sanitize("web_1-x"), "web_1-x"); // alnum/_/- preserved
    }

    /// Cross-tenant bypass: two namespaces sharing their first 12 chars used to
    /// hash to the SAME isolation set on the attach side (truncated by
    /// `sanitize`) while the chain side hashed the full name.
    #[test]
    fn namespaces_longer_than_12_chars_never_share_an_isolation_set() {
        let a = "tenant-alpha";
        let b = "tenant-alpha-prod";
        assert_ne!(
            dlxns_set(&namespace_isolation_key(a)),
            dlxns_set(&namespace_isolation_key(b))
        );
        // The old attach-side computation collapsed them — this is the bug.
        assert_eq!(sanitize(a), sanitize(b));
    }

    #[test]
    fn isolation_key_is_charset_filtered_but_never_truncated() {
        assert_eq!(namespace_isolation_key("a b;c.d"), "abcd");
        let long = "x".repeat(200);
        assert_eq!(namespace_isolation_key(&long), long);
        assert_eq!(namespace_isolation_key("team_1-x"), "team_1-x");
    }

    /// Attach wire tokens and the chain generator must feed `dlxns_set` the
    /// same string for every attach path.
    #[test]
    fn wire_token_and_chain_agree_on_the_namespace_set() {
        let ns = "customer-production-eu";
        let line = vmtap_line("tap0", "br0", "10.1.0.1", Some("10.1.0.5"), ns);
        let token = line.split_whitespace().last().unwrap();
        let fw = delonix_model::records::ContainerFw {
            enabled: true,
            namespace: ns.to_string(),
            ..Default::default()
        };
        let body = fw_chain_body(Family::V4, "10.1.0.5", &fw).unwrap();
        assert!(body.contains(&format!("@{}", dlxns_set(token))));
    }

    /// Two records whose names share their first 12 chars used to share a file.
    #[test]
    fn pair_record_paths_are_injective_past_12_chars() {
        let d = std::path::Path::new("/x");
        assert_eq!(sanitize("production-alpha"), sanitize("production-alpine"));
        assert_ne!(
            pair_record_path(d, "production-alpha", "web"),
            pair_record_path(d, "production-alpine", "web")
        );
        assert_ne!(
            pair_record_path(d, "ab", "c"),
            pair_record_path(d, "a", "bc")
        );
        assert_eq!(pair_record_path(d, "t", "n"), pair_record_path(d, "t", "n"));
    }

    #[test]
    fn a_legacy_record_is_only_removed_when_it_is_the_same_record() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x.json");
        std::fs::write(&f, br#"{"who":"other"}"#).unwrap();
        remove_legacy_if(&f, |b| b == br#"{"who":"me"}"#);
        assert!(f.exists(), "another tenant's record must survive");
        remove_legacy_if(&f, |b| b == br#"{"who":"other"}"#);
        assert!(!f.exists());
    }

    #[test]
    fn hex_roundtrip() {
        let data = br#"{"enabled":true}"#;
        assert_eq!(hex_decode(&hex_encode(data)).unwrap(), data);
        assert!(hex_decode("abc").is_none()); // odd
        assert!(hex_decode("zz").is_none()); // non-hex
    }

    #[test]
    fn fw_body_translates_rules_and_policy() {
        let fw = delonix_model::records::ContainerFw {
            enabled: true,
            policy_in: "deny".into(),
            policy_out: "allow".into(),
            rules: vec![
                delonix_model::records::FwRule {
                    dir: "in".into(),
                    proto: "tcp".into(),
                    port: "8080".into(),
                    src: "10.200.0.0/16".into(),
                    action: "allow".into(),
                    note: String::new(),
                    origin: None,
                    ..Default::default()
                },
                delonix_model::records::FwRule {
                    dir: "out".into(),
                    proto: "any".into(),
                    port: String::new(),
                    src: String::new(),
                    action: "deny".into(),
                    note: String::new(),
                    origin: None,
                    ..Default::default()
                },
            ],
            namespace: "default".into(),
        };
        let body = fw_chain_body(Family::V4, "10.200.0.5", &fw).unwrap();
        // in rule: daddr==ip, peer saddr==src, tcp dport 8080 accept
        assert!(
            body.contains(
                "ip daddr 10.200.0.5 ip saddr 10.200.0.0/16 tcp dport 8080 counter accept"
            ),
            "{body}"
        );
        // out rule: saddr==ip, drop (proto any → no proto/dport)
        assert!(body.contains("ip saddr 10.200.0.5 counter drop"), "{body}");
        // policy in=deny → final drop on the daddr
        assert!(body.contains("ip daddr 10.200.0.5 counter drop"), "{body}");
        // EXPLICIT inbound policy (deny) → the namespace guardrail stays, and it is
        // the only namespace line: the same namespace falls to the policy.
        let def = dlxns_set("default");
        assert!(
            body.contains(&format!(
                "ip daddr 10.200.0.5 ip saddr @dlxall ip saddr != @{def} ct state new counter drop"
            )),
            "{body}"
        );
        assert!(
            !body.contains(&format!("ip saddr @{def} counter accept")),
            "{body}"
        );
        // disabled → empty body
        let off = delonix_model::records::ContainerFw {
            enabled: false,
            ..fw
        };
        assert!(fw_chain_body(Family::V4, "10.200.0.5", &off)
            .unwrap()
            .is_empty());
    }

    /// Regression: a rule with `proto: any` AND a port used to drop the port from the
    /// emitted nft line, widening the rule to the WHOLE container — `allow <c> 9999`
    /// opened every port under `policy deny`, `deny <c> 9999` closed every port.
    /// Reproduced live against a real published port before the fix.
    #[test]
    fn fw_body_keeps_the_port_when_proto_is_any() {
        let rule = |port: &str, action: &str| delonix_model::records::FwRule {
            dir: "in".into(),
            proto: "any".into(),
            port: port.into(),
            src: String::new(),
            action: action.into(),
            note: String::new(),
            origin: None,
            ..Default::default()
        };
        let fw = delonix_model::records::ContainerFw {
            enabled: true,
            policy_in: "deny".into(),
            policy_out: "allow".into(),
            rules: vec![rule("9999", "allow"), rule("100-200", "deny")],
            namespace: "default".into(),
        };
        let body = fw_chain_body(Family::V4, "10.200.0.5", &fw).unwrap();
        assert!(
            body.contains(
                "ip daddr 10.200.0.5 meta l4proto { tcp, udp } th dport 9999 counter accept"
            ),
            "{body}"
        );
        // ranges survive too (`fw_port_ok` already validates `n-m`).
        assert!(
            body.contains(
                "ip daddr 10.200.0.5 meta l4proto { tcp, udp } th dport 100-200 counter drop"
            ),
            "{body}"
        );
        // the whole-container form must NOT appear for a rule that named a port.
        assert!(
            !body.contains("ip daddr 10.200.0.5 counter accept"),
            "{body}"
        );
        // `proto: any` with NO port stays the whole-container rule it always was.
        let wide = delonix_model::records::ContainerFw {
            enabled: true,
            policy_in: "deny".into(),
            policy_out: "allow".into(),
            rules: vec![rule("", "allow")],
            namespace: "default".into(),
        };
        assert!(
            fw_chain_body(Family::V4, "10.200.0.5", &wide)
                .unwrap()
                .contains("ip daddr 10.200.0.5 counter accept"),
            "a portless `any` rule is still container-wide"
        );
    }

    #[test]
    fn fw_body_emits_namespace_isolation_when_no_explicit_ingress() {
        // enabled, no inbound rules and policy_in != deny → namespace isolation.
        let fw = delonix_model::records::ContainerFw {
            enabled: true,
            namespace: "web".into(),
            ..Default::default()
        };
        let body = fw_chain_body(Family::V4, "10.200.0.7", &fw).unwrap();
        let nsset = dlxns_set("web");
        // same-ns accept + cross-ns (container) NEW drop, com ct state new.
        assert!(
            body.contains(&format!(
                "ip daddr 10.200.0.7 ip saddr @{nsset} counter accept"
            )),
            "{body}"
        );
        assert!(
            body.contains("ip daddr 10.200.0.7 ip saddr @dlxall ct state new counter drop"),
            "{body}"
        );
    }

    /// REGRESSION (NaaS S1 review, C1): one explicit inbound rule — a `deny` of a
    /// single port — used to switch namespace isolation off for the WHOLE
    /// container: the chain kept only that rule, and a container of any other
    /// namespace reached every other port. The guardrail is now emitted after the
    /// explicit rules and before the policy, so a `deny` never opens anything and
    /// an explicit `allow` (a `kind: Dependency`) still admits its one peer.
    /// Found by the chaos run of this very change: a `run --net` whose re-exec
    /// reached the migration from INSIDE the pin's user namespace got `nsenter:
    /// reassociate to namespace 'ns/user' failed: Invalid argument`, and the
    /// container did not start. The guard reads the namespace, not a flag.
    #[test]
    fn a_process_is_in_its_own_user_namespace_and_not_in_a_dead_pids() {
        assert!(same_user_namespace(std::process::id() as i32));
        assert!(!same_user_namespace(i32::MAX));
    }

    #[test]
    fn the_dispatch_migration_enters_only_the_pins_user_and_network_namespaces() {
        let a = fw_dispatch_nsenter_args("4242");
        assert_eq!(
            a,
            [
                "-t",
                "4242",
                "-U",
                "-n",
                "--preserve-credentials",
                "--",
                "nft",
                "-f",
                "-"
            ]
        );
        // The script it feeds is the reattach one: both chains, flushed and re-added.
        let s = fw_dispatch_migration_script();
        assert!(s.contains("flush chain inet dlxing fwout"), "{s}");
        assert!(s.contains("flush chain inet dlxing fwcont"), "{s}");
    }

    #[test]
    fn a_namespaced_vm_without_a_derivable_address_is_refused_before_attaching() {
        // No lease → refused, naming the network and the namespace.
        let e = vm_isolation_derivable("lab", "10.77.0.0/16", "teama", None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("lab") && e.contains("teama"), "{e}");
        // `default` has nothing to isolate; a derivable address is fine.
        vm_isolation_derivable("lab", "10.77.0.0/16", "default", None).unwrap();
        vm_isolation_derivable("net", "10.230", "teama", Some("10.230.254.12")).unwrap();
        // A CIDR network is no longer such a case: every usable prefix has a pool
        // inside itself (`crate::vm_dhcp_pool`), so a namespaced VM on one gets an
        // address — and its isolation — instead of this refusal.
        for net in ["10.77.0.0/16", "172.20.9.0/24"] {
            let lease = dhcp_lease_ip(net, "52:54:00:12:34:56");
            assert!(lease.is_some(), "{net}");
            vm_isolation_derivable("lab", net, "teama", lease.as_deref()).unwrap();
        }
    }

    #[test]
    fn an_explicit_inbound_rule_keeps_namespace_isolation() {
        let rule = |action: &str, port: &str, src: &str| delonix_model::records::FwRule {
            dir: "in".into(),
            proto: "tcp".into(),
            port: port.into(),
            src: src.into(),
            action: action.into(),
            note: String::new(),
            origin: None,
            ..Default::default()
        };
        let fw = delonix_model::records::ContainerFw {
            enabled: true,
            namespace: "teama".into(),
            rules: vec![rule("deny", "22", ""), rule("allow", "5432", "10.201.0.9")],
            ..Default::default()
        };
        let body = fw_chain_body(Family::V4, "10.200.0.7", &fw).unwrap();
        let nsset = dlxns_set("teama");
        let guard = format!(
            "ip daddr 10.200.0.7 ip saddr @dlxall ip saddr != @{nsset} ct state new counter drop"
        );
        assert!(body.contains(&guard), "{body}");
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {body}"))
        };
        // After the explicit rules (the Dependency-style allow still wins)...
        assert!(at("tcp dport 22 counter drop") < at(&guard), "{body}");
        assert!(
            at("ip saddr 10.201.0.9 tcp dport 5432 counter accept") < at(&guard),
            "{body}"
        );
        // ...and the same namespace is not blanket-accepted past the explicit rules.
        assert!(
            !body.contains(&format!("ip saddr @{nsset} counter accept")),
            "{body}"
        );
    }

    /// REGRESSION (reproduced live, both directions): the default policy used to be a
    /// bare `drop` in a chain hooked BEFORE the `forward` chain's own
    /// `ct state established,related accept`, so `ingress policy deny` killed the
    /// container's outbound traffic on the reply (DNS included) and `egress policy
    /// deny` dropped the SYN-ACK of an inbound connection, making a published service
    /// unreachable. The conntrack fast-path is what makes a default-deny posture
    /// expressible at all; without it the whole subsystem is decorative.
    #[test]
    fn prologue_lets_already_established_traffic_through() {
        let fw = delonix_model::records::ContainerFw {
            enabled: true,
            policy_in: "deny".into(),
            policy_out: "deny".into(),
            ..Default::default()
        };
        let head = fw_chain_prologue(&fw);
        assert!(
            head.contains("ct state established,related counter accept"),
            "{head}"
        );
        assert!(head.contains("ct state invalid counter drop"), "{head}");
        // The fast-path has to come BEFORE the policy drops it exists to survive.
        let full = format!(
            "{head}{}",
            fw_chain_body(Family::V4, "10.200.0.5", &fw).unwrap()
        );
        let accept = full.find("established,related").expect("prologue present");
        let deny = full
            .find("ip daddr 10.200.0.5 counter drop")
            .expect("policy present");
        assert!(
            accept < deny,
            "the conntrack accept must precede the policy drop:\n{full}"
        );
        // A firewall that is off stays a completely empty chain.
        let off = delonix_model::records::ContainerFw {
            enabled: false,
            ..fw
        };
        assert_eq!(fw_chain_prologue(&off), "");
    }

    /// The tail is the key a rule's counters are looked up by, so generator and reader
    /// must agree byte for byte. Reading a real `nft list chain` line back through
    /// `parse_fw_counters` has to land exactly on what `fw_rule_tail` produced —
    /// otherwise `ingress ls` silently shows `-` on every rule.
    #[test]
    fn counters_match_back_the_rule_that_generated_them() {
        let r = delonix_model::records::FwRule {
            dir: "in".into(),
            proto: "tcp".into(),
            port: "5432".into(),
            src: "10.200.0.0/16".into(),
            action: "allow".into(),
            note: String::new(),
            origin: None,
            ..Default::default()
        };
        let tail = fw_rule_tail(&r).expect("safe rule");
        // A single-host source must NOT carry `/32`: the kernel prints it as a bare
        // address, and the listed text is what the counter lookup matches on. Caught
        // live — an `--from <ip>/32` rule with real traffic showed `-` in `ingress ls`.
        let host = delonix_model::records::FwRule {
            src: "172.16.31.103/32".into(),
            ..r.clone()
        };
        let host_tail = fw_rule_tail(&host).expect("safe rule");
        assert!(host_tail.contains("ip saddr 172.16.31.103 "), "{host_tail}");
        assert!(!host_tail.contains("/32"), "{host_tail}");
        // A real prefix is left exactly as it is.
        let net = delonix_model::records::FwRule {
            src: "10.200.0.0/16".into(),
            ..r.clone()
        };
        assert!(fw_rule_tail(&net).unwrap().contains("10.200.0.0/16"));
        // Exactly how the kernel renders that rule once it has seen traffic.
        let listing = format!(
            "table inet dlxing {{\n\tchain fwdeadbeef {{\n\
             \t\tct state established,related counter packets 9 bytes 900 accept\n\
             \t\tip daddr 10.201.0.5 {} accept\n\
             \t\tip daddr 10.202.0.9 {} accept\n\t}}\n}}\n",
            tail.replace("counter accept", "counter packets 4 bytes 400"),
            tail.replace("counter accept", "counter packets 6 bytes 620"),
        );
        let parsed = parse_fw_counters(&listing);
        let summed: (u64, u64) = parsed
            .iter()
            .filter(|(text, _, _)| strip_fw_anchor(text) == tail)
            .fold((0, 0), |acc, (_, p, b)| (acc.0 + p, acc.1 + b));
        // Both addresses of a multi-homed container add up into the one rule.
        assert_eq!(summed, (10, 1020), "parsed: {parsed:?}\ntail: {tail}");
    }

    /// The verdict map is what a container's teardown and re-apply are keyed on, so a
    /// listing that spans lines (the shape nft actually prints) must not lose entries.
    #[test]
    fn parse_fwmap_reads_all_multiline_entries() {
        let listing = "table inet dlxing {\n\tmap fwmap {\n\t\ttype ipv4_addr : verdict\n\
                       \t\telements = { 10.201.0.5 : jump fwaaaaaaaa,\n\
                       \t\t             10.202.0.9 : jump fwaaaaaaaa,\n\
                       \t\t             10.203.0.7 : jump fwbbbbbbbb }\n\t}\n}\n";
        let els = parse_fwmap_elements(listing);
        assert_eq!(els.len(), 3, "{els:?}");
        // The LAST entry has no trailing comma — the one a naive split drops.
        assert!(
            els.contains(&("10.203.0.7".into(), "fwbbbbbbbb".into())),
            "{els:?}"
        );
        let mine: Vec<_> = els.iter().filter(|(_, c)| c == "fwaaaaaaaa").collect();
        assert_eq!(mine.len(), 2, "both addresses of the multi-homed container");
        assert!(parse_fwmap_elements("map fwmap { type ipv4_addr : verdict }").is_empty());
        // `list maps` prints them all: an empty map must not read its neighbour's.
        let all = "table inet dlxing {\n\tmap fwmap {\n\t\ttype ipv4_addr : verdict\n\t}\n\
            \tmap fwmap6 {\n\t\telements = { fd00::7 : jump fwab }\n\t}\n\tmap netpair {\n\t}\n}";
        assert!(parse_fwmap_elements(super::map_section(all, "fwmap")).is_empty());
        assert_eq!(
            parse_fwmap_elements(super::map_section(all, "fwmap6")),
            [("fd00::7".to_string(), "fwab".to_string())]
        );
        assert_eq!(super::map_section(all, "nosuch"), "");
        // #1030: an IPv6 key has `:`s of its own; the verdict follows the LAST one.
        let v6 = "map fwmap6 {\n\t\ttype ipv6_addr : verdict\n\t\telements = { fd00:200::250 : jump fw11b54437, fd00:200::251 : jump fw22c65548 }\n\t}";
        assert_eq!(
            parse_fwmap_elements(v6),
            vec![
                ("fd00:200::250".to_string(), "fw11b54437".to_string()),
                ("fd00:200::251".to_string(), "fw22c65548".to_string()),
            ]
        );
    }

    /// A network always has a pair with itself — `isolation_elements` installs
    /// `<b> . <b> : accept` to keep intra-network traffic open.
    ///
    /// If the parser counted them, a node with three networks and ZERO declared routes
    /// would report three routes, and each network would appear with a path to
    /// itself. Worse than noise: the reconciler would read those "routes" as
    /// existing and the plan would propose removing them — a `--prune` closing
    /// the traffic within each network.
    #[test]
    fn parse_netpair_ignores_the_self_pairs() {
        let listing = "table inet dlxing {\n\tmap netpair {\n\t\ttype ifname . ifname : verdict\n\
                       \t\telements = { \"dlxnaaaa\" . \"dlxnaaaa\" : accept,\n\
                       \t\t             \"dlxnbbbb\" . \"dlxnbbbb\" : accept,\n\
                       \t\t             \"dlxnaaaa\" . \"dlxnbbbb\" : accept }\n\t}\n}\n";
        let els = parse_netpair_elements(listing);
        assert_eq!(
            els.len(),
            1,
            "only the pair between distinct networks is a route: {els:?}"
        );
        // And it is the LAST element, the one with no comma in front — the same one a
        // naive split would lose.
        assert_eq!(els[0], ("dlxnaaaa".to_string(), "dlxnbbbb".to_string()));
        // Direction matters: the route is directed, so the inverted pair is not there.
        assert!(!els.contains(&("dlxnbbbb".into(), "dlxnaaaa".into())));
        // A map with no elements is not an unread map.
        assert!(
            parse_netpair_elements("map netpair { type ifname . ifname : verdict }").is_empty()
        );
    }

    /// **"Did this route pass any traffic?" had no answer**, and it was the only family
    /// of rules in this engine without a `counter` — ADR-0013 flagged it, and that is
    /// why the spike itself had to prove a blocked pair by comparing
    /// two destinations instead of reading a number.
    ///
    /// The format of this fixture was CAPTURED live (`nft` 1.0.9, a disposable
    /// netns, with real traffic passing) and not invented: with the
    /// `counter` flag on the map, the counter goes BETWEEN the key and the verdict, which is where
    /// a parser written for the old format breaks.
    #[test]
    fn parse_netpair_reads_the_counters_and_the_name_despite_them() {
        let listing = "table inet dlxing {\n\tmap netpair {\n\t\ttype ifname . ifname : verdict\n\
                       \t\tcounter\n\
                       \t\telements = { \"dlxnaaaa\" . \"dlxnaaaa\" counter packets 9 bytes 900 : accept,\n\
                       \t\t             \"dlxnaaaa\" . \"dlxnbbbb\" counter packets 2 bytes 168 : accept }\n\t}\n}\n";
        // The name still comes out clean — the counter cannot stick to it.
        let els = parse_netpair_elements(listing);
        assert_eq!(
            els,
            vec![("dlxnaaaa".to_string(), "dlxnbbbb".to_string())],
            "{els:?}"
        );
        // And the numbers arrive, with the self-pairs left out as always.
        let c = parse_netpair_counters(listing);
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0].1, (2, 168));
        // A map WITHOUT counters (old holder) reads as zero, does not break.
        let without = "elements = { \"a\" . \"b\" : accept }";
        assert_eq!(parse_netpair_counters(without)[0].1, (0, 0));
    }

    /// RF-NET-11 — the IPv6 bypass that the refusal closed before v6 was governed:
    /// with the firewall dropping on IPv4, the same container answered on port 80 over
    /// its ULA, because every rule the engine wrote only ever matched v4. ADR-0082
    /// phase 4 closed it the other way — by GOVERNING v6 (the `inet` firewall now
    /// matches both families) — so the default no longer needs the refusal. But the
    /// refusal MACHINERY stays intact for the `DELONIX_DISABLE_IPV6=1` escape (a kernel
    /// or site that wants no v6 at all), and this asserts both of its layers still
    /// exist for that path.
    #[test]
    fn ipv6_is_refused_at_both_layers() {
        // Layer 2 — forwarding of v6 dies in the holder, in its own table.
        let v6 = ingress_v6_refusal_ruleset();
        assert!(v6.contains("table ip6"), "{v6}");
        assert!(v6.contains("hook forward"), "{v6}");
        assert!(v6.contains("policy drop"), "{v6}");
        // Layer 1 — no v6 addresses at all inside the container's netns. `all` alone
        // is not enough (the per-interface knob wins for an interface that already
        // exists) and `default` is what covers an interface created later.
        let argv = disable_ipv6_argv("dlx-abc");
        let joined: Vec<String> = argv.iter().map(|a| a.join(" ")).collect();
        for key in ["all", "default", "eth0"] {
            assert!(
                joined
                    .iter()
                    .any(|c| c.contains(&format!("net.ipv6.conf.{key}.disable_ipv6=1"))),
                "missing the `{key}` knob: {joined:?}"
            );
        }
        assert!(joined.iter().all(|c| c.starts_with("netns exec dlx-abc ")));
    }

    /// The same refusal, one layer up: with v6 off the holder does not ADVERTISE a
    /// prefix either.
    ///
    /// The two layers above keep containers from using v6; neither stops the holder
    /// from announcing it. ADR-0082 phase 4 turned v6 governed-ON by default, so the
    /// RA emitter — the SLAAC `/64` that lets containers autoconfigure their ULA —
    /// now runs by default, and `DELONIX_DISABLE_IPV6=1` is what stops it (together
    /// with the whole v6 SDN). The prefix it announces is no longer ungoverned: the
    /// `inet` firewall governs v6 east-west exactly as it does v4.
    ///
    /// Asserted on the roster rather than on the live thread on purpose: the
    /// operator-facing proof is `tcpdump -ni delonix0 'icmp6 && ip6[40] == 134'`,
    /// and the presence/absence of a thread is explicitly NOT that proof. What is
    /// unit-testable is the decision, and that is what this pins.
    #[test]
    fn the_ra_emitter_runs_by_default_and_the_disable_escape_stops_it() {
        let mut env = crate::testenv::lock();

        // Default — the variable absent, which is the shipped configuration: v6 on,
        // so SLAAC runs.
        env.unset("DELONIX_DISABLE_IPV6");
        let names: Vec<&str> = control_plane_threads().iter().map(|(n, _)| *n).collect();
        assert!(
            names.contains(&"ra"),
            "the RA emitter must run with v6 on by default: {names:?}"
        );
        assert!(names.contains(&"dns"), "{names:?}");

        // Anything that is not exactly `1` leaves v6 on, same as `ipv6_enabled`.
        for on in ["0", "", "true", "no"] {
            env.set("DELONIX_DISABLE_IPV6", on);
            let names: Vec<&str> = control_plane_threads().iter().map(|(n, _)| *n).collect();
            assert!(
                names.contains(&"ra"),
                "`DELONIX_DISABLE_IPV6={on}` is not the off switch: {names:?}"
            );
        }

        // The escape must turn the whole v6 SDN off — RA included; DNS (not v6-gated)
        // must survive, or the escape becomes a node-wide outage instead of a toggle.
        env.set("DELONIX_DISABLE_IPV6", "1");
        let names: Vec<&str> = control_plane_threads().iter().map(|(n, _)| *n).collect();
        assert!(
            !names.contains(&"ra"),
            "DELONIX_DISABLE_IPV6=1 must stop the RA emitter: {names:?}"
        );
        assert!(names.contains(&"dns"), "{names:?}");
    }

    /// The holder's own services are not reachable from a container.
    ///
    /// Regression for the measured bypass of §4.2: every policy chain hangs off `forward`,
    /// and traffic addressed to the holder goes through `input` — so with no `input` chain
    /// a container reached the L7 proxy on its bridge gateway and was relayed to any
    /// backend, across namespaces and past the backend's `ingress policy deny`.
    ///
    /// Asserts the ORDER, not just the presence: the terminal drop has to be LAST. An
    /// allowlist entry emitted after it would be dead rule, and the failure mode of that
    /// mistake is silent (DNS stops working for every container on the node).
    #[test]
    fn the_holders_own_services_are_not_reachable_from_a_container() {
        let rs = ingress_table_ruleset();
        // Extracted LINE BY LINE, not by splitting on braces: a `split_once("}")` cuts at
        // the closing brace of the `{ 53, 67, 68 }` set, not at the end of the chain — the
        // first version of this test did exactly that and failed on a rule that was there
        // all along. The chain ends at the first line whose whole content is `}`.
        let lines: Vec<&str> = rs.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.contains("chain dlxinput"))
            .expect("the input chain has to exist");
        let end = start
            + 1
            + lines[start + 1..]
                .iter()
                .position(|l| l.trim() == "}")
                .expect("the input chain has to close");
        let body_lines: Vec<&str> = lines[start..end]
            .iter()
            .copied()
            .filter(|l| !l.trim().is_empty())
            .collect();
        let body = body_lines.join("\n");
        let body = body.as_str();
        assert!(body.contains("hook input"), "{body}");
        // What a container legitimately needs FROM the holder — and the host→slirp path.
        for allowed in [
            "ct state established,related accept",
            "iifname \"lo\" accept",
            "iifname \"tap0\" accept",
            // No network, so no peer to admit (ADR-0154 D2).
            "iifname \"wgo*\" udp dport 4789 counter drop",
            "udp dport { 53, 67, 68 } accept",
            "tcp dport 53 accept",
            "meta l4proto icmp accept",
        ] {
            assert!(body.contains(allowed), "missing `{allowed}`: {body}");
        }
        // Everything else that is NEW gets dropped, and that rule is the last one.
        let drop = body
            .find("ct state new counter drop")
            .expect("the terminal drop has to exist");
        assert!(
            body_lines
                .last()
                .expect("a non-empty chain body")
                .contains("ct state new counter drop"),
            "the drop must be the LAST rule, or the allowlist after it is dead: {body}"
        );
        for allowed in ["dport 53", "iifname \"tap0\""] {
            assert!(
                body.find(allowed).expect("allowlist entry") < drop,
                "`{allowed}` must be evaluated BEFORE the drop: {body}"
            );
        }
    }

    /// RF-NET-02 — the denials that no user rule can get in front of. The PRIORITY is
    /// the requirement, not just the presence of the rules: `fwguard` has to be
    /// evaluated before `fwdeny` (-10), before the per-container dispatch (-5) and
    /// before the default policy (0). A rule in a later chain cannot pre-empt it.
    #[test]
    fn sensitive_destinations_are_denied_before_any_rule() {
        let rs = ingress_table_ruleset();
        assert!(rs.contains("chain fwguard"), "{rs}");
        assert!(rs.contains("priority -20"), "{rs}");
        assert!(rs.contains("ip daddr 169.254.0.0/16 counter drop"), "{rs}");
        assert!(rs.contains("ip daddr 127.0.0.0/8 counter drop"), "{rs}");
        // The ordering claim, asserted rather than assumed — and asserted on the
        // VALUES, not on where the chains happen to appear in the text (the ruleset
        // declares `fwcont` before `fwdeny`, so textual order says nothing).
        // Only the FORWARD hook: priority orders chains within one hook, so comparing
        // against the nat chains (-100 prerouting, 100 postrouting) would be
        // meaningless — that is what the first version of this test got wrong.
        let priorities: Vec<i32> = rs
            .match_indices("hook forward priority ")
            .filter_map(|(i, m)| {
                rs[i + m.len()..]
                    .split(|c: char| c == ';' || c.is_whitespace())
                    .find(|t| !t.is_empty())?
                    .parse()
                    .ok()
            })
            .collect();
        assert!(
            priorities.len() >= 4,
            "expected every forward chain: {priorities:?}"
        );
        let guard = rs[rs.find("chain fwguard").unwrap()..]
            .split_once("priority ")
            .and_then(|(_, r)| r.split(';').next()?.trim().parse::<i32>().ok())
            .expect("fwguard declares a priority");
        assert!(
            priorities.iter().all(|p| guard <= *p),
            "fwguard ({guard}) must run before every other hook: {priorities:?}"
        );
        assert!(priorities.iter().filter(|p| **p == guard).count() == 1);
    }

    /// THE FINDING. The two unconditional denials used to be emitted only by
    /// [`ingress_table_ruleset`], whose one production caller builds the netns — and
    /// the reattach path never reloads it. So a node whose infra came up once with an
    /// escape hatch set kept the emptied chain for the whole life of the pin, which
    /// never restarts, and no later invocation repaired it.
    ///
    /// What makes repair possible is asserted here, not the message of any command:
    /// the script CREATES each chain with its hook and priority (so it also works on a
    /// table that predates the chain), FLUSHES it before refilling (so whatever the
    /// hatch left cannot survive), and renders the denials when the hatch is off.
    #[test]
    fn the_guard_script_repairs_a_chain_a_hatch_emptied() {
        // The repairing direction: no hatch set → both denials come back. v6 off here,
        // so this stays a pure v4-shape assertion; the v6 denials are covered by their
        // own test (`the_guard_refuses_v6_metadata_and_loopback_when_v6_is_on`).
        let strong = unconditional_guards_script_for(false, false, false, &BTreeMap::new());
        for chain in [FWGUARD_CHAIN, DLXINPUT_CHAIN] {
            let add = strong
                .find(&format!(
                    "add chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain} "
                ))
                .unwrap_or_else(|| panic!("`{chain}` has to be created: {strong}"));
            let flush = strong
                .find(&format!(
                    "flush chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain}\n"
                ))
                .unwrap_or_else(|| panic!("`{chain}` has to be flushed: {strong}"));
            assert!(
                add < flush,
                "`{chain}` must be created BEFORE it is flushed, or the flush fails on a \
                 table that never had it: {strong}"
            );
            // Every rule of that chain comes AFTER its flush, else the flush erases it.
            let first_rule = strong
                .find(&format!(
                    "add rule {INGRESS_FAMILY} {INGRESS_TABLE} {chain} "
                ))
                .unwrap_or_else(|| panic!("`{chain}` has to be refilled: {strong}"));
            assert!(
                flush < first_rule,
                "`{chain}` must be refilled AFTER the flush: {strong}"
            );
        }
        // The hook and priority are carried, so a table that lacks the chain gets it in
        // the right place rather than at the default priority.
        assert!(strong.contains(&format!(
            "add chain {INGRESS_FAMILY} {INGRESS_TABLE} {FWGUARD_CHAIN} {{ type filter hook forward priority {FWGUARD_PRIORITY}; }}"
        )), "{strong}");
        assert!(strong.contains(&format!(
            "add chain {INGRESS_FAMILY} {INGRESS_TABLE} {DLXINPUT_CHAIN} {{ type filter hook input priority {DLXINPUT_PRIORITY}; }}"
        )), "{strong}");
        for denial in [
            "ip daddr 169.254.0.0/16 counter drop",
            "ip daddr 127.0.0.0/8 counter drop",
            "ct state new counter drop",
        ] {
            assert!(strong.contains(denial), "missing `{denial}`: {strong}");
        }

        // The weakening direction, so the hatch is still a hatch: each one empties ONLY
        // its own chain, and the flush is still there — which is what lets the next
        // invocation without it put the denial back.
        let no_link_local = unconditional_guards_script_for(true, false, false, &BTreeMap::new());
        assert!(!no_link_local.contains("169.254.0.0/16"), "{no_link_local}");
        assert!(
            no_link_local.contains("ct state new counter drop"),
            "DELONIX_ALLOW_LINK_LOCAL must not touch the holder's own-services denial: \
             {no_link_local}"
        );
        let no_holder_input = unconditional_guards_script_for(false, true, false, &BTreeMap::new());
        assert!(
            !no_holder_input.contains("ct state new counter drop"),
            "{no_holder_input}"
        );
        assert!(
            no_holder_input.contains("169.254.0.0/16"),
            "DELONIX_ALLOW_HOLDER_INGRESS must not touch the metadata denial: \
             {no_holder_input}"
        );
        // Emptied means emptied, not absent: the chain is still created and flushed, so
        // the ruleset converges either way.
        for weakened in [&no_link_local, &no_holder_input] {
            for chain in [FWGUARD_CHAIN, DLXINPUT_CHAIN] {
                assert!(
                    weakened.contains(&format!(
                        "flush chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain}\n"
                    )),
                    "`{chain}` must still be flushed: {weakened}"
                );
            }
        }
        // Idempotent in the sense the reconciler relies on: same inputs, same script,
        // so the per-pin stamp is stable and the common call does no `nft` work.
        assert_eq!(
            strong,
            unconditional_guards_script_for(false, false, false, &BTreeMap::new())
        );
        assert_ne!(script_stamp(&strong), script_stamp(&no_link_local));
    }

    /// S2 — with IPv6 on by default (ADR-0082 phase 4), the metadata/credentials
    /// endpoint and the host loopback have v6 twins that the v4-only denials never
    /// touched. A container on a v6-capable cloud host would reach `fd00:ec2::254`
    /// (AWS IMDS) and `::1`, bypassing the single chain that refuses their v4 forms.
    /// So the guard must render the v6 drops when v6 is on, and ONLY then.
    #[test]
    fn the_guard_refuses_v6_metadata_and_loopback_when_v6_is_on() {
        let v6_on = unconditional_guards_script_for(false, false, true, &BTreeMap::new());
        for denial in [
            "ip6 daddr fd00:ec2::254 counter drop",
            "ip6 daddr ::1 counter drop",
        ] {
            assert!(
                v6_on.contains(denial),
                "v6 on must refuse `{denial}`: {v6_on}"
            );
        }
        // The v4 denials are unconditional — present in both directions.
        assert!(v6_on.contains("ip daddr 169.254.0.0/16 counter drop"));

        // v6 off: no ip6 refusal is emitted (there is nothing to filter — the v6
        // refusal table + per-netns disable take over, see `ipv6_enabled`).
        let v6_off = unconditional_guards_script_for(false, false, false, &BTreeMap::new());
        assert!(
            !v6_off.contains("ip6 daddr"),
            "v6 off must emit no ip6 rule: {v6_off}"
        );
        // Still a v4 guard, unchanged.
        assert!(v6_off.contains("ip daddr 169.254.0.0/16 counter drop"));

        // The escape hatch drops BOTH families: `DELONIX_ALLOW_LINK_LOCAL=1` is the
        // single switch for metadata/loopback, v4 and v6 alike.
        let hatch = unconditional_guards_script_for(true, false, true, &BTreeMap::new());
        assert!(!hatch.contains("ip6 daddr"), "{hatch}");
        assert!(!hatch.contains("169.254.0.0/16"), "{hatch}");
    }

    /// The base ruleset and the reconciler must render the SAME rules, or a node
    /// repairs itself into a shape different from the one it was built with — and the
    /// difference would be invisible until someone diffed a live table by hand.
    ///
    /// Compares the rule TEXT of both chains as the two paths emit it. This is the test
    /// that fails if someone edits one copy and not the other.
    #[test]
    fn the_built_table_and_the_reconciler_agree_on_every_rule() {
        // The three reads below (`ingress_table_ruleset`, `unconditional_guards_script`
        // and `fwguard_rules`) are the IMPURE wrappers: each one reads
        // `DELONIX_DISABLE_IPV6` from the process environment, which the battery shares.
        // Three siblings in this very module SET that variable, so without the lock a
        // read of ours can land between a writer's `set` and its restore — one side then
        // renders the two v4 rules and another the four. Same guard, same reason, as
        // `the_firewall_script_governs_both_families` and its two neighbours.
        let mut env = crate::testenv::lock();
        env.unset("DELONIX_DISABLE_IPV6"); // v6 on — the shipped default
        let root = tempfile::tempdir().unwrap();
        env.set("DELONIX_ROOT", root.path());
        let rs = ingress_table_ruleset();
        let script = unconditional_guards_script();
        for (chain, rules) in [
            (FWGUARD_CHAIN, fwguard_rules()),
            (DLXINPUT_CHAIN, dlxinput_rules()),
        ] {
            // What the BUILD path puts in the chain body.
            let lines: Vec<&str> = rs.lines().collect();
            let start = lines
                .iter()
                .position(|l| l.contains(&format!("chain {chain} ")))
                .unwrap_or_else(|| panic!("`{chain}` has to be in the base ruleset: {rs}"));
            let end = start
                + 1
                + lines[start + 1..]
                    .iter()
                    .position(|l| l.trim() == "}")
                    .unwrap_or_else(|| panic!("`{chain}` has to close: {rs}"));
            let built: Vec<String> = lines[start + 1..end]
                .iter()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            assert_eq!(
                built, rules,
                "the base ruleset's `{chain}` body must be exactly what the shared rule \
                 list renders"
            );
            // And what the RECONCILER puts in it.
            let prefix = format!("add rule {INGRESS_FAMILY} {INGRESS_TABLE} {chain} ");
            let reconciled: Vec<String> = script
                .lines()
                .filter_map(|l| l.strip_prefix(prefix.as_str()))
                .map(|r| r.to_string())
                .collect();
            assert_eq!(
                reconciled, rules,
                "the reconciler's `{chain}` rules must be exactly what the shared rule \
                 list renders — otherwise a repaired node differs from a freshly built one"
            );
        }
    }

    /// The forward-hook base chains of a ruleset, as `(name, priority, rule lines)`.
    fn forward_base_chains(rs: &str) -> Vec<(String, i32, Vec<String>)> {
        let mut out = Vec::new();
        let lines: Vec<&str> = rs.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            let Some(name) = l
                .trim()
                .strip_prefix("chain ")
                .and_then(|r| r.split_whitespace().next())
            else {
                continue;
            };
            let Some((_, rest)) = l.split_once("hook forward priority ") else {
                continue;
            };
            let prio: i32 = rest
                .split(|c: char| c == ';' || c.is_whitespace())
                .next()
                .and_then(|p| p.parse().ok())
                .expect("a numeric priority");
            let body = lines[i + 1..]
                .iter()
                .take_while(|b| b.trim() != "}")
                .map(|b| b.trim().to_string())
                .filter(|b| !b.is_empty())
                .collect();
            out.push((name.to_string(), prio, body));
        }
        out
    }

    /// NaaS audit P0-1. With both lookups in ONE base chain, the destination's
    /// `accept` ended that base chain and the source's egress chain was never walked —
    /// measured live: `egress policy deny` on A, A→B (same namespace) 3/3, A's drop
    /// counter 0. The fix is a property of the base ruleset: the SOURCE lookup sits in
    /// its own base chain, evaluated before the destination's, so an accept there only
    /// ends that chain and a drop there is final.
    #[test]
    fn the_source_egress_is_its_own_base_chain_evaluated_before_the_destination() {
        let rs = ingress_table_ruleset();
        let chains = forward_base_chains(&rs);
        let holding = |rule: &str| -> Vec<(String, i32)> {
            chains
                .iter()
                .filter(|(_, _, body)| body.iter().any(|b| b == rule))
                .map(|(n, p, _)| (n.clone(), *p))
                .collect()
        };
        let by_src = holding("ip saddr vmap @fwmap");
        let by_dst = holding("ip daddr vmap @fwmap");
        assert_eq!(by_src.len(), 1, "one source dispatch: {chains:?}");
        assert_eq!(by_dst.len(), 1, "one destination dispatch: {chains:?}");
        let ((src_chain, src_prio), (dst_chain, dst_prio)) = (&by_src[0], &by_dst[0]);
        assert_ne!(
            src_chain, dst_chain,
            "the two lookups in one base chain let the destination's accept skip the \
             source's egress: {chains:?}"
        );
        assert!(src_prio < dst_prio, "the source decides first: {chains:?}");
        // Still inside the network-wide policy and before the default forward.
        let prio_of = |n: &str| chains.iter().find(|c| c.0 == n).map(|c| c.1).unwrap();
        assert!(prio_of("fwdeny") < *src_prio && *dst_prio < prio_of("forward"));
        // Nothing else shares a priority with the dispatch: equal priorities have no
        // defined order between them.
        for p in [src_prio, dst_prio] {
            assert_eq!(chains.iter().filter(|c| c.1 == *p).count(), 1, "{chains:?}");
        }
    }

    /// The base ruleset is only loaded when the infra netns is BUILT, so a control
    /// restarted by this binary over a table an older one created would keep the P0-1
    /// dispatch forever. The migration applied on reattach has to end in exactly the
    /// shape a fresh setup has, and has to be safe to run twice (every restart).
    #[test]
    fn the_dispatch_migration_ends_in_the_shape_of_a_fresh_install() {
        let script = fw_dispatch_migration_script();
        let fresh = forward_base_chains(&ingress_table_ruleset());
        for (chain, prio, rule) in fw_dispatch_chains() {
            // Idempotent: flushed then refilled, never appended to.
            let flush = format!("flush chain {INGRESS_FAMILY} {INGRESS_TABLE} {chain}\n");
            let add = format!("add rule {INGRESS_FAMILY} {INGRESS_TABLE} {chain} {rule}\n");
            assert!(script.contains(&flush) && script.contains(&add), "{script}");
            assert!(script.find(&flush) < script.find(&add), "{script}");
            assert_eq!(script.matches(&add).count(), 1, "{script}");
            assert!(
                script.contains(&format!("hook forward priority {prio};")),
                "{script}"
            );
            let (_, p, body) = fresh.iter().find(|c| c.0 == chain).expect("in the ruleset");
            assert_eq!((*p, body.clone()), (prio, vec![rule.clone()]));
        }
        // The old `fwcont` carried BOTH lookups; only a flush removes the second one.
        assert!(script.contains(&format!(
            "flush chain {INGRESS_FAMILY} {INGRESS_TABLE} fwcont"
        )));
        assert!(
            !script.contains("delete"),
            "must not touch per-container state: {script}"
        );
    }

    pub(super) fn fw_rule(
        dir: &str,
        proto: &str,
        port: &str,
        src: &str,
        action: &str,
    ) -> delonix_model::records::FwRule {
        delonix_model::records::FwRule {
            dir: dir.into(),
            proto: proto.into(),
            port: port.into(),
            src: src.into(),
            action: action.into(),
            note: String::new(),
            origin: None,
            ..Default::default()
        }
    }

    pub(super) fn fw_with(
        rules: Vec<delonix_model::records::FwRule>,
    ) -> delonix_model::records::ContainerFw {
        delonix_model::records::ContainerFw {
            enabled: true,
            policy_in: String::new(),
            policy_out: String::new(),
            rules,
            namespace: "teamA".into(),
        }
    }

    /// NaaS audit P0-2. A rule the generator cannot render used to be SKIPPED and the
    /// rest applied: a `deny` vanished and its traffic fell into the default (allow).
    /// Now the whole spec is refused before a line of nft exists — which is what keeps
    /// the previous ruleset in force.
    #[test]
    fn an_invalid_rule_refuses_the_whole_firewall_instead_of_being_skipped() {
        let ip = ["10.200.0.5"];
        let good = fw_rule("out", "tcp", "5432", "10.200.0.9", "deny");
        let ok = firewall_script(
            &ip,
            &fw_with(vec![good.clone()]),
            "",
            "",
            &[],
            &Default::default(),
        )
        .expect("valid");
        assert!(
            ok.contains("ip saddr 10.200.0.5 ip daddr 10.200.0.9 tcp dport 5432 counter drop"),
            "{ok}"
        );

        let bad_cases = [
            fw_rule("out", "tcp", "80; flush ruleset", "", "deny"), // injection attempt
            fw_rule("out", "icmp", "80", "", "deny"),               // ICMP carries no port
            fw_rule("out", "tcp", "80", "2001:db8::/32", "deny"),   // v6 peer
            fw_rule("Out", "tcp", "80", "", "deny"),                // read as `in` before
            fw_rule("", "tcp", "80", "", "deny"),
            fw_rule("out", "tcp", "80", "", "Deny"),
            fw_rule("out", "tcp", "80", "", ""),
        ];
        for bad in bad_cases {
            let fw = fw_with(vec![good.clone(), bad.clone()]);
            match firewall_script(&ip, &fw, "", "", &[], &Default::default()) {
                Err(Error::FirewallJsonInvalid(m)) => {
                    assert!(m.contains("rule #2"), "names the rule: {m}")
                }
                other => panic!("{bad:?} must refuse the WHOLE spec, got {other:?}"),
            }
        }
        // A policy that is not `deny` used to be read as `allow`.
        for (pin, pout) in [("Deny", ""), ("", "drop"), ("closed", "")] {
            let mut fw = fw_with(vec![good.clone()]);
            fw.policy_in = pin.into();
            fw.policy_out = pout.into();
            assert!(
                matches!(
                    firewall_script(&ip, &fw, "", "", &[], &Default::default()),
                    Err(Error::FirewallJsonInvalid(_))
                ),
                "{pin:?}/{pout:?}"
            );
        }
    }

    /// ADR-0082 phase 4: with v6 on (the shipped default), one container is governed
    /// on BOTH families by ONE chain — its v4 address via `@fwmap`, its deterministic
    /// ULA via `@fwmap6`, the same rules anchored on `ip`/`ip6` and the namespace
    /// isolation on the family's own sets. A `policy deny` therefore denies v6 by
    /// default exactly as it denies v4 — the bypass is closed by GOVERNING v6, not by
    /// a blanket refusal.
    #[test]
    fn the_firewall_script_governs_both_families() {
        let mut env = crate::testenv::lock();
        env.unset("DELONIX_DISABLE_IPV6"); // v6 on — the shipped default
        let mut fw = fw_with(vec![fw_rule("in", "tcp", "22", "", "allow")]);
        fw.policy_in = "deny".into();
        let s =
            firewall_script(&["10.200.0.5"], &fw, "", "", &[], &Default::default()).expect("valid");
        // v4 — dispatch into the chain, the allow, and the default drop, as always.
        assert!(
            s.contains("add element inet dlxing fwmap { 10.200.0.5 : jump"),
            "{s}"
        );
        assert!(
            s.contains("ip daddr 10.200.0.5 tcp dport 22 counter accept"),
            "{s}"
        );
        assert!(s.contains("ip daddr 10.200.0.5 counter drop"), "{s}");
        // v6 — the SAME container's ULA (fd00:<o2>::<o3>:<o4>), the SAME rules.
        assert!(
            s.contains("add element inet dlxing fwmap6 { fd00:200::0:5 : jump"),
            "{s}"
        );
        assert!(
            s.contains("ip6 daddr fd00:200::0:5 tcp dport 22 counter accept"),
            "{s}"
        );
        assert!(s.contains("ip6 daddr fd00:200::0:5 counter drop"), "{s}");
        // The v6 namespace guard references the v6 sets, not the v4 ones: the
        // all-set anchor `ip6 saddr @dlxall6` and the namespace set `@dlxns6…`.
        assert!(s.contains("ip6 saddr @dlxall6"), "{s}");
        assert!(
            s.contains(&format!(
                "@{}",
                dlxns6_set(&namespace_isolation_key("teamA"))
            )),
            "{s}"
        );

        // And with v6 OFF, the script is v4-only again — no `fwmap6`, no `ip6`.
        env.set("DELONIX_DISABLE_IPV6", "1");
        let off =
            firewall_script(&["10.200.0.5"], &fw, "", "", &[], &Default::default()).expect("valid");
        assert!(!off.contains("fwmap6") && !off.contains("ip6"), "{off}");
    }

    /// `nft` accepts the dual-stack anti-spoof table — the v6 rules in particular,
    /// where the syntax is subtle: ICMPv6 ND from the port's OWN link-local (`@srcll6`,
    /// a MAC-pinned port's one EUI-64 `fe80::`) is allowed EXCEPT `nd-router-advert`
    /// (so it cannot pose as the gateway); a MAC-pinned port's ANY-OTHER `fe80::` is
    /// dropped (S4); DAD from `::` is allowed, the container's own ULA via `@src6`, and
    /// every other v6 source is dropped. Needs `nft` + `unshare -rn`; skips where the
    /// runner blocks the user namespace.
    #[test]
    fn nft_accepts_the_dual_stack_spoof_table() {
        let probe = std::process::Command::new("unshare")
            .args(["-rn", "nft", "--version"])
            .output();
        if !matches!(probe, Ok(ref o) if o.status.success()) {
            return;
        }
        let script = spoof_table_script(SpoofFamily::Bridge);
        let mut child = std::process::Command::new("unshare")
            .args(["-rn", "nft", "--check", "-f", "-"])
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "nft refused the anti-spoof table\n{script}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// H7: two long pod names sharing a prefix get distinct holder netns names;
    /// ids that fit, and long ids that are not pods, keep their old names.
    #[test]
    fn long_pod_names_get_distinct_netns_names() {
        let absent = |_: &str| false;
        let a = choose_netns_name("pod-frontend-a", &absent);
        let b = choose_netns_name("pod-frontend-b", &absent);
        assert_ne!(a, b);
        assert_eq!(a.len(), 12);
        assert!(a.starts_with("pod-"));
        assert_eq!(sanitize(&a), a, "the holder must not reshape it");
        assert_eq!(choose_netns_name("pod-db", &absent), "pod-db");
        assert_eq!(choose_netns_name("0123456789ab", &absent), "0123456789ab");
        let cri = format!("cri-{}", "f".repeat(64));
        assert_eq!(choose_netns_name(&cri, &absent), sanitize(&cri));
    }

    /// H7: a pod running from before the change lives in its truncated netns;
    /// it keeps resolving there until that netns is gone, and never once the
    /// new one exists.
    #[test]
    fn a_pod_from_before_keeps_its_truncated_netns() {
        let new = choose_netns_name("pod-frontend-a", &|_| false);
        let only_legacy = |n: &str| n == "pod-frontend";
        assert_eq!(
            choose_netns_name("pod-frontend-a", &only_legacy),
            "pod-frontend"
        );
        let both = |n: &str| n == "pod-frontend" || n == new;
        assert_eq!(choose_netns_name("pod-frontend-a", &both), new);
    }

    /// H8 of the 2026-12-02 production review: the v6 cover of a v4 peer.
    #[test]
    fn the_v6_cover_holds_every_ula_of_the_v4_prefix() {
        let c = |s: &str| crate::Cidr::parse(s).unwrap();
        assert_eq!(v6_cover_of(&c("10.210.0.7/32")), "fd00:210::0:7");
        assert_eq!(
            v6_cover_of(&c("10.210.0.7/32")),
            v6_of("10.210.0.7").unwrap()
        );
        assert_eq!(v6_cover_of(&c("10.210.5.0/24")), "fd00:210::5:0/112");
        assert_eq!(v6_cover_of(&c("10.210.4.0/22")), "fd00:210::/96");
        assert_eq!(v6_cover_of(&c("10.210.0.0/16")), "fd00:210::/96");
        assert_eq!(v6_cover_of(&c("10.0.0.0/8")), "fd00::/16");
    }

    /// H8: with the container's default ALLOW, a deny naming a peer must hold
    /// over IPv6 too — the peer's ULA used to fall to the default and get in.
    /// An allow naming a peer stays out of the v6 body (widening it would let in
    /// more than it named).
    #[test]
    fn a_deny_with_a_peer_holds_over_ipv6_and_an_allow_does_not_widen() {
        let fw = fw_with(vec![
            fw_rule("in", "tcp", "5432", "10.210.0.7", "deny"),
            fw_rule("in", "tcp", "8080", "10.210.0.9", "allow"),
        ]);
        let v6 = fw_chain_body(Family::V6, "fd00:210::0:5", &fw).unwrap();
        assert!(
            v6.lines().any(|l| l.contains("ip6 saddr fd00:210::0:7")
                && l.contains("dport 5432")
                && l.contains("drop")),
            "the deny is missing from the v6 body:\n{v6}"
        );
        assert!(
            !v6.contains("fd00:210::0:9"),
            "an allow was widened into v6:\n{v6}"
        );
    }

    /// `nft` accepts the cover prefixes as peers of a v6 deny.
    #[test]
    fn nft_accepts_the_v6_cover_of_a_deny() {
        let probe = std::process::Command::new("unshare")
            .args(["-rn", "nft", "--version"])
            .output();
        if !matches!(probe, Ok(ref o) if o.status.success()) {
            return;
        }
        let fw = fw_with(vec![
            fw_rule("in", "tcp", "5432", "10.210.0.7", "deny"),
            fw_rule("in", "any", "", "10.210.5.0/24", "deny"),
            fw_rule("out", "any", "", "10.210.0.0/16", "deny"),
            fw_rule("out", "any", "", "10.0.0.0/8", "deny"),
        ]);
        let body = fw_chain_body(Family::V6, "fd00:210::0:5", &fw).unwrap();
        let ns6 = dlxns6_set(&namespace_isolation_key("teamA"));
        let script = format!(
            "table inet t {{\n\
             \tset {DLXALL6_SET} {{ type ipv6_addr; }}\n\
             \tset {ns6} {{ type ipv6_addr; }}\n\
             \tchain c {{\n{body}\t}}\n}}\n"
        );
        let mut child = std::process::Command::new("unshare")
            .args(["-rn", "nft", "--check", "-f", "-"])
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "nft refused the v6 deny covers\n{script}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `nft` accepts a per-container v6 chain body — the namespace guard anchored on
    /// `ip6`/`@dlxall6`/`@dlxns6…` and the default drop — loaded in an `inet` table
    /// that declares the v6 sets it references. This is the v6 half of what
    /// `firewall_script` writes; the v4 half is covered by `policy_nft`'s golden set.
    #[test]
    fn nft_accepts_a_v6_container_chain() {
        let probe = std::process::Command::new("unshare")
            .args(["-rn", "nft", "--version"])
            .output();
        if !matches!(probe, Ok(ref o) if o.status.success()) {
            return;
        }
        let mut fw = fw_with(vec![fw_rule("in", "tcp", "22", "", "allow")]);
        fw.policy_in = "deny".into();
        let body = fw_chain_body(Family::V6, "fd00:200::0:5", &fw).unwrap();
        let ns6 = dlxns6_set(&namespace_isolation_key("teamA"));
        let script = format!(
            "table inet t {{\n\
             \tset {DLXALL6_SET} {{ type ipv6_addr; }}\n\
             \tset {ns6} {{ type ipv6_addr; }}\n\
             \tchain c {{\n{body}\t}}\n}}\n"
        );
        let mut child = std::process::Command::new("unshare")
            .args(["-rn", "nft", "--check", "-f", "-"])
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "nft refused the v6 container chain\n{script}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// NaaS audit P0-5. A network declared with its own CIDR was outside the holder's
    /// address guard, so its containers got no chain (refused) and no `@dlxall`
    /// membership (skipped in silence) — measured live: teamA→teamB 2/2 on
    /// `172.30.5.0/24`. A usable host of a DECLARED network is now a workload address;
    /// anything else is still refused, because the text goes into nft.
    #[test]
    fn a_container_on_a_declared_cidr_network_gets_a_firewall() {
        let defs = [
            NetDef::new("lab", "172.30.5.0/24"),
            NetDef::new("old", "10.201"),
        ];
        let fw = fw_with(vec![]);
        let s = firewall_script(&["172.30.5.10"], &fw, "", "", &defs, &Default::default())
            .expect("declared network");
        assert!(s.contains("172.30.5.10 : jump fw"), "{s}");
        assert!(
            s.contains("ip daddr 172.30.5.10 ip saddr @dlxall ct state new counter drop"),
            "{s}"
        );
        // Not declared → still refused.
        assert!(matches!(
            firewall_script(&["172.30.6.10"], &fw, "", "", &defs, &Default::default()),
            Err(Error::IpOutsideIngressSpace(_))
        ));
        assert!(!ip_in_declared_network("172.30.5.10", &[]));
        for refused in [
            "172.30.5.0",   // network
            "172.30.5.255", // broadcast
            "172.30.5.010", // not canonical
            "172.30.5.10 ", // stray byte
            "172.30.5.10;",
            "172.30.5.10/32",
        ] {
            assert!(!ip_in_declared_network(refused, &defs), "{refused:?}");
        }
        // The legacy two-octet prefix still means its /16.
        assert!(ip_in_declared_network("10.201.3.4", &defs));
    }

    #[test]
    fn fw_chain_name_is_deterministic() {
        assert_eq!(fw_chain_name("10.200.0.5"), fw_chain_name("10.200.0.5"));
        assert!(fw_chain_name("10.200.0.5").starts_with("fw"));
        assert_ne!(fw_chain_name("10.200.0.5"), fw_chain_name("10.200.0.6"));
    }

    #[test]
    fn ruleset_has_forward_filter_chain() {
        assert!(ingress_table_ruleset().contains("chain forward"));
        assert!(ingress_table_ruleset().contains("hook forward"));
    }

    #[test]
    fn validate_publish_guards_inputs() {
        assert!(validate_publish("tcp", "8080", "10.200.0.5", "80").is_ok());
        assert!(validate_publish("udp", "53", "10.200.1.9", "53").is_ok());
        assert!(validate_publish("sctp", "80", "10.200.0.5", "80").is_err()); // proto
        assert!(validate_publish("tcp", "0", "10.200.0.5", "80").is_err()); // port 0
        assert!(validate_publish("tcp", "8080", "10.99.0.5", "80").is_err()); // IP outside the subnet
        assert!(!is_port("70000") && !is_port("abc") && is_port("443"));
    }

    #[test]
    fn container_ip_in_infra_subnet() {
        // `container_ip` consults the IPAM registry under the ambient root.
        let root = crate::testenv::TempRoot::new();
        let ip = container_ip("0a0b0c0d1122");
        assert!(ip.starts_with(&format!("{INFRA_PREFIX}.")), "{ip}");
        assert!(crate::valid_ip_in_subnet(INFRA_PREFIX, &ip), "{ip}");
        assert_eq!(ip, container_ip("0a0b0c0d1122")); // deterministic
        root.close();
    }

    #[test]
    fn valid_fdb_dst_accepts_only_ips() {
        // textual IPv4/IPv6 — accepted.
        assert!(valid_fdb_dst("10.0.0.1"));
        assert!(valid_fdb_dst("192.168.1.254"));
        assert!(valid_fdb_dst("fd00::1"));
        assert!(valid_fdb_dst("2001:db8::a2f"));
        // Injection / garbage — refused (the dst goes to argv of `bridge fdb`, but we keep
        // the audit's valid_* discipline: nothing with a space/`;`/`|`/`$` passes).
        assert!(!valid_fdb_dst(""));
        assert!(!valid_fdb_dst("10.0.0.1; rm -rf /"));
        assert!(!valid_fdb_dst("$(curl evil)"));
        assert!(!valid_fdb_dst("10.0.0.1 dev eth0"));
        assert!(!valid_fdb_dst(&"a".repeat(46))); // above the textual IPv6 cap
    }

    #[test]
    fn the_standard_service_name_resolves_to_name_and_namespace() {
        assert_eq!(
            parse_internal_name("web.data.svc.delonix.internal"),
            Some(("web".into(), Some("data".into())))
        );
        assert_eq!(
            parse_internal_name("WEB.Data.svc.delonix.internal."),
            Some(("web".into(), Some("data".into())))
        );
        // One label before `.svc` is the OLD form with a namespace called `svc`.
        assert_eq!(
            parse_internal_name("web.svc.delonix.internal"),
            Some(("web".into(), Some("svc".into())))
        );
        // The old spelling keeps meaning what it meant.
        assert_eq!(
            parse_internal_name("web.data.delonix.internal"),
            Some(("web".into(), Some("data".into())))
        );
        assert_eq!(service_fqdn("web", "data"), "web.data.svc.delonix.internal");
        // and the two spellings are each other's inverse
        let f = service_fqdn("api", "prod");
        assert_eq!(
            parse_internal_name(&f),
            Some(("api".into(), Some("prod".into())))
        );
    }

    #[test]
    fn parse_internal_name_handles_all_schemes() {
        // simple <name> → no namespace (any)
        assert_eq!(parse_internal_name("web"), Some(("web".into(), None)));
        // legacy .delonix.io → WHOLE name, no namespace
        assert_eq!(
            parse_internal_name("web.delonix.io"),
            Some(("web".into(), None))
        );
        // internal FQDN with namespace → verifies
        assert_eq!(
            parse_internal_name("web.data.delonix.internal"),
            Some(("web".into(), Some("data".into())))
        );
        // trailing dot + uppercase normalized
        assert_eq!(
            parse_internal_name("API.PROD.delonix.internal."),
            Some(("api".into(), Some("prod".into())))
        );
        // ANTI-HIJACK: an external domain with a dot is NOT split into namespace
        // (stays as a whole name; matches no container 'foo.com' → forwards).
        assert_eq!(
            parse_internal_name("foo.com"),
            Some(("foo.com".into(), None))
        );
        assert_eq!(
            parse_internal_name("api.github.com"),
            Some(("api.github.com".into(), None))
        );
        // only the suffix → None
        assert_eq!(parse_internal_name(".delonix.internal"), None);
        assert_eq!(parse_internal_name(""), None);
    }

    const IP: [u8; 4] = [10, 250, 0, 9];

    #[test]
    fn a_known_name_answers_nodata_not_servfail_for_aaaa() {
        // THE regression this file exists to prevent. `getaddrinfo()` asks for A
        // and AAAA together; when the AAAA half was forwarded, the upstream said
        // SERVFAIL for a bare container name and musl/glibc failed the WHOLE
        // lookup — `wget http://weba:8080/` died with `bad address` while the A
        // record resolved perfectly. NoData is what keeps the A half usable.
        assert_eq!(
            dns_action_owned(QTYPE_AAAA, is_internal_zone("weba"), Some(IP)),
            DnsAction::NoData,
            "AAAA for a name we know must be answered locally, never forwarded"
        );
        assert_eq!(
            dns_action_owned(QTYPE_A, is_internal_zone("weba"), Some(IP)),
            DnsAction::Answer(IP)
        );
        // Same for a fully-qualified internal name, and for any other type.
        assert_eq!(
            dns_action_owned(
                QTYPE_AAAA,
                is_internal_zone("weba.teamA.delonix.internal"),
                Some(IP)
            ),
            DnsAction::NoData
        );
        assert_eq!(
            dns_action_owned(15, is_internal_zone("weba"), Some(IP)),
            DnsAction::NoData
        ); // MX
    }

    #[test]
    fn directed_dns_knows_is_a_decision_table() {
        const PEER: [u8; 4] = [10, 89, 0, 2];
        const SELF: [u8; 4] = [10, 89, 0, 9];
        // No restriction (the default): the field is absent from the index, so
        // the client resolves everything, exactly as before this gate existed.
        assert!(dns_knows_allows(None, "db", PEER, SELF));
        // `--knows-none` (empty allowlist): resolves no OTHER peer...
        assert!(!dns_knows_allows(Some(&vec![]), "db", PEER, SELF));
        // ...but a workload always resolves ITSELF by name.
        assert!(dns_knows_allows(Some(&vec![]), "self", SELF, SELF));
        // `--knows db`: resolves `db`, refuses everything else.
        let knows = vec!["db".to_string()];
        assert!(dns_knows_allows(Some(&knows), "db", PEER, SELF));
        assert!(dns_knows_allows(Some(&knows), "DB", PEER, SELF)); // case-insensitive
        assert!(!dns_knows_allows(Some(&knows), "cache", PEER, SELF));
        // The qualified form (`db.prod`, whose cname carries the namespace) still
        // matches an allowlist that names the bare container.
        assert!(dns_knows_allows(Some(&knows), "db.prod", PEER, SELF));
        assert!(!dns_knows_allows(Some(&knows), "cache.prod", PEER, SELF));
    }

    #[test]
    fn our_zone_never_leaves_the_node() {
        // An unknown name under our own zone is OURS to refuse. Forwarding it
        // leaked every workload and namespace name to an external resolver and
        // paid its latency (measured: 9.03s per query with the upstream down)
        // to be told what we already knew.
        for name in [
            "naoexiste.teamA.delonix.internal",
            "weba.teamB.delonix.internal", // right name, WRONG namespace
            "delonix.internal",
            "WEBA.TEAMB.DELONIX.INTERNAL.", // case + trailing dot
        ] {
            assert_eq!(
                dns_action_owned(QTYPE_A, is_internal_zone(name), None),
                DnsAction::NxDomain,
                "{name} is in our zone: must be an authoritative NXDOMAIN"
            );
            assert_eq!(
                dns_action_owned(QTYPE_AAAA, is_internal_zone(name), None),
                DnsAction::NxDomain
            );
        }
    }

    #[test]
    fn external_names_are_still_forwarded() {
        // The other half of the contract: claiming authority too widely would
        // blackhole the internet for every container. `.delonix.io` is a REAL
        // public domain and is deliberately NOT ours.
        for name in [
            "google.com",
            "api.github.com",
            "delonix.io",
            "web.delonix.io",
        ] {
            assert_eq!(
                dns_action_owned(QTYPE_A, is_internal_zone(name), None),
                DnsAction::Forward
            );
            assert_eq!(
                dns_action_owned(QTYPE_AAAA, is_internal_zone(name), None),
                DnsAction::Forward
            );
        }
        assert!(!is_internal_zone("notdelonix.internal.example.com"));
        // ...but a legacy `.delonix.io` name we DO know still answers locally.
        assert_eq!(
            dns_action_owned(QTYPE_A, is_internal_zone("web.delonix.io"), Some(IP)),
            DnsAction::Answer(IP)
        );
    }

    fn entry(ns: &str, allow: &[&str]) -> DnsEntry {
        DnsEntry {
            ip: IP,
            ns: ns.into(),
            allow_in: allow.iter().filter_map(|c| scoping_allow_cidr(c)).collect(),
            nets: Vec::new(),
        }
    }

    /// The two measured defects and the rules around them, as a table.
    #[test]
    fn a_peer_resolves_only_to_an_address_on_a_network_the_client_shares() {
        let m1 = DnsEntry {
            ip: [10, 1, 0, 5],
            ns: "default".into(),
            allow_in: Vec::new(),
            nets: vec![("d1".into(), [10, 1, 0, 5]), ("d2".into(), [10, 2, 0, 7])],
        };
        let only_d2 = DnsEntry {
            ip: [10, 2, 0, 9],
            ns: "default".into(),
            allow_in: Vec::new(),
            nets: vec![("d2".into(), [10, 2, 0, 9])],
        };
        let on = |via: &str, all: &[&str]| ClientNets {
            via: via.into(),
            all: all.iter().map(|s| s.to_string()).collect(),
        };
        let c1 = [10, 1, 0, 2];
        let c2 = [10, 2, 0, 3];
        // Same network: its address there.
        assert_eq!(
            dns_pick_addr(&m1, c1, Some(&on("d1", &["d1"]))),
            Some([10, 1, 0, 5])
        );
        // Multi-homed peer seen from its SECOND network: the d2 address, not
        // the primary one d2 cannot reach.
        assert_eq!(
            dns_pick_addr(&m1, c2, Some(&on("d2", &["d2"]))),
            Some([10, 2, 0, 7])
        );
        // No network in common: nothing (was: an unreachable address).
        assert_eq!(dns_pick_addr(&only_d2, c1, Some(&on("d1", &["d1"]))), None);
        // A multi-homed CLIENT asking from d1 still finds a d2-only peer.
        assert_eq!(
            dns_pick_addr(&only_d2, c1, Some(&on("d1", &["d1", "d2"]))),
            Some([10, 2, 0, 9])
        );
        // The network the query came from wins over another shared one.
        assert_eq!(
            dns_pick_addr(&m1, [10, 2, 0, 4], Some(&on("d2", &["d1", "d2"]))),
            Some([10, 2, 0, 7])
        );
        // Itself, from any of its own addresses.
        assert_eq!(
            dns_pick_addr(&m1, [10, 2, 0, 7], Some(&on("d2", &["d1", "d2"]))),
            Some([10, 2, 0, 7])
        );
        // A `kind: Dependency` allow for this client keeps the primary address.
        let opened = DnsEntry {
            allow_in: vec![scoping_allow_cidr("10.1.0.2/32").unwrap()],
            ..only_d2.clone()
        };
        assert_eq!(
            dns_pick_addr(&opened, c1, Some(&on("d1", &["d1"]))),
            Some([10, 2, 0, 9])
        );
        // What the index cannot place keeps the old answer: a VM entry, or a
        // client that is not a known container.
        assert_eq!(
            dns_pick_addr(&entry("default", &[]), c1, Some(&on("d1", &["d1"]))),
            Some(IP)
        );
        assert_eq!(dns_pick_addr(&only_d2, c1, None), Some([10, 2, 0, 9]));
    }

    #[test]
    fn a_tenant_cannot_resolve_another_tenants_workload() {
        // THE leak (measured before the fix): `client`@teamA resolved
        // `webb`@teamB to its exact address while the dataplane correctly
        // dropped the packets — a name that resolves and a connection that
        // hangs, which is the worst of both outcomes.
        let webb = entry("teamB", &[]);
        assert!(!dns_scope_allows(&webb, "teamA", [10, 250, 0, 5]));
        assert!(dns_scope_allows(&webb, "teamB", [10, 250, 0, 5]));
        // Case must not be a way around it.
        assert!(dns_scope_allows(&webb, "TEAMB", [10, 250, 0, 5]));
    }

    #[test]
    fn the_shared_namespace_stays_reachable_from_everywhere() {
        // ADR-0011 §5: `default` is the shared space you get by not naming one.
        // It is reachable from any namespace on the dataplane, so the resolver
        // says so too — and that is NOT the leak, because teamA still cannot
        // see teamB (asserted above).
        let shared = entry("default", &[]);
        for asker in ["default", "teamA", "teamB"] {
            assert!(dns_scope_allows(&shared, asker, [10, 250, 0, 5]));
        }
    }

    #[test]
    fn an_explicit_dependency_makes_the_name_resolvable_across_namespaces() {
        // A `kind: Dependency` opens the boundary in one direction. Without
        // this, it would work by address and not by name — the "accepted and
        // then ignored" shape this repo keeps removing.
        let db = entry("teamB", &["10.250.0.5/32"]);
        assert!(dns_scope_allows(&db, "teamA", [10, 250, 0, 5]));
        // ...and ONLY for the address the dependency actually named.
        assert!(!dns_scope_allows(&db, "teamA", [10, 250, 0, 6]));
        // A subnet-wide allow works the same way.
        let wide = entry("teamB", &["10.250.0.0/24"]);
        assert!(dns_scope_allows(&wide, "teamA", [10, 250, 0, 200]));
        assert!(!dns_scope_allows(&wide, "teamA", [10, 250, 1, 1]));
    }

    #[test]
    fn an_allow_from_anywhere_does_not_republish_the_name_to_every_tenant() {
        // `0.0.0.0/0` is a port-level decision ("this port is open to the
        // world"), not "publish this name to all tenants". Letting it through
        // here would quietly restore the global visibility the ADR removes, via
        // the single most common firewall rule there is.
        let e = entry("teamB", &["0.0.0.0/0", "*", ""]);
        assert!(
            e.allow_in.is_empty(),
            "world-wide allows must not be indexed"
        );
        assert!(!dns_scope_allows(&e, "teamA", [10, 250, 0, 5]));
    }

    #[test]
    fn a_dead_workload_stops_answering_to_its_name() {
        // Measured before the fix: a container that exited on its own kept its
        // address in the record and `nslookup` kept handing it out, so a caller
        // waited for a timeout against a service that was gone instead of
        // failing fast — and the lease goes back to the IPAM, so that name can
        // come to point at whichever workload gets the address next.
        for alive in ["Running", "Paused", "Created"] {
            assert!(
                dns_state_serves(Some(alive)),
                "{alive} still holds the address"
            );
        }
        for dead in ["Stopped", "Crashed"] {
            assert!(!dns_state_serves(Some(dead)), "{dead} must not resolve");
        }
        // `Failed(code)` and the legacy `Exited` serialize as OBJECTS, so they
        // arrive as `None` — same as a record with no state at all. Both must
        // fail closed: a stale address is worse than an NXDOMAIN.
        assert!(!dns_state_serves(None));
        assert!(!dns_state_serves(Some("nonsense")));
    }

    #[test]
    fn a_short_qualified_name_is_ours_only_when_the_namespace_exists_here() {
        // `api.loja` must be answered authoritatively (NXDOMAIN on a miss)
        // rather than forwarded with the tenant's namespace attached...
        let mut idx = DnsIndex::default();
        idx.known_ns.insert("loja".into());
        assert!(idx.known_ns.contains("loja"));
        // ...but ownership must not spill onto real domains. `api.github.com`
        // has more than one label after the head, and a container in a
        // namespace called `com` must never make us claim `github.com` —
        // that check is the `!ns.contains('.')` half.
        let owns = |n: &str| {
            let n = n.trim_end_matches('.').to_lowercase();
            match n.split_once('.') {
                Some((h, ns)) => !h.is_empty() && !ns.contains('.') && idx.known_ns.contains(ns),
                None => false,
            }
        };
        assert!(owns("api.loja"));
        assert!(owns("API.LOJA."));
        assert!(!owns("api.github.com"));
        assert!(!owns("github.com"));
        assert!(!owns("api.outra"));
        assert!(!owns("loja"));
    }

    #[test]
    fn ownership_decides_nxdomain_versus_forward() {
        // The table itself, with ownership already answered.
        assert_eq!(
            dns_action_owned(QTYPE_A, true, None),
            DnsAction::NxDomain,
            "ours and unknown: answer it ourselves, never forward"
        );
        assert_eq!(dns_action_owned(QTYPE_A, false, None), DnsAction::Forward);
        assert_eq!(
            dns_action_owned(QTYPE_AAAA, false, Some(IP)),
            DnsAction::NoData,
            "a name we can answer never gets its AAAA forwarded"
        );
    }

    #[test]
    fn parse_cidr_handles_the_forms_the_firewall_actually_stores() {
        assert_eq!(
            parse_cidr("10.0.0.1"),
            Some((u32::from_be_bytes([10, 0, 0, 1]), u32::MAX))
        );
        assert_eq!(parse_cidr("10.0.0.0/8").map(|c| c.1), Some(0xff00_0000));
        assert_eq!(parse_cidr("0.0.0.0/0"), Some((0, 0)));
        assert_eq!(parse_cidr("*"), Some((0, 0)));
        assert_eq!(parse_cidr("10.0.0.0/33"), None);
        assert_eq!(parse_cidr("nonsense"), None);
        // /24 boundary, both sides
        let c = parse_cidr("192.168.1.0/24").unwrap();
        assert!(cidr_contains(c, [192, 168, 1, 255]));
        assert!(!cidr_contains(c, [192, 168, 2, 0]));
    }

    #[test]
    fn negative_reply_is_a_wellformed_answerless_response() {
        // question: "weba" A IN, RD set
        let mut q = vec![0xab, 0xcd, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        q.extend_from_slice(&[4, b'w', b'e', b'b', b'a', 0]);
        q.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
        let qend = q.len();
        let r = negative_reply(&q, qend, RCODE_NXDOMAIN);
        assert_eq!(&r[0..2], &[0xab, 0xcd], "the ID must be echoed back");
        assert_eq!(r[2] & 0x80, 0x80, "QR");
        assert_eq!(r[2] & 0x04, 0x04, "AA: we are authoritative for this");
        assert_eq!(r[2] & 0x01, 0x01, "RD copied from the query, not assumed");
        assert_eq!(r[3] & 0x0f, RCODE_NXDOMAIN);
        assert_eq!(&r[4..6], &[0, 1], "QDCOUNT=1");
        assert_eq!(&r[6..8], &[0, 0], "ANCOUNT=0");
        assert_eq!(&r[12..], &q[12..qend], "the question is echoed verbatim");
        // NODATA differs from NXDOMAIN ONLY in the rcode — that one nibble is
        // what tells a resolver "carry on" instead of "the lookup failed".
        let nd = negative_reply(&q, qend, RCODE_NOERROR);
        assert_eq!(nd[3] & 0x0f, 0);
        assert_eq!(nd[..3], r[..3]);
    }

    #[test]
    fn fdb_presence_is_exact_token_not_substring() {
        // The real output of `bridge fdb show`: each destination is an isolated token.
        let have = "00:00:00:00:00:00 dst 10.0.0.50 self permanent\n\
                    1a:2b:3c:4d:5e:6f master br0 permanent";
        let present = |dst: &str| have.lines().any(|l| l.split_whitespace().any(|t| t == dst));
        assert!(present("10.0.0.50")); // actually present
        assert!(!present("10.0.0.5")); // NOT present — even though it's a substring of 10.0.0.50
    }

    #[test]
    fn set_vxlan_empty_peers_uses_sentinel_token() {
        // With no peers, the CSV would collapse to nothing and the control-loop (split_whitespace)
        // would see 5 tokens instead of 6 — the `-` sentinel keeps the arity. (Doesn't touch
        // the holder: we only validate the command's shape, building it by hand like the wrapper.)
        let dsts: Vec<String> = Vec::new();
        let csv = if dsts.is_empty() {
            "-".to_string()
        } else {
            dsts.join(",")
        };
        assert_eq!(csv, "-");
        let cmd = format!("vxlan dlxvx0042 66 dlxn0000002a 10.201.0.1 {csv}");
        assert_eq!(cmd.split_whitespace().count(), 6);
        // With peers, a single CSV token (no spaces) preserves the arity.
        let csv2 = ["10.0.0.2".to_string(), "10.0.0.3".to_string()].join(",");
        let cmd2 = format!("vxlan dlxvx0042 66 dlxn0000002a 10.201.0.1 {csv2}");
        assert_eq!(cmd2.split_whitespace().count(), 6);
    }

    #[test]
    fn base_root_e_runtime_dir_honram_env_vars_explicitas() {
        // This test rewrites process-global state. Until 2026-08-29 it did so
        // holding NO lock, while `ipam`'s tests held one private to their own
        // module — so it silently redirected their state root mid-run
        // (reproduced 10/10). The guard is now crate-wide, and it also puts the
        // ambient values back when it drops.
        let mut env = crate::testenv::lock();

        // with DELONIX_ROOT set, ingress_dir is deterministic and does NOT depend
        // on the uid (essential for the holder with uid mapped to 0).
        env.set("DELONIX_ROOT", "/tmp/dlx-test-root");
        assert_eq!(ingress_dir(), PathBuf::from("/tmp/dlx-test-root/ingress"));

        // BUG FOUND live (a genuinely long DELONIX_ROOT, e.g. a deep test/tmp
        // path): `slirp_sock_path`/`control_sock_path` used to nest directly
        // under `ingress_dir()` (== DELONIX_ROOT-derived), and Linux's
        // AF_UNIX `sun_path` is capped at 108 bytes — `bind()` failed with
        // "path must be shorter than SUN_LEN" even though DELONIX_ROOT itself
        // (a regular directory, PATH_MAX-limited) was completely valid.
        // `runtime_dir()` MUST stay independent of DELONIX_ROOT's length,
        // proven here with a DELONIX_ROOT deliberately deep enough that a
        // socket nested under it would exceed SUN_LEN.
        env.set(
            "DELONIX_ROOT",
            "/tmp/a/very/deeply/nested/delonix/root/that/would/exceed/SUN_LEN/if/a/socket/lived/under/it/like/before",
        );
        env.set(RUNTIME_DIR_ENV, "/tmp/dlx-rt-test");
        assert_eq!(runtime_dir(), PathBuf::from("/tmp/dlx-rt-test"));
        assert_eq!(
            slirp_sock_path(),
            PathBuf::from("/tmp/dlx-rt-test/slirp.sock")
        );
        assert_eq!(
            control_sock_path(),
            PathBuf::from("/tmp/dlx-rt-test/control.sock")
        );
        env.unset(RUNTIME_DIR_ENV);

        // Rootless fallback: `/tmp`, uid-scoped — NOT `/run`-based (see
        // `runtime_dir`'s doc comment for why: the holder remounts `/run` as an
        // empty tmpfs for its own `/run/netns`, which would hide anything the
        // parent created there first).
        //
        // With a NON-default `DELONIX_ROOT` still set, the dir is now scoped to
        // that root as well (`root_suffix`). This assertion used to demand the
        // bare uid-scoped path for EVERY root, which is precisely the sharing
        // that let one root's `teardown()` delete another's sockets.
        // SAFETY: `geteuid` takes no arguments and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let with_root = runtime_dir();
        assert_ne!(
            with_root,
            std::env::temp_dir().join(format!("delonix-net-{uid}")),
            "an alternative root must NOT share the default root's folder"
        );

        // The invariant this section has always existed to protect, and that the
        // per-root separation cannot sacrifice: the path does not grow with the
        // length of `DELONIX_ROOT` (AF_UNIX `sun_path` = 108 bytes). The root
        // above is deliberately deep; the suffix is fixed-width.
        assert!(
            control_sock_path().as_os_str().len() < 108,
            "socket de {} bytes — passaria o SUN_LEN: {}",
            control_sock_path().as_os_str().len(),
            control_sock_path().display()
        );

        // And the DEFAULT root keeps the bare name, byte for byte — this is what makes
        // this change safe to publish: a holder already running from an earlier
        // binary resolves exactly the same path as always.
        env.unset("DELONIX_ROOT");
        assert_eq!(
            runtime_dir(),
            std::env::temp_dir().join(format!("delonix-net-{uid}"))
        );
    }

    /// #1598 — EVERY euid resolves under `/tmp`, never `/run`, including the
    /// INITIAL namespace's real root (uid 0). It used to get `/run/delonix-net`,
    /// which the holder hides behind its own `mount -t tmpfs none /run`, so every
    /// `--net <custom>` container, Pod and VM failed as real root. This pins the
    /// uid-0 case the suite otherwise cannot reach: `runtime_dir()` reads the live
    /// `geteuid()`, and the test process is not root — hence `runtime_dir_for`.
    #[test]
    fn runtime_dir_is_under_tmp_for_every_uid_including_real_root() {
        let mut env = crate::testenv::lock();
        // Default root → `root_suffix()` is empty; isolate from an ambient one.
        env.unset("DELONIX_ROOT");
        let tmp = std::env::temp_dir();
        for uid in [0u32, 1000, 65534] {
            let dir = runtime_dir_for(uid);
            assert_eq!(
                dir,
                tmp.join(format!("delonix-net-{uid}")),
                "uid {uid} must resolve to the uid-scoped /tmp path"
            );
            assert!(
                !dir.starts_with("/run"),
                "uid {uid} must NOT resolve under /run (the holder remounts it): {}",
                dir.display()
            );
        }
    }

    /// R4 — `ensure_runtime_dir` must not ADOPT a predictable path an attacker can
    /// pre-create on a shared host. It makes the dir `0700` when fresh, tightens it if
    /// it is ours but loose, and REFUSES anything that is not a directory we own (a
    /// planted symlink is the realistic hijack primitive, and the one we can simulate
    /// without a second uid). The old code did `create_dir_all` + a discarded
    /// `set_permissions`, which adopted the attacker's directory silently.
    #[test]
    fn ensure_runtime_dir_is_fail_closed_on_a_hijacked_path() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().expect("base");
        let mut env = crate::testenv::lock();

        // 1) Fresh path: created, and created 0700 — not inheriting the umask.
        let fresh = base.path().join("fresh");
        env.set(RUNTIME_DIR_ENV, &fresh);
        ensure_runtime_dir().expect("fresh dir created");
        let mode = std::fs::symlink_metadata(&fresh)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "fresh runtime dir must be 0700, got {mode:o}");

        // 2) Ours but loose (world-writable): tightened to 0700, and the result of
        //    the chmod is now CHECKED — the old `let _` hid exactly this.
        let loose = base.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o777)).unwrap();
        env.set(RUNTIME_DIR_ENV, &loose);
        ensure_runtime_dir().expect("loose-but-ours dir accepted");
        let mode = std::fs::symlink_metadata(&loose)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o700,
            "a loose dir we own must be tightened, got {mode:o}"
        );

        // 3) A symlink planted at the predictable path is REFUSED, never followed —
        //    fail-closed, so the sockets never land wherever the link points.
        let target = base.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let planted = base.path().join("planted");
        std::os::unix::fs::symlink(&target, &planted).unwrap();
        env.set(RUNTIME_DIR_ENV, &planted);
        assert!(
            ensure_runtime_dir().is_err(),
            "a symlink at the runtime-dir path must be refused, not followed"
        );

        // 4) A plain file squatting the path is refused too (not a directory).
        let file = base.path().join("squat");
        std::fs::write(&file, b"x").unwrap();
        env.set(RUNTIME_DIR_ENV, &file);
        assert!(
            ensure_runtime_dir().is_err(),
            "a file at the runtime-dir path must be refused"
        );

        env.unset(RUNTIME_DIR_ENV);
    }

    /// Only a single-label name's upstream SERVFAIL becomes NXDOMAIN; a dotted
    /// name, another rcode, a query (QR=0) or a short packet stay as they are.
    #[test]
    fn only_a_bare_names_upstream_servfail_reads_as_no_such_name() {
        let reply = |rcode: u8| vec![0x12, 0x34, 0x81, 0x80 | rcode];
        assert!(bare_name_upstream_servfail("naoexiste", &reply(2)));
        assert!(bare_name_upstream_servfail("naoexiste.", &reply(2)));
        assert!(!bare_name_upstream_servfail(
            "naoexiste.example.com",
            &reply(2)
        ));
        assert!(!bare_name_upstream_servfail("naoexiste", &reply(3)));
        assert!(!bare_name_upstream_servfail("naoexiste", &reply(0)));
        assert!(!bare_name_upstream_servfail("naoexiste", &reply(5)));
        assert!(!bare_name_upstream_servfail(
            "naoexiste",
            &[0x12, 0x34, 0x01, 0x02]
        ));
        assert!(!bare_name_upstream_servfail(
            "naoexiste",
            &[0x12, 0x34, 0x81]
        ));
        assert!(!bare_name_upstream_servfail("", &reply(2)));
        assert!(!bare_name_upstream_servfail(".", &reply(2)));
    }

    /// A rename inside the age window must not be served from the index built
    /// before it. Only the generation separates those two cases, so it is the
    /// one this pins; the age limit keeps working as before.
    #[test]
    fn the_dns_index_is_stale_once_the_containers_directory_changes() {
        use std::time::{Duration, SystemTime};
        let max = Duration::from_secs(2);
        let young = Duration::from_millis(100);
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let t1 = t0 + Duration::from_nanos(1);
        assert!(dns_index_fresh(young, max, Some(t0), Some(t0)));
        assert!(
            !dns_index_fresh(young, max, Some(t0), Some(t1)),
            "a container written after the build (a rename) makes the index stale"
        );
        assert!(!dns_index_fresh(
            Duration::from_secs(3),
            max,
            Some(t0),
            Some(t0)
        ));
        // The directory appearing (first container on a fresh root) is a change.
        assert!(!dns_index_fresh(young, max, None, Some(t0)));
        // No directory before or now: only the age decides.
        assert!(dns_index_fresh(young, max, None, None));
    }

    /// BUG FIXED: DNS resolution used to do a full directory scan + JSON parse
    /// PER QUERY. These lock in the pieces extracted so that scan can be done
    /// once per refresh interval (`build_dns_index`) instead of once per query
    /// (`dns_resolve`/`dns_index`) — see the `DNS_INDEX_TTL` doc comment.
    #[test]
    fn dns_index_keys_separam_namespace_e_vms_de_containers() {
        // Bare vs namespaced keys never collide with each other or with the VM
        // namespace — a container and a VM sharing a name must not cross-resolve.
        assert_eq!(dns_index_ns_key("db", "prod"), "db@prod");
        // Case-insensitive on the namespace, matching the original `cns != want`
        // comparison being done on values already read verbatim from JSON.
        assert_eq!(dns_index_ns_key("db", "PROD"), "db@prod");
        assert_eq!(dns_index_vm_key("db"), "vm:db");
        // A VM key can never collide with a bare container key (distinct prefix).
        assert_ne!(dns_index_vm_key("db"), "db");
        // ADR-0086 D7: the per-namespace VM key is `vm:`-prefixed, so a VM
        // `db@prod` and a container `db@prod` occupy DISTINCT `by_key` entries —
        // they no longer share one and first-win over each other.
        assert_eq!(dns_index_vm_ns_key("db", "prod"), "vm:db@prod");
        assert_eq!(dns_index_vm_ns_key("db", "PROD"), "vm:db@prod");
        assert_ne!(
            dns_index_vm_ns_key("db", "prod"),
            dns_index_ns_key("db", "prod")
        );
    }

    #[test]
    fn parse_neigh_table_extracts_only_lines_with_ipv4() {
        let raw = "10.200.254.11 dev delonix0 lladdr 52:54:00:aa:bb:cc REACHABLE\n\
                    fe80::1 dev delonix0 lladdr 52:54:00:aa:bb:cc STALE\n\
                    10.200.254.12 dev delonix0 lladdr 52:54:00:dd:ee:ff STALE\n";
        let table = parse_neigh_table(raw);
        // The IPv6 line is dropped (its 1st whitespace token has no '.').
        assert_eq!(table.len(), 2);
        assert_eq!(
            neigh_table_lookup(&table, "52:54:00:AA:BB:CC").as_deref(),
            Some("10.200.254.11")
        );
        assert_eq!(
            neigh_table_lookup(&table, "52:54:00:dd:ee:ff").as_deref(),
            Some("10.200.254.12")
        );
        assert_eq!(neigh_table_lookup(&table, "52:54:00:00:00:00"), None);
    }

    #[test]
    fn stale_holder_message_states_the_pid_the_socket_and_how_to_recover() {
        let sock = PathBuf::from("/tmp/delonix-net-1000/control.sock");
        let msg = stale_holder_message(17552, &sock, None);
        // The three things the operator needs and the bare `ENOENT` never gave:
        // WHICH holder, WHICH path is missing, and the exact recovery.
        assert!(msg.contains("17552"), "{msg}");
        assert!(msg.contains("/tmp/delonix-net-1000/control.sock"), "{msg}");
        assert!(msg.contains("net netns down"), "{msg}");
        assert!(msg.contains("container restart"), "{msg}");
        // Without the legacy socket on disk the cause stays a hypothesis — it must
        // not claim the pre-v0.34.2 path as fact.
        assert!(!msg.contains("v0.34.2"), "{msg}");
    }

    #[test]
    fn stale_holder_message_names_the_legacy_socket_when_it_exists() {
        let sock = PathBuf::from("/tmp/delonix-net-1000/control.sock");
        let legacy = PathBuf::from("/home/w/.local/share/delonix/ingress/control.sock");
        let msg = stale_holder_message(17552, &sock, Some(&legacy));
        // The legacy socket being present IS the proof of an in-place upgrade —
        // the message says so, and names both paths.
        assert!(
            msg.contains("/home/w/.local/share/delonix/ingress/control.sock"),
            "{msg}"
        );
        assert!(msg.contains("v0.34.2"), "{msg}");
        assert!(msg.contains("older delonix build"), "{msg}");
        assert!(msg.contains("net netns down"), "{msg}");
    }

    // ---- VMs inside namespace isolation -------------------------------------

    /// The whole VM half of namespace isolation rests on ONE claim: the host can
    /// know a VM's address before the guest boots, because the holder's DHCP is
    /// deterministic from the MAC. If that stops holding, VMs get firewalled at
    /// an address nobody uses — and, worse, report as isolated.
    #[test]
    fn dhcp_lease_ip_is_deterministic_and_falls_in_the_pool() {
        let a = dhcp_lease_ip("10.200", "52:54:00:ab:cd:ef").unwrap();
        assert_eq!(a, dhcp_lease_ip("10.200", "52:54:00:ab:cd:ef").unwrap());
        assert_ne!(a, dhcp_lease_ip("10.200", "52:54:00:ab:cd:ee").unwrap());
        // Different network, same MAC → same host byte on the network's own /16.
        assert_eq!(
            a.rsplit('.').next(),
            dhcp_lease_ip("10.240", "52:54:00:ab:cd:ef")
                .unwrap()
                .rsplit('.')
                .next()
        );
        // The documented pool is `<prefix>.254.10-.254.249` — a lease outside it
        // would collide with the IPAM range the containers draw from.
        for i in 0..300u32 {
            let ip = dhcp_lease_ip("10.200", &format!("52:54:00:00:00:{i:02x}")).unwrap();
            let o: Vec<&str> = ip.split('.').collect();
            assert_eq!(&o[..3], &["10", "200", "254"], "{ip}");
            let host: u16 = o[3].parse().unwrap();
            assert!((10..=249).contains(&host), "{ip} out of pool");
        }
    }

    #[test]
    fn dhcp_lease_ip_refuses_an_invalid_prefix() {
        assert!(dhcp_lease_ip("10", "52:54:00:ab:cd:ef").is_none());
        assert!(dhcp_lease_ip("10.200.0", "52:54:00:ab:cd:ef").is_none());
        assert!(dhcp_lease_ip("", "52:54:00:ab:cd:ef").is_none());
    }

    /// The JSON `nft -j list set` really prints (nft 1.0.9, captured
    /// 2026-10-02): a plain set lists names, a concatenation `concat` pairs, and
    /// an interval set the prefix as an object.
    const SPOOF_PORTS_JSON: &str = r#"{"nftables": [{"metainfo": {"version": "1.0.9", "release_name": "Old Doc Yak #3", "json_schema_version": 1}}, {"set": {"family": "bridge", "name": "ports", "table": "dlxspoof", "type": "ifname", "handle": 1, "elem": ["vh1", "vh2"]}}]}"#;
    const SPOOF_SRC_JSON: &str = r#"{"nftables": [{"metainfo": {"version": "1.0.9", "release_name": "Old Doc Yak #3", "json_schema_version": 1}}, {"set": {"family": "bridge", "name": "src", "table": "dlxspoof", "type": ["ifname", "ipv4_addr"], "handle": 3, "elem": [{"concat": ["vh1", "10.200.0.7"]}, {"concat": ["vh2", "10.200.0.8"]}]}}]}"#;
    const SPOOF_PFX_JSON: &str = r#"{"nftables": [{"metainfo": {"version": "1.0.9", "release_name": "Old Doc Yak #3", "json_schema_version": 1}}, {"set": {"family": "bridge", "name": "srcpfx", "table": "dlxspoof", "type": ["ifname", "ipv4_addr"], "handle": 4, "flags": ["interval"], "elem": [{"concat": ["vh1", {"prefix": {"addr": "10.244.1.0", "len": 24}}]}, {"concat": ["vh2", {"prefix": {"addr": "10.244.2.0", "len": 24}}]}]}}]}"#;
    const SPOOF_MACS_JSON: &str = r#"{"nftables": [{"metainfo": {"version": "1.0.9", "release_name": "Old Doc Yak #3", "json_schema_version": 1}}, {"set": {"family": "bridge", "name": "macs", "table": "dlxspoof", "type": ["ifname", "ether_addr"], "handle": 2, "elem": [{"concat": ["vh1", "02:42:ac:11:00:02"]}]}}]}"#;

    /// Forgetting a port must find exactly its elements in every set, in the
    /// form `nft delete element` takes, and never a neighbour's: an element
    /// left behind pins the next workload on a reused name to the previous
    /// address, and one taken from a neighbour un-pins it.
    #[test]
    fn spoof_elements_are_found_per_port_in_every_set_shape() {
        assert_eq!(
            super::spoof_elements_of(SPOOF_PORTS_JSON, "ports", "vh1"),
            vec!["\"vh1\""]
        );
        assert_eq!(
            super::spoof_elements_of(SPOOF_SRC_JSON, "src", "vh1"),
            vec!["\"vh1\" . 10.200.0.7"]
        );
        assert_eq!(
            super::spoof_elements_of(SPOOF_PFX_JSON, "srcpfx", "vh2"),
            vec!["\"vh2\" . 10.244.2.0/24"]
        );
        assert_eq!(
            super::spoof_elements_of(SPOOF_MACS_JSON, "macs", "vh1"),
            vec!["\"vh1\" . 02:42:ac:11:00:02"]
        );
        assert!(super::spoof_elements_of(SPOOF_MACS_JSON, "macs", "vh2").is_empty());
        assert!(super::spoof_elements_of("not json", "src", "vh1").is_empty());
        // A whole table is read at once: another set's elements are not this one's.
        assert!(super::spoof_elements_of(SPOOF_SRC_JSON, "src6", "vh1").is_empty());
    }

    /// From what `nft -j list sets inet dlxing` printed on a node (nft 1.1.3).
    #[test]
    fn an_address_leaves_only_the_sets_that_hold_it() {
        let listed = r#"{"nftables": [{"metainfo": {"version": "1.1.3"}},
            {"set": {"name": "dlxall", "table": "dlxing", "elem": ["10.242.56.164", "10.242.0.9"]}},
            {"set": {"name": "dlxall6", "table": "dlxing", "elem": ["fd76:e6f9:965b:1::38a4"]}},
            {"set": {"name": "dlxbr", "table": "dlxing", "elem": ["dlxn6336718d"]}},
            {"set": {"name": "dlxns933b5bde", "table": "dlxing", "elem": ["10.242.56.164"]}},
            {"set": {"name": "dlxnsother", "table": "dlxing"}},
            {"set": {"name": "dlxns6933b5bde", "table": "dlxing", "elem": ["fd76:e6f9:965b:1::38a4"]}}]}"#;
        let addrs = [
            "10.242.56.164".to_string(),
            "fd76:e6f9:965b:1:0:0:0:38a4".into(),
        ];
        let run = |all| super::leave_ns_sets_script(listed, &addrs, all);
        let line = |set: &str, a: &str| format!("delete element inet dlxing {set} {{ {a} }}\n");
        let (v4, v6) = ("10.242.56.164", "fd76:e6f9:965b:1::38a4");
        let ns = line("dlxns933b5bde", v4) + &line("dlxns6933b5bde", v6);
        assert_eq!(run(false), ns);
        assert_eq!(run(true), line("dlxall", v4) + &line("dlxall6", v6) + &ns);
        assert_eq!(super::leave_ns_sets_script("", &addrs, true), "");
    }

    /// A reused port must be re-pinned WITHOUT ever leaving `@ports` while the
    /// bridge policy is `accept`. The fix fuses the `forget` deletes and the
    /// rebind adds into one script applied in a single nft transaction; this
    /// asserts the assembly keeps the deletes before the `@ports` add (so nft
    /// never has the port absent mid-transaction) and that the MAC pins are
    /// present only when a MAC is known.
    #[test]
    fn spoof_rebind_fuses_forget_and_add_in_one_script() {
        // `forget` as it would come back for a port that WAS pinned before.
        let forget = "delete element bridge dlxspoof src { \"vh1\" . 10.0.0.9 }\n\
                      delete element bridge dlxspoof ports { \"vh1\" }\n";
        let s = super::spoof_rebind_script(
            super::SpoofFamily::Bridge,
            "vh1",
            "10.0.0.5",
            Some("02:00:00:00:00:01"),
            forget,
        );
        let first_delete = s.find("delete element").expect("a forget delete");
        let ports_add = s
            .find("add element bridge dlxspoof ports { \"vh1\" }")
            .expect("the @ports add");
        // Single script => single transaction; the delete precedes the add, so
        // the port is never missing from @ports under policy accept.
        assert!(
            first_delete < ports_add,
            "forget deletes must precede the @ports add in the fused script"
        );
        assert!(s.contains("add element bridge dlxspoof src { \"vh1\" . 10.0.0.5 }"));
        assert!(s.contains("add element bridge dlxspoof macs { \"vh1\" . 02:00:00:00:00:01 }"));
        assert!(s.contains("add element bridge dlxspoof macports { \"vh1\" }"));
        // No MAC known => no mac lines, but still a complete v4 rebind.
        let s2 =
            super::spoof_rebind_script(super::SpoofFamily::Bridge, "vh1", "10.0.0.5", None, "");
        assert!(!s2.contains("macports"));
        assert!(s2.contains("add element bridge dlxspoof ports { \"vh1\" }"));
    }

    /// The `netdev` table is the same policy: the same rules in the same order,
    /// reached from a hook on each port instead of one on the bridge.
    #[test]
    fn a_kernel_without_the_bridge_family_gets_the_same_rules() {
        use super::SpoofFamily::{Bridge, Netdev};
        let rules = |f| {
            super::spoof_table_script(f)
                .lines()
                .map(str::trim)
                .filter(|l| l.starts_with("iifname") || l.starts_with("set "))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert!(rules(Netdev).len() > 20);
        assert_eq!(rules(Netdev), rules(Bridge));
        let t = super::spoof_table_script(Netdev);
        assert!(t.starts_with("table netdev dlxspoof"), "{t}");
        assert!(!t.contains("hook"), "a hook needs a device: {t}");

        let s = super::spoof_rebind_script(Netdev, "vh1", "10.0.0.5", None, "");
        let hook = s.find("hook ingress device \"vh1\"").expect("no hook");
        // A leftover of the last port with this name goes before the new one.
        assert!(s.find("delete chain netdev dlxspoof in_vh1").unwrap() < hook);
        assert!(s.contains("add rule netdev dlxspoof in_vh1 jump pre"));
        assert!(!s.contains(" bridge "), "{s}");
        assert!(!super::port_hook_script(Netdev, "vh1", false).contains("hook ingress"));
        assert_eq!(super::port_hook_script(Bridge, "vh1", true), "");
    }

    /// The order IS the policy. The MAC checks come before the DHCP/ARP-probe
    /// exceptions (a `0.0.0.0` source must not carry a forged MAC), and every
    /// `drop` for a family comes after its `accept`s, or an authorised prefix
    /// would be dropped before it is looked up.
    #[test]
    fn the_spoof_table_checks_the_mac_first_and_drops_last() {
        let t = super::spoof_table_script(super::SpoofFamily::Bridge);
        let at = |needle: &str| {
            t.find(needle)
                .unwrap_or_else(|| panic!("missing: {needle}"))
        };
        let mac = at("ether saddr != @macs");
        let dhcp = at("ip saddr 0.0.0.0 udp dport 67 accept");
        let src = at("ip saddr @src accept");
        let pfx = at("ip saddr @srcpfx accept");
        let ip_drop = at("ether type ip counter drop");
        assert!(mac < dhcp && dhcp < src && src < pfx && pfx < ip_drop);
        assert!(at("arp saddr ip @srcpfx accept") < at("ether type arp counter drop"));
        assert!(t.contains("hook prerouting"), "{t}");
        assert!(
            t.contains("8021q"),
            "a tagged frame must not carry a spoofed source past the check"
        );
        assert!(t.starts_with(&format!("table bridge {}", super::SPOOF_TABLE)));
    }

    /// S4 — the v6 anti-spoof must pin a port's link-local as tightly as the v4 source.
    /// The dangerous shape (fixed) accepted ALL of `fe80::/10` from any pinned port, so
    /// a container could forge a neighbour's link-local for ND/ICMPv6 MITM while keeping
    /// its own (pinned) MAC. The table must now: declare a per-port `srcll6` set; accept
    /// a port's OWN link-local ND via `@srcll6` (still barring `nd-router-advert`); and
    /// DROP any other `fe80::` from a MAC-pinned port BEFORE the (legacy) open fe80 rule
    /// could accept it — so the open rule only ever serves ports with no known MAC.
    #[test]
    fn the_v6_antispoof_pins_link_local_per_port() {
        let t = super::spoof_table_script(super::SpoofFamily::Bridge);
        let at = |needle: &str| {
            t.find(needle)
                .unwrap_or_else(|| panic!("missing: {needle}"))
        };
        // A dedicated per-port link-local set exists (the v6 twin of `@src`).
        assert!(t.contains("set srcll6 { type ifname . ipv6_addr; }"), "{t}");
        // Own link-local ND is accepted only through that set, RA still barred.
        let own_ll =
            at("iifname @ports ether type ip6 iifname . ip6 saddr @srcll6 icmpv6 type != nd-router-advert accept");
        // A MAC-pinned port's any-other link-local is dropped...
        let macport_drop = at("iifname @macports ether type ip6 ip6 saddr fe80::/10 counter drop");
        // ...and that drop sits BEFORE the open fe80 ND accept, which therefore only
        // reaches ports that are NOT MAC-pinned (legacy `spoofbind … -`).
        let open_ll =
            at("iifname @ports ether type ip6 ip6 saddr fe80::/10 icmpv6 type != nd-router-advert accept");
        assert!(
            own_ll < macport_drop && macport_drop < open_ll,
            "own-LL accept must precede the MAC-pinned drop, which must precede the \
             legacy open-LL accept, or the hole stays open: {t}"
        );
        // The blanket `fe80::/10 ... accept` that was keyed on @ports (every pinned
        // port) must no longer be the FIRST fe80 rule — i.e. a MAC-pinned port can
        // never reach an unrestricted accept.
        assert!(macport_drop < open_ll, "{t}");
    }

    /// Same address, same MAC, whichever container holds it — and a unicast,
    /// locally administered one, or no switch would forward to it.
    #[test]
    fn a_containers_mac_follows_its_address() {
        let mac = super::mac_of_ip("10.202.19.14").unwrap();
        assert_eq!(mac, "02:42:0a:ca:13:0e");
        assert_ne!(super::mac_of_ip("10.202.19.15").unwrap(), mac);
        assert!(super::control_mac_ok(&mac));
        assert_eq!(u8::from_str_radix(&mac[..2], 16).unwrap() & 0b11, 0b10);
        assert_eq!(super::mac_of_ip("not an address"), None);
    }

    /// S4 — the modified-EUI-64 derivation that anchors `@srcll6` to a port's MAC.
    /// RFC 4291 §2.5.1: flip the U/L bit of the first octet, insert `ff:fe`, prefix
    /// `fe80::`, and emit nft's canonical (leading-zeros-stripped) form.
    #[test]
    fn link_local_is_derived_from_the_mac() {
        // 52 ^ 02 = 50; insert ff:fe; group into hextets with zeros stripped.
        assert_eq!(
            super::link_local_of_mac("52:54:00:aa:bb:cc").as_deref(),
            Some("fe80::5054:ff:feaa:bbcc")
        );
        // A MAC with the U/L bit already set flips back to 0 (00 -> 02).
        assert_eq!(
            super::link_local_of_mac("02:00:00:00:00:01").as_deref(),
            Some("fe80::ff:fe00:1")
        );
        // Not a strict `aa:bb:cc:dd:ee:ff` -> no derivation (fail-closed, no element).
        assert!(super::link_local_of_mac("-").is_none());
        assert!(super::link_local_of_mac("52:54:00:aa:bb").is_none());
    }

    #[test]
    fn spoof_control_lines_are_validated() {
        let ok = |l: &str| {
            super::validate_control_tokens(&l.split_whitespace().collect::<Vec<_>>()).is_ok()
        };
        assert!(ok("spoofbind vt01 10.200.254.42 52:54:00:0a:ac:c5"));
        assert!(ok("spoofbind vt01 10.200.254.42 -"));
        assert!(!ok("spoofbind vt01 10.200.254 -"));
        assert!(!ok("spoofbind vt01 10.200.254.42 52:54:00:0a:ac"));
        assert!(ok("spoofallow node1 10.244.1.0/24"));
        assert!(ok("spoofallow node1 10.244.1.0/24,192.168.50.0/24"));
        assert!(ok("spoofallow node1 -"));
        assert!(!ok("spoofallow node1 10.244.1.0"));
        assert!(!ok("spoofallow node1 10.244.1.0/24,;rm"));
        assert!(super::control_mac_ok("aa:BB:cc:00:11:22"));
        assert!(!super::control_mac_ok("aa:bb:cc:00:11"));
        // ADR-0121 D2: the authorised prefixes of a VM TAP. Its own verb, because
        // `spoofallow` maps its argument through `vh_name` and so can only ever
        // name a container's port; this one names the tap and nothing else.
        assert!(ok("spoofallowtap vt0a1b2c3d 10.10.0.0/16"));
        assert!(ok("spoofallowtap vt0a1b2c3d 10.10.0.0/16,192.168.7.0/24"));
        assert!(ok("spoofallowtap vt0a1b2c3d -"));
        assert!(!ok("spoofallowtap vt0a1b2c3d 10.10.0.0"));
        assert!(!ok("spoofallowtap vt0a1b2c3d 10.10.0.0/16,;rm"));
        // Not a VM tap: a container's port, a short name, an upper-case hash.
        assert!(!ok("spoofallowtap vh0a1b2c3d 10.10.0.0/16"));
        assert!(!ok("spoofallowtap vt0a1b2c 10.10.0.0/16"));
        assert!(!ok("spoofallowtap vt0A1B2C3D 10.10.0.0/16"));
    }

    /// ADR-0121 D1: a VM that opted out of the MAC pin is bound with `-`, which
    /// leaves its tap in `@ports` (the IPv4, ARP and IPv6 source pins still
    /// apply) and out of `@macports`. A VM that did not opt out keeps its MAC
    /// pinned, lower-cased, exactly as before.
    #[test]
    fn spoofbind_line_pins_the_mac_unless_the_vm_opted_out() {
        assert_eq!(
            super::spoofbind_line("vt01", "10.200.254.42", "52:54:00:0A:AC:C5", true),
            "spoofbind vt01 10.200.254.42 52:54:00:0a:ac:c5"
        );
        assert_eq!(
            super::spoofbind_line("vt01", "10.200.254.42", "52:54:00:0A:AC:C5", false),
            "spoofbind vt01 10.200.254.42 -"
        );
        // A malformed MAC was already sent as `-`; that is unchanged.
        assert_eq!(
            super::spoofbind_line("vt01", "10.200.254.42", "nope", true),
            "spoofbind vt01 10.200.254.42 -"
        );
    }

    /// ADR-0121 D2: the line that replaces a VM tap's authorised prefixes.
    /// Empty means none, spelled `-`, as `spoofallow` does.
    #[test]
    fn spoofallowtap_line_names_the_tap_and_its_prefixes() {
        assert_eq!(
            super::spoofallowtap_line("vt0a1b2c3d", &["10.10.0.0/16".into()]),
            "spoofallowtap vt0a1b2c3d 10.10.0.0/16"
        );
        assert_eq!(
            super::spoofallowtap_line(
                "vt0a1b2c3d",
                &["10.10.0.0/16".into(), "192.168.7.0/24".into()]
            ),
            "spoofallowtap vt0a1b2c3d 10.10.0.0/16,192.168.7.0/24"
        );
        assert_eq!(
            super::spoofallowtap_line("vt0a1b2c3d", &[]),
            "spoofallowtap vt0a1b2c3d -"
        );
    }

    /// H9: a `default` VM with a lease registers its address too — in `@dlxall`
    /// and in the `default` set a `default` container joins — or the
    /// cross-namespace drop never sees it. Only a VM with no derivable lease
    /// keeps the short form.
    #[test]
    fn vmtap_line_registers_every_leased_vm_default_included() {
        assert_eq!(
            vmtap_line(
                "vt01",
                "delonix0",
                "10.200.0.1",
                Some("10.200.254.42"),
                "default"
            ),
            "vmtap vt01 delonix0 10.200.0.1 10.200.254.42 default"
        );
        // No derivable lease → nothing to register, so the short form again
        // rather than a line with a hole in it.
        assert_eq!(
            vmtap_line("vt01", "delonix0", "10.200.0.1", None, "teamA"),
            "vmtap vt01 delonix0 10.200.0.1"
        );
        assert_eq!(
            vmtap_line(
                "vt01",
                "delonix0",
                "10.200.0.1",
                Some("10.200.254.42"),
                "teamA"
            ),
            "vmtap vt01 delonix0 10.200.0.1 10.200.254.42 teamA"
        );
    }

    /// A DHCP lease has to be recognized as an SDN address, or `ns_set_join`
    /// silently drops it and the VM never joins a namespace set. The pool sits at
    /// `.254.x`, well away from the container IPAM range, so this is not obvious.
    #[test]
    fn a_vm_lease_counts_as_an_sdn_ip() {
        assert!(is_ingress_ip(
            &dhcp_lease_ip("10.200", "52:54:00:ab:cd:ef").unwrap()
        ));
        assert!(is_ingress_ip(
            &dhcp_lease_ip("10.240", "52:54:00:11:22:33").unwrap()
        ));
    }

    /// Two `DELONIX_ROOT` under the same uid: the pidfile is per-ROOT, the socket is
    /// per-USER, and before this fix the second deleted the first's infra.
    ///
    /// The message is the whole value of the branch — the branch itself is not exercised without two
    /// live holders —, so it is what carries the test: it has to name BOTH
    /// paths (otherwise the reader does not know which of the roots is the owner) and it has to
    /// offer the two real exits, use that root or stop it on purpose.
    #[test]
    fn the_foreign_root_message_names_both_paths_and_both_exits() {
        let m = super::foreign_holder_message(
            std::path::Path::new("/tmp/delonix-net-1000/control.sock"),
            std::path::Path::new("/home/w/cri/state/ingress"),
        );
        assert!(m.contains("/tmp/delonix-net-1000/control.sock"));
        assert!(m.contains("/home/w/cri/state/ingress"));
        assert!(m.contains("DELONIX_ROOT"));
        assert!(m.contains("delonix net netns down"));
        // Never suggest the rebuild: that is what destroys someone else's infra.
        assert!(!m.contains("rebuild it"));
    }

    /// ACH-015, the diagnosis half. The message must never again ASSERT a cause
    /// nobody measured.
    ///
    /// The old wording opened with "another delonix state root on this user
    /// already owns the network infra" and went on with "there is no pidfile
    /// under <root>/ingress". Measured 2026-09-09 in the state that produced it:
    /// the root was the SAME one, `holder.pid` was on disk with its old number,
    /// and the socket's owner was this very root's control plane. Two claims,
    /// both false, and they are what sent the operator to the two wrong exits.
    #[test]
    fn the_message_asserts_no_cause_it_did_not_measure() {
        let m = super::foreign_holder_message(
            std::path::Path::new("/tmp/delonix-net-1000/control.sock"),
            std::path::Path::new("/home/w/cri/state/ingress"),
        );
        assert!(
            !m.contains("another delonix state root on this user already owns"),
            "claims an owner it never checked: {m}"
        );
        assert!(
            !m.contains("there is no pidfile under"),
            "claims a file is absent when it may well be there: {m}"
        );
        // What was actually proven, and only this: a listener exists, and this
        // root cannot produce a control plane of its own to account for it.
        assert!(m.contains("live listener"));
        assert!(m.contains("prove"));
    }
}

/// PID identity before killing it — the guard a stale pidfile lacks.
#[cfg(test)]
mod tests_pidfile_identity {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn recognises_our_three_processes() {
        assert!(argv_matches(
            PidKind::Pin,
            &argv(&["/usr/local/bin/delonix", "netns", "pin"])
        ));
        assert!(argv_matches(
            PidKind::Control,
            &argv(&["/usr/local/bin/delonix", "netns", "control"])
        ));
        assert!(argv_matches(
            PidKind::Slirp,
            &argv(&["slirp4netns", "--configure", "1234", "tap0"])
        ));
    }

    /// The finding: stale pidfile + recycled PID = SIGTERM on someone else's process.
    #[test]
    fn a_recycled_pid_is_not_ours() {
        let foreign = argv(&["/usr/lib/firefox/firefox", "-contentproc"]);
        assert!(!argv_matches(PidKind::Pin, &foreign));
        assert!(!argv_matches(PidKind::Control, &foreign));
        assert!(!argv_matches(PidKind::Slirp, &foreign));
    }

    /// The RECOVERY path has to keep working: the live process
    /// in an in-place upgrade is from a pre-split binary and is called `holder`.
    #[test]
    fn the_pre_split_holder_is_still_killed() {
        assert!(argv_matches(
            PidKind::Pin,
            &argv(&["/usr/local/bin/delonix", "netns", "holder"])
        ));
    }

    /// The roles are not confused with one another — killing the pin thinking it is control
    /// brings down the netns of every workload on the node.
    #[test]
    fn the_roles_do_not_get_swapped() {
        let pin = argv(&["delonix", "netns", "pin"]);
        assert!(!argv_matches(PidKind::Control, &pin));
        assert!(!argv_matches(PidKind::Slirp, &pin));
        let control = argv(&["delonix", "netns", "control"]);
        assert!(!argv_matches(PidKind::Pin, &control));
    }

    /// `slirp4netns` only in argv[0]: the target's pid goes at the tail of the argv, so an
    /// arbitrary process cannot pass itself off as one by what it drags behind it.
    #[test]
    fn slirp_counts_only_in_argv0() {
        assert!(!argv_matches(
            PidKind::Slirp,
            &argv(&["/bin/sh", "-c", "pkill slirp4netns"])
        ));
        assert!(!argv_matches(PidKind::Slirp, &[]));
    }
}

/// The READ side of the same question: a pidfile is only an identity once the
/// live process behind the number has been asked who it is. This module is what
/// fails if `read_pid_verified` is ever weakened back to `pid_alive`.
#[cfg(test)]
mod tests_pidfile_read_identity {
    use super::*;

    /// A pidfile in a temp dir of its own, removed when the guard drops.
    fn tmp_pidfile(body: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("pidfile");
        std::fs::write(&p, body).unwrap();
        (dir, p)
    }

    #[test]
    fn no_pidfile_is_none() {
        let missing = std::env::temp_dir().join(format!("dlx-absent-{}", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        assert_eq!(read_pid_verified(PidKind::Pin, &missing), None);
    }

    #[test]
    fn a_number_nothing_is_using_is_none() {
        // `i32::MAX` is above every kernel's `pid_max`, so it is never assigned.
        let (_dir, f) = tmp_pidfile(&i32::MAX.to_string());
        assert_eq!(read_pid_verified(PidKind::Pin, &f), None);
    }

    /// THE finding, as a test: the pid is alive, and it is not ours.
    ///
    /// This test process is very much running, so `pid_alive` says `true` and the
    /// old `read_pid(..).filter(pid_alive)` would have handed this number to
    /// `nsenter -t <pid> -U -m -n`. The argv is a cargo test binary, not
    /// `delonix netns pin`, so the identity check refuses it.
    ///
    /// The mirror image of the recycled-pid case on the kill side, which has had
    /// its own test since the guard was written there. Both halves have one now.
    #[test]
    fn a_live_pid_that_is_not_ours_is_none() {
        let mine = std::process::id() as i32;
        assert!(pid_alive(mine), "the test process must be alive");
        let (_dir, f) = tmp_pidfile(&mine.to_string());
        assert_eq!(read_pid_verified(PidKind::Pin, &f), None);
        assert_eq!(read_pid_verified(PidKind::Control, &f), None);
        assert_eq!(read_pid_verified(PidKind::Slirp, &f), None);
    }

    /// Garbage in the pidfile is not a pid — and must not become one.
    #[test]
    fn a_pidfile_that_is_not_a_number_is_none() {
        for body in ["", "   ", "-1", "0", "not-a-pid", "1 2 3"] {
            let (_dir, f) = tmp_pidfile(body);
            assert_eq!(
                read_pid_verified(PidKind::Pin, &f),
                None,
                "pidfile body {body:?} must not resolve"
            );
        }
    }

    // The POSITIVE path — a live process whose argv really is `delonix netns pin`
    // — is not asserted here on purpose: `/proc/<pid>/cmdline` cannot be faked,
    // so proving it would mean spawning the real holder, which needs the
    // namespaces this suite must not touch. `argv_matches` owns that half in
    // `tests_identidade_do_pidfile`, and `read_pid_verified` is the composition
    // of the two halves each of which is covered.
}

/// ACH-015: the proof that a live control plane belongs to THIS root.
///
/// It is what authorises `adopt_pin` to enter another process's namespaces, so
/// it is where the bar has to be high. The argv alone will not do — EVERY root
/// on this uid runs a control plane with the SAME `delonix netns control` — and
/// that is exactly why the decision looks at the environment, which
/// `start_control` pins explicitly on every child.
#[cfg(test)]
mod tests_control_ownership_proof {
    use super::{env_names_this_root, env_value};
    use std::path::Path;

    /// A real `/proc/<pid>/environ`: NUL-separated entries, no guaranteed order,
    /// with a trailing NUL.
    fn environ(pairs: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for p in pairs {
            v.extend_from_slice(p.as_bytes());
            v.push(0);
        }
        v
    }

    #[test]
    fn reads_the_variable_whatever_its_position() {
        let raw = environ(&["LANG=C", "DELONIX_ROOT=/a/b", "PATH=/usr/bin"]);
        assert_eq!(env_value(&raw, "DELONIX_ROOT").as_deref(), Some("/a/b"));
        assert_eq!(env_value(&raw, "PATH").as_deref(), Some("/usr/bin"));
        assert_eq!(env_value(&raw, "ABSENT"), None);
    }

    /// A prefix is not a name. Without this, `DELONIX_ROOT_BACKUP=/x` would
    /// answer for `DELONIX_ROOT` and the ownership proof would accept the wrong
    /// value.
    #[test]
    fn does_not_confuse_a_variable_with_the_prefix_of_another() {
        let raw = environ(&["DELONIX_ROOTX=/wrong", "DELONIX_ROOT_BACKUP=/also"]);
        assert_eq!(env_value(&raw, "DELONIX_ROOT"), None);
    }

    /// An empty variable is a value, not an absence — and must not match a root
    /// whose path happens to be empty by accident of construction.
    #[test]
    fn an_empty_variable_is_a_value() {
        let raw = environ(&["DELONIX_ROOT="]);
        assert_eq!(env_value(&raw, "DELONIX_ROOT").as_deref(), Some(""));
    }

    #[test]
    fn both_variables_matching_prove_the_owner() {
        let raw = environ(&[
            "DELONIX_ROOT=/tmp/dlx/root",
            "DELONIX_NET_RUNTIME_DIR=/tmp/dlx/run",
            "DELONIX_INTERNAL=1",
        ]);
        assert!(env_names_this_root(
            &raw,
            Path::new("/tmp/dlx/root"),
            Path::new("/tmp/dlx/run")
        ));
    }

    /// The case that costs the most, and so gets the most explicit test: a
    /// SECOND root on the same uid. The argv is identical, the socket answers,
    /// and only the environment tells them apart. If this assertion falls,
    /// `adopt_pin` can re-pin another infra's namespaces — which is precisely
    /// the cross-root accident the guard in `ensure_up_locked` exists to prevent.
    #[test]
    fn another_roots_control_does_not_pass_as_ours() {
        let foreign = environ(&[
            "DELONIX_ROOT=/home/w/cri/state",
            "DELONIX_NET_RUNTIME_DIR=/tmp/delonix-net-1000-cri",
        ]);
        assert!(!env_names_this_root(
            &foreign,
            Path::new("/tmp/dlx/root"),
            Path::new("/tmp/dlx/run")
        ));
    }

    /// BOTH variables, not one. The root and the runtime dir are independent
    /// (`root_suffix` ties them, but each is overridable by its own env var),
    /// and accepting half a proof is accepting an infra whose sockets are
    /// somebody else's.
    #[test]
    fn half_a_proof_is_not_a_proof() {
        let root_only = environ(&[
            "DELONIX_ROOT=/tmp/dlx/root",
            "DELONIX_NET_RUNTIME_DIR=/tmp/other/run",
        ]);
        assert!(!env_names_this_root(
            &root_only,
            Path::new("/tmp/dlx/root"),
            Path::new("/tmp/dlx/run")
        ));
        let runtime_only = environ(&[
            "DELONIX_ROOT=/tmp/other/root",
            "DELONIX_NET_RUNTIME_DIR=/tmp/dlx/run",
        ]);
        assert!(!env_names_this_root(
            &runtime_only,
            Path::new("/tmp/dlx/root"),
            Path::new("/tmp/dlx/run")
        ));
    }

    /// A process carrying neither — an older binary, or something not ours at
    /// all — proves nothing. Fails CLOSED: no proof, no adoption.
    #[test]
    fn an_environment_without_the_variables_fails_closed() {
        let raw = environ(&["LANG=C", "PATH=/usr/bin"]);
        assert!(!env_names_this_root(
            &raw,
            Path::new("/tmp/dlx/root"),
            Path::new("/tmp/dlx/run")
        ));
        assert!(!env_names_this_root(
            &[],
            Path::new("/tmp/dlx/root"),
            Path::new("/tmp/dlx/run")
        ));
    }
}

/// ACH-016: the same proof, for the two pidfiles that were still read on the
/// argv alone — the PIN and the SLIRP.
///
/// **Reproduced on 2026-09-09**, two isolated roots (`DELONIX_ROOT` +
/// `DELONIX_NET_RUNTIME_DIR`) on one uid, with the pin of root B written into
/// root A's `holder.pid` — the state a pid wrap-around leaves behind. Both
/// halves fired:
///
/// * READ — `delonix net netns up` from A returned `rc=0` and started A's
///   control plane inside B's namespaces (`net:[4026536584]`, B's pin's own net
///   inode). A's control socket was then served from another root's netns.
/// * KILL — `delonix net netns down` from A SIGTERMed B's pin; B's node was left
///   `ingress DOWN — pin —`. The same run did it to B's slirp, and B's uplink
///   went with it.
///
/// The argv could not have stopped either, and that is the point: five delonix
/// pins were alive on this host at the time, from five different roots, every
/// one of them spelled `… delonix netns pin`.
///
/// The pin and the slirp are proven by DIFFERENT tokens because they carry
/// different things — measured on the same host: the production pin (16634)
/// carries `DELONIX_ROOT` and `DELONIX_NET_RUNTIME_DIR` although nobody exported
/// them, and the production slirp (16689) carries no `DELONIX_*` at all. See
/// [`proc_is_ours`].
#[cfg(test)]
mod tests_pin_ownership_proof {
    use super::{env_proves_this_root, is_pre_split_holder, slirp_argv_is_our_ingress};
    use std::path::Path;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn environ(pairs: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for p in pairs {
            v.extend_from_slice(p.as_bytes());
            v.push(0);
        }
        v
    }

    /// The two roots of the reproduction, with their real paths.
    const OURS: &str = "/tmp/dx16/a";
    const OURS_RUN: &str = "/tmp/dx16/ra";

    /// THE finding. Same binary, same argv, another `DELONIX_ROOT`.
    #[test]
    fn another_roots_pin_does_not_pass_as_ours() {
        let pin = argv(&["/tmp/tgt/debug/delonix", "netns", "pin"]);
        let theirs = environ(&[
            "DELONIX_INTERNAL=1",
            "DELONIX_ROOT=/tmp/dx16/b",
            "DELONIX_NET_RUNTIME_DIR=/tmp/dx16/rb",
        ]);
        assert!(
            !env_proves_this_root(&pin, &theirs, Path::new(OURS), Path::new(OURS_RUN)),
            "root B's pin must not pass as ours — this is what entered B's namespaces"
        );
        let ours = environ(&[
            "DELONIX_INTERNAL=1",
            "DELONIX_ROOT=/tmp/dx16/a",
            "DELONIX_NET_RUNTIME_DIR=/tmp/dx16/ra",
        ]);
        assert!(
            env_proves_this_root(&pin, &ours, Path::new(OURS), Path::new(OURS_RUN)),
            "and ours stays recognized — otherwise the fix takes the node down"
        );
    }

    /// The in-place-upgrade RECOVERY must not become a silent no-op.
    ///
    /// A `netns holder` from a binary older than v0.34.2 (2026-07-27) carries no
    /// `DELONIX_NET_RUNTIME_DIR` — the variable did not exist yet — and it is
    /// exactly the process `stale_holder_message` tells the operator to remove
    /// with `net netns down`. Demanding that variable of it would be a refusal
    /// to kill it that says nothing.
    #[test]
    fn a_pre_split_holder_without_the_runtime_dir_is_still_ours() {
        let holder = argv(&["/usr/local/bin/delonix", "netns", "holder"]);
        assert!(is_pre_split_holder(&holder));
        let old = environ(&["DELONIX_INTERNAL=1", "DELONIX_ROOT=/tmp/dx16/a"]);
        assert!(env_proves_this_root(
            &holder,
            &old,
            Path::new(OURS),
            Path::new(OURS_RUN)
        ));
    }

    /// And the allowance opens no door: it still takes OUR root.
    #[test]
    fn another_roots_pre_split_holder_is_not_ours() {
        let holder = argv(&["/usr/local/bin/delonix", "netns", "holder"]);
        let theirs = environ(&["DELONIX_ROOT=/tmp/dx16/b"]);
        assert!(!env_proves_this_root(
            &holder,
            &theirs,
            Path::new(OURS),
            Path::new(OURS_RUN)
        ));
        // Nor with no root at all: silence is not proof.
        assert!(!env_proves_this_root(
            &holder,
            &environ(&["LANG=C"]),
            Path::new(OURS),
            Path::new(OURS_RUN)
        ));
    }

    /// The allowance is for the PRE-SPLIT spelling only. A `netns pin` comes
    /// from a binary that pins both variables — the spelling is from 2026-08-05,
    /// the variable from 2026-07-27 — so one of them missing there does not mean
    /// an old build, it means a process whose owner we do not know.
    #[test]
    fn the_allowance_does_not_extend_to_a_modern_pin() {
        let pin = argv(&["/usr/local/bin/delonix", "netns", "pin"]);
        let half = environ(&["DELONIX_ROOT=/tmp/dx16/a"]);
        assert!(!env_proves_this_root(
            &pin,
            &half,
            Path::new(OURS),
            Path::new(OURS_RUN)
        ));
    }

    /// A DIFFERENT runtime dir contradicts even in the pre-split spelling: there
    /// the variable IS present, and what it says is that the process is from
    /// somewhere else.
    #[test]
    fn a_different_runtime_dir_contradicts_even_in_the_pre_split_shape() {
        let holder = argv(&["/usr/local/bin/delonix", "netns", "holder"]);
        let raw = environ(&[
            "DELONIX_ROOT=/tmp/dx16/a",
            "DELONIX_NET_RUNTIME_DIR=/tmp/dx16/rb",
        ]);
        assert!(!env_proves_this_root(
            &holder,
            &raw,
            Path::new(OURS),
            Path::new(OURS_RUN)
        ));
    }

    // ---- the slirp: the token is the `--api-socket`, not the environment ----

    fn slirp(sock: Option<&str>, target: i32) -> Vec<String> {
        let mut v = argv(&["slirp4netns", "--configure", "--mtu=65520"]);
        if let Some(s) = sock {
            v.push(format!("--api-socket={s}"));
        }
        v.push(target.to_string());
        v.push("tap0".into());
        v
    }

    #[test]
    fn our_own_ingress_slirp_is_ours() {
        let ours = Path::new("/tmp/dx16/ra/slirp.sock");
        let legacy = Path::new("/tmp/dx16/a/ingress/slirp.sock");
        assert!(slirp_argv_is_our_ingress(
            7,
            &slirp(Some("/tmp/dx16/ra/slirp.sock"), 4242),
            ours,
            legacy
        ));
        // And one from a pre-v0.34.2 build, which is what
        // `stale_holder_message` promises to bring down "whatever build started
        // them".
        assert!(slirp_argv_is_our_ingress(
            7,
            &slirp(Some("/tmp/dx16/a/ingress/slirp.sock"), 4242),
            ours,
            legacy
        ));
    }

    /// The slirp side of the finding: `net netns down` from root A killed root
    /// B's slirp, and B's node lost its uplink. The argv shape is the same; only
    /// the socket path separates the two.
    #[test]
    fn another_roots_ingress_slirp_is_not_ours() {
        assert!(!slirp_argv_is_our_ingress(
            7,
            &slirp(Some("/tmp/dx16/rb/slirp.sock"), 4242),
            Path::new("/tmp/dx16/ra/slirp.sock"),
            Path::new("/tmp/dx16/a/ingress/slirp.sock")
        ));
    }

    /// A PER-CONTAINER slirp of ours is ours, and still is not the ingress one.
    /// Accepting it here would let `ingress/slirp.pid` resolve to a container's
    /// network: the teardown would kill it, and `ensure_up` would report an
    /// uplink that does not exist.
    #[test]
    fn a_container_slirp_of_ours_is_not_the_ingress_one() {
        let per_container = crate::slirp_container_sock(4242);
        assert!(!slirp_argv_is_our_ingress(
            7,
            &slirp(Some(&per_container.to_string_lossy()), 4242),
            Path::new("/tmp/dx16/ra/slirp.sock"),
            Path::new("/tmp/dx16/a/ingress/slirp.sock")
        ));
    }

    /// With no `--api-socket` there is no token at all — and with no token
    /// nothing is destroyed. Same rule the orphan reaper already follows
    /// (`tests_posse_do_slirp`).
    #[test]
    fn a_slirp_without_an_api_socket_proves_nothing() {
        assert!(!slirp_argv_is_our_ingress(
            7,
            &slirp(None, 4242),
            Path::new("/tmp/dx16/ra/slirp.sock"),
            Path::new("/tmp/dx16/a/ingress/slirp.sock")
        ));
        // Nor does another tool's `slirp4netns` (the Podman shape).
        let podman = argv(&[
            "slirp4netns",
            "--disable-host-loopback",
            "--api-socket",
            "/run/user/1000/libpod/tmp/slirp4netns.sock",
            "1234",
            "tap0",
        ]);
        assert!(!slirp_argv_is_our_ingress(
            7,
            &podman,
            Path::new("/tmp/dx16/ra/slirp.sock"),
            Path::new("/tmp/dx16/a/ingress/slirp.sock")
        ));
    }
}

/// The `kill_pidfile` decision, isolated — this module is the one that fails if someone
/// goes back to killing by PID presence instead of by identity.
#[cfg(test)]
mod tests_decisao_de_matar {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// `ours` is deliberately `true` throughout: it isolates the argv half, and
    /// that half is the one that has to refuse a pid recycled onto a process
    /// with nothing to do with us.
    #[test]
    fn a_pid_recycled_by_another_process_takes_no_sigterm() {
        let foreign = argv(&["/usr/lib/firefox/firefox", "-contentproc"]);
        assert!(
            !should_signal(PidKind::Pin, Some(&foreign), true),
            "stale pidfile + recycled PID: NEVER signal"
        );
        assert!(!should_signal(PidKind::Control, Some(&foreign), true));
        assert!(!should_signal(PidKind::Slirp, Some(&foreign), true));
    }

    /// ACH-016, the destructive half — the one the argv CANNOT catch.
    ///
    /// The argv here is ours byte for byte, because it really is a delonix pin,
    /// only one belonging to another `DELONIX_ROOT` on the same uid. Measured
    /// 2026-09-09: with root B's pin in root A's `holder.pid`, a `net netns
    /// down` from A killed B's pin and left B's node at `ingress DOWN — pin —`.
    /// Ownership is the only thing that separates the two, which is why it is an
    /// argument of its own.
    #[test]
    fn another_roots_pin_never_takes_a_sigterm() {
        let same_as_ours = argv(&["/usr/local/bin/delonix", "netns", "pin"]);
        assert!(
            argv_matches(PidKind::Pin, &same_as_ours),
            "another root's argv IS ours — that is the whole problem"
        );
        assert!(!should_signal(PidKind::Pin, Some(&same_as_ours), false));
        // Same for the slirp: another root's `slirp4netns` has the same shape.
        let slirp = argv(&["slirp4netns", "--configure", "9", "tap0"]);
        assert!(!should_signal(PidKind::Slirp, Some(&slirp), false));
        assert!(!should_signal(
            PidKind::Control,
            Some(&argv(&["delonix", "netns", "control"])),
            false
        ));
    }

    #[test]
    fn a_dead_pid_takes_no_sigterm() {
        assert!(!should_signal(PidKind::Pin, None, false));
        // Not even with ownership proven: with no process there is nothing to signal.
        assert!(!should_signal(PidKind::Pin, None, true));
    }

    /// The other side: the teardown still kills what really is ours — otherwise the
    /// guard would have traded a bug for infra that no one can bring down.
    #[test]
    fn what_is_really_ours_is_still_killed() {
        assert!(should_signal(
            PidKind::Pin,
            Some(&argv(&["delonix", "netns", "pin"])),
            true
        ));
        assert!(should_signal(
            PidKind::Control,
            Some(&argv(&["delonix", "netns", "control"])),
            true
        ));
        assert!(should_signal(
            PidKind::Slirp,
            Some(&argv(&["slirp4netns", "--configure", "9", "tap0"])),
            true
        ));
        assert!(
            should_signal(
                PidKind::Pin,
                Some(&argv(&["delonix", "netns", "holder"])),
                true
            ),
            "recovery of an in-place upgrade"
        );
    }
}

#[cfg(test)]
mod tests_restore_lease {
    use super::{may_restore_lease, outcome_unknown, restore_lease, Error};

    fn with_root<T>(f: impl FnOnce() -> T) -> T {
        let root = crate::testenv::TempRoot::new();
        let out = f();
        root.close();
        out
    }

    /// A client of another version sends a verb this holder does not know, and
    /// `wg-up` carried the node's private key.
    #[test]
    fn an_unknown_control_line_is_not_echoed_back() {
        let answer = super::handle_control("wg-up wgo000064 51820 c2VjcmV0LWtleQ== 10.99.0.1/24");
        assert!(answer.contains("invalid control command"), "{answer}");
        assert!(answer.contains("wg-up"), "{answer}");
        assert!(!answer.contains("c2VjcmV0"), "{answer}");
    }

    /// A lease the failed attach CREATED is freed — the leak the reaper was
    /// otherwise left to clean up.
    /// H10: a lost reply and the holder's own "busy" deadline leave the attach
    /// queued in the holder — its outcome unknown; a refusal is final.
    #[test]
    fn an_attach_whose_reply_was_lost_is_not_known_to_have_failed() {
        let e = |m: &str| Error::Command {
            context: "ingress control",
            message: m.into(),
        };
        assert!(outcome_unknown(&e(
            "the control plane did not reply within 30s - it serializes every network operation"
        )));
        assert!(outcome_unknown(&e(
            "err: holder busy — a network operation has been running for over 60s"
        )));
        assert!(!outcome_unknown(&e(
            "err: holder busy — too many network operations queued"
        )));
        assert!(!outcome_unknown(&e("err: invalid control command")));
        // A definite failure gives the lease back without asking the holder.
        assert!(may_restore_lease(
            &e("err: invalid control command"),
            "detach x"
        ));
    }

    #[test]
    fn a_lease_created_by_a_failed_attach_is_freed() {
        with_root(|| {
            let previous = crate::ipam::lookup("10.88", "failed01");
            crate::ipam::allocate("10.88", "failed01").unwrap();
            restore_lease("10.88", "failed01", previous);
            assert_eq!(crate::ipam::lookup("10.88", "failed01"), None);
        });
    }

    /// A lease that was ALREADY there (a re-attach) survives the failure with
    /// the same address — freeing it would move the container's IP.
    #[test]
    fn a_preexisting_lease_survives_a_failed_reattach() {
        with_root(|| {
            let ip = crate::ipam::allocate("10.88", "stable01").unwrap();
            let previous = crate::ipam::lookup("10.88", "stable01");
            crate::ipam::allocate("10.88", "stable01").unwrap();
            restore_lease("10.88", "stable01", previous);
            assert_eq!(
                crate::ipam::lookup("10.88", "stable01").as_deref(),
                Some(ip.as_str())
            );
        });
    }

    /// A fixed-IP re-attach that fails puts the OLD pinned address back, not
    /// the one the failed call just reserved.
    #[test]
    fn a_failed_fixed_ip_reattach_restores_the_old_address() {
        with_root(|| {
            crate::ipam::reserve("10.88", "pinned01", "10.88.1.1").unwrap();
            let previous = crate::ipam::lookup("10.88", "pinned01");
            crate::ipam::reserve("10.88", "pinned01", "10.88.2.2").unwrap();
            restore_lease("10.88", "pinned01", previous);
            assert_eq!(
                crate::ipam::lookup("10.88", "pinned01").as_deref(),
                Some("10.88.1.1")
            );
        });
    }
}

/// Finding 5 (doc 62 §6 P1): three of the four `NetDef` writers wrote without a
/// lock, and with a non-atomic `fs::write`.
#[cfg(test)]
mod tests_netdef_lock {
    use super::*;

    /// CONCURRENCY: the holder registering egress hosts (`update_netdef_egress`)
    /// while the CLI rewrites the gateway of the same network. Measured before
    /// the fix: 60 egress writes, 0 survivors — each gateway rewritten from a
    /// stale read erased them, and a torn read made the egress miss the network.
    #[test]
    fn concurrent_netdef_writers_lose_no_write() {
        let tmp = crate::testenv::TempRoot::with_runtime_dir();
        let def = network_create("s2lock").unwrap();
        let (bridge, prefix) = (def.bridge.clone(), def.prefix.clone());
        let n = 60;
        // The lock is polled every 25 ms and gives up after 30 s. A writer
        // that takes it again the instant it lets go leaves windows of
        // microseconds, and on a slow disk the other one never lands in one.
        // No real writer loops like that, so each pauses for longer than one
        // poll: this test is about lost writes, not about that queue.
        let pause = || std::thread::sleep(std::time::Duration::from_millis(30));
        let a = std::thread::spawn(move || {
            for i in 0..n {
                update_netdef_egress(&bridge, |e| e.hosts.push(format!("h{i}.example")))
                    .unwrap()
                    .expect("the network exists");
                pause();
            }
        });
        let gw = prefix.clone();
        let b = std::thread::spawn(move || {
            for i in 0..n {
                network_create_with_gateway("s2lock", "", Some(&format!("{gw}.0.{}", 10 + i % 2)))
                    .unwrap();
                pause();
            }
        });
        a.join().unwrap();
        b.join().unwrap();
        let got = network_get("s2lock").unwrap();
        assert_eq!(got.egress.hosts.len(), n, "egress writes lost");
        assert!(got.gateway.is_some(), "the gateway write was lost");
        assert_eq!(got.prefix, prefix);
        tmp.close();
    }

    /// `write_atomic`'s temp is not a network, EVEN when it parses. This is the
    /// window between `sync_all` and `rename`, frozen — which is also what stays
    /// on disk if the process dies in it. Before, `network_list` skipped the
    /// temp only when it caught it mid-write (a failed parse, by accident);
    /// whole, it returned it, and the allocator counted its `/16`.
    #[test]
    fn network_list_skips_the_atomic_writers_temp_even_when_it_parses() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("ingress").join("networks");
        std::fs::create_dir_all(&dir).unwrap();
        let published = serde_json::to_vec(&NetDef::new("published", "10.201")).unwrap();
        std::fs::write(dir.join("published-00000000.json"), published).unwrap();
        // The name `write_atomic` gives it: `.<record>.<pid>.<seq>.tmp`.
        let in_flight = serde_json::to_vec(&NetDef::new("in-flight", "10.202")).unwrap();
        std::fs::write(dir.join(".in-flight-00000000.json.4242.7.tmp"), in_flight).unwrap();

        let names: Vec<String> = network_list_in(root).into_iter().map(|d| d.name).collect();
        assert_eq!(names, ["published"], "a temp file was read as a network");
    }
}

/// The DHCP reply is the network's, whatever its length (doc 62, finding 4).
#[cfg(test)]
mod tests_dhcp_reply {
    use super::dhcp_reply;

    /// A DISCOVER from `mac`, the minimum the server reads.
    fn discover(mac: [u8; 6]) -> Vec<u8> {
        let mut p = vec![0u8; 240];
        p[0] = 1;
        p[4..8].copy_from_slice(&[1, 2, 3, 4]);
        p[28..34].copy_from_slice(&mac);
        p[236..240].copy_from_slice(&[99, 130, 83, 99]);
        p.extend_from_slice(&[53, 1, 1, 255]);
        p
    }

    fn opt(r: &[u8], code: u8) -> Vec<u8> {
        super::dhcp_opt(&r[240..], code).unwrap()
    }

    /// A `/24`: address inside the network, mask `/24`, router = the bridge.
    /// Before: `172.20.254.x`, `255.255.0.0`, router `172.20.0.1`.
    #[test]
    fn a_slash24_reply_is_all_on_the_network() {
        let mac = [0x52, 0x54, 0, 0xc4, 0xb1, 0xe4];
        let r = dhcp_reply("172.20.9.0/24", &discover(mac), None).unwrap();
        let yi = std::net::Ipv4Addr::new(r[16], r[17], r[18], r[19]);
        assert_eq!(&r[16..19], &[172, 20, 9], "yiaddr {yi} off the network");
        assert_eq!(
            yi.to_string(),
            crate::vm_dhcp_lease_ip("172.20.9.0/24", "52:54:00:c4:b1:e4").unwrap()
        );
        assert_eq!(opt(&r, 1), vec![255, 255, 255, 0]);
        assert_eq!(opt(&r, 3), vec![172, 20, 9, 1]);
        assert_eq!(opt(&r, 53), vec![2], "DISCOVER answers OFFER");
    }

    /// A `/16` answers exactly what it always did — every existing VM keeps its
    /// address, mask and router.
    #[test]
    fn a_slash16_reply_is_unchanged() {
        let mac = [0x52, 0x54, 0, 0x72, 0x00, 0xce];
        for net in ["10.210", "10.210.0.0/16"] {
            let r = dhcp_reply(net, &discover(mac), None).unwrap();
            assert_eq!(&r[16..19], &[10, 210, 254]);
            assert!((10..250).contains(&r[19]));
            assert_eq!(opt(&r, 1), vec![255, 255, 0, 0]);
            assert_eq!(opt(&r, 3), vec![10, 210, 0, 1]);
        }
    }

    /// The server is started with the network's REAL prefix. It got the two
    /// octets of the bridge's address, and on a `/24` served a `/16` it was not
    /// on — measured live, with the reply code already fixed and this call not.
    #[test]
    fn the_server_serves_the_networks_own_prefix() {
        let c = crate::Cidr::parse("172.20.9.0/24");
        assert_eq!(super::dhcp_network(c, "172.20.9.1"), "172.20.9.0/24");
        assert_eq!(super::dhcp_network(None, "10.200.0.1"), "10.200");
        let r = dhcp_reply(
            &super::dhcp_network(c, "172.20.9.1"),
            &discover([0x52, 0x54, 0, 0xc4, 0xb1, 0xe4]),
            None,
        )
        .unwrap();
        assert_eq!(&r[16..19], &[172, 20, 9]);
    }

    /// ADR-0154 D6: a guest learns the MTU of an encrypted overlay, and hears
    /// nothing about it anywhere else.
    #[test]
    fn the_reply_names_the_mtu_only_where_there_is_one() {
        let d = discover([0x52, 0x54, 0, 0xc4, 0xb1, 0xe4]);
        let with = dhcp_reply("10.201", &d, Some(1370)).unwrap();
        assert_eq!(opt(&with, 26), 1370u16.to_be_bytes());
        assert_eq!(opt(&with, 6), vec![10, 201, 0, 1], "the rest still reads");
        let without = dhcp_reply("10.201", &d, None).unwrap();
        assert!(super::dhcp_opt(&without[240..], 26).is_none());
    }

    #[test]
    fn what_is_not_a_request_gets_no_reply() {
        let mut p = discover([0x52, 0x54, 0, 1, 2, 3]);
        p[242] = 7; // RELEASE
        assert!(dhcp_reply("10.210", &p, None).is_none());
        assert!(dhcp_reply("10.210", &[0u8; 100], None).is_none());
    }
}

/// `network rm` in the holder: what `do_netdel` takes out, and the DHCP registry
/// that lets a recreated bridge get a server again.
#[cfg(test)]
mod tests_netdel {
    use super::*;

    /// The listing is `nft list map` as the kernel prints it: the bridge's own
    /// self-pair, a route pair naming it (its record already gone), and pairs of
    /// OTHER bridges that must not be touched.
    #[test]
    fn netdel_takes_every_element_naming_the_bridge_and_nothing_else() {
        let listing = r#"table inet dlxing {
	map netpair {
		type ifname . ifname : verdict
		counter
		elements = { "dlxnaaaa0001" . "dlxnaaaa0001" counter packets 3 bytes 180 : accept,
			     "dlxnaaaa0001" . "dlxnbbbb0002" counter packets 0 bytes 0 : accept,
			     "dlxnbbbb0002" . "dlxnbbbb0002" counter packets 0 bytes 0 : accept,
			     "dlxnbbbb0002" . "dlxncccc0003" counter packets 0 bytes 0 : accept }
	}
}"#;
        let got: Vec<String> = netdel_nft_deletes("dlxnaaaa0001", listing)
            .into_iter()
            .map(|v| v.join(" "))
            .collect();
        assert_eq!(
            got,
            [
                r#"delete element inet dlxing dlxbr { "dlxnaaaa0001" }"#,
                r#"delete element inet dlxing netpair { "dlxnaaaa0001" . "dlxnaaaa0001" }"#,
                r#"delete element inet dlxing netpair { "dlxnaaaa0001" . "dlxnbbbb0002" }"#,
            ]
        );
    }

    /// A listing that could not be read is not "nothing to delete": the self-pair
    /// and the set member are what `isolation_elements` always installs.
    #[test]
    fn netdel_without_a_listing_still_removes_what_create_installed() {
        let got = netdel_nft_deletes("dlxnaaaa0001", "");
        assert_eq!(got.len(), 2);
        let installed: Vec<(&str, String)> = isolation_elements("dlxnaaaa0001");
        assert_eq!(got[0][4], installed[0].0);
        assert_eq!(got[1][4], installed[1].0);
    }

    /// The registry that used to be a set that only grew: a released bridge is
    /// stopped AND forgotten, so claiming it again starts a fresh server.
    #[test]
    fn a_released_dhcp_server_is_stopped_and_can_be_claimed_again() {
        let reg = DhcpServers::new();
        let first = reg
            .claim("dlxnaaaa0001")
            .expect("first claim starts a server");
        assert!(reg.claim("dlxnaaaa0001").is_none(), "one server per bridge");
        reg.release("dlxnaaaa0001");
        assert!(
            first.load(std::sync::atomic::Ordering::SeqCst),
            "old thread told to stop"
        );
        let second = reg
            .claim("dlxnaaaa0001")
            .expect("a recreated bridge gets a server");
        assert!(!second.load(std::sync::atomic::Ordering::SeqCst));
        reg.release("dlxnunknown"); // releasing what is not there is a no-op
    }

    /// The rollback removes the entry it added and not a sibling on another
    /// address or protocol; the unpublish path keeps matching by port and proto.
    #[test]
    fn the_publish_rollback_removes_only_its_own_hostfwd() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"entries":[
                {"id":1,"proto":"tcp","host_addr":"127.0.0.1","host_port":8080,"guest_port":8080},
                {"id":2,"proto":"tcp","host_addr":"192.168.1.5","host_port":8080,"guest_port":8080},
                {"id":3,"proto":"udp","host_addr":"127.0.0.1","host_port":8080,"guest_port":8080},
                {"id":4,"proto":"tcp","host_addr":"127.0.0.1","host_port":9090,"guest_port":9090}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            hostfwd_ids_matching(&v, 8080, Some("tcp"), Some("127.0.0.1")),
            [1]
        );
        assert_eq!(hostfwd_ids_matching(&v, 8080, Some("tcp"), None), [1, 2]);
        assert_eq!(hostfwd_ids_matching(&v, 8080, None, None), [1, 2, 3]);
        assert!(hostfwd_ids_matching(&v, 7070, None, None).is_empty());
    }
}

/// S4 (NaaS audit, doc 62 §6 P1): every token of the holder's control line is
/// checked before a single command runs. Each test drives `handle_control`
/// with the exploit line itself and requires the VALIDATOR's refusal — with
/// the check removed the same line reaches `ip`/`tc`/`wg` and fails (or not)
/// with a different message, so these tests fail too.
#[cfg(test)]
mod tests_control_tokens {
    use super::{handle_control, validate_control_tokens};
    use std::collections::{BTreeMap, BTreeSet};

    fn key() -> String {
        format!("{}=", "A".repeat(43))
    }

    fn assert_refused(line: &str) {
        let reply = handle_control(line);
        assert!(
            reply.starts_with("err: control token refused"),
            "{line:?} must be refused by the validator, got {reply:?}"
        );
    }

    #[test]
    fn attach_ip_and_gateway_cannot_smuggle_an_option() {
        assert_refused("attach abc123 -batch delonix0 10.200.0.1");
        assert_refused("attach abc123 10.200.0.5 delonix0 -force");
        // Not an option, but not an address either: `ip route add default via dev`.
        assert_refused("attach abc123 10.200.0.5 delonix0 dev");
        assert_refused("attach abc123 10.200.0.5/8 delonix0 10.200.0.1");
        assert_refused("attach abc123 +10.200.0.5 delonix0 10.200.0.1 team-a");
        assert_refused("attach-extra abc123 eth1 10.201.0.5 dlxnabc help");
        assert_refused("vmtap tap1 delonix0 10.200.0.1 all team-a");
    }

    #[test]
    fn a_sanitized_name_is_no_longer_an_option_either() {
        // `sanitize` keeps `-`: `ip netns add -n` was reachable.
        assert_refused("attach -n 10.200.0.5 delonix0 10.200.0.1");
        assert_refused("detach -all");
        assert_refused("netdel -force");
    }

    #[test]
    fn netrate_burst_and_rate_are_byte_counts_only() {
        assert_refused("netrate vh1234 1000000 -help");
        assert_refused("netrate vh1234 1000000 1mb");
        assert_refused("netrate vh1234 +1000000 12500");
        assert_refused("netrate vh1234 fast 12500");
    }

    #[test]
    fn a_tunnel_line_is_held_to_its_shape_and_never_echoes_the_key() {
        let k = key();
        let peer = format!("{k}@192.168.1.10:51820@10.99.0.2>10.99.0.1");
        assert_refused(&format!("wg-sync 99999 {k} 10.99.0.1 {peer}"));
        assert_refused(&format!("wg-sync 51820 not-a-key 10.99.0.1 {peer}"));
        assert_refused(&format!("wg-sync 51820 {k} 10.99.0.1/24 {peer}"));
        assert_refused(&format!(
            "wg-sync 51820 {k} 10.99.0.1 {k}@evil.example:51820@10.99.0.2>10.99.0.1"
        ));
        let secret = format!("{}!", "S".repeat(43));
        let reply = handle_control(&format!("wg-sync 51820 {secret} 10.99.0.1 {peer}"));
        assert!(reply.starts_with("err: control token refused"), "{reply:?}");
        assert!(!reply.contains(&secret), "the key leaked into {reply:?}");
    }

    /// ADR-0154 D2: the order is the property. A peer's packet meets its pair or
    /// the drop before any rule that could let it through on other grounds.
    #[test]
    fn a_port_of_the_bridge_is_read_with_its_other_end() {
        use super::BridgePort;
        let veth = "9: vh1a2b@if8: <BROADCAST,UP> mtu 1500 qdisc noqueue master dlxnab state UP \\    link/ether 02:00:00:00:00:01 brd ff:ff:ff:ff:ff:ff link-netns dlx1a2b";
        let p = BridgePort::parse(veth).unwrap();
        assert_eq!((p.name, p.mtu), ("vh1a2b", "1500"));
        assert_eq!(p.inside, Some(("dlx1a2b", "if8".to_string())));
        let tap = "12: dlxt9: <BROADCAST,UP> mtu 1370 qdisc fq_codel master dlxnab \\    link/ether 02:00:00:00:00:02";
        let p = BridgePort::parse(tap).unwrap();
        assert_eq!((p.name, p.mtu, p.inside), ("dlxt9", "1370", None));
        assert!(BridgePort::parse("").is_none());
    }

    /// ADR-0154 D5: the same four refusals in either family, and applying them
    /// again leaves one copy.
    #[test]
    fn the_uplink_filter_is_whole_in_both_families() {
        use super::{uplink_filter_script, SpoofFamily, UPLINK_RULES};
        let gw = "10.201.0.1".parse().unwrap();
        for (family, hooks) in [(SpoofFamily::Bridge, 2), (SpoofFamily::Netdev, 1)] {
            let s = uplink_filter_script(family, "dlxvx0064", gw);
            for rule in UPLINK_RULES {
                assert_eq!(s.matches(rule).count(), 1, "{rule}");
            }
            assert!(s.contains("gateways { 10.201.0.1 }"), "{s}");
            assert_eq!(s.matches("type filter hook").count(), hooks, "{s}");
            assert_eq!(s.matches("jump uplink").count(), hooks, "{s}");
            assert!(s.find("flush chain") < s.find("add rule"), "{s}");
        }
    }

    #[test]
    fn a_peer_is_admitted_per_network_before_anything_else() {
        let members = BTreeMap::from([
            (
                100,
                BTreeSet::from(["10.99.0.2".parse().unwrap(), "10.99.0.3".parse().unwrap()]),
            ),
            (200, BTreeSet::from(["10.99.0.2".parse().unwrap()])),
        ]);
        for hatch in [false, true] {
            let rules = super::dlxinput_rules_for(hatch, &members);
            assert_eq!(
                rules[..3],
                [
                    "iifname \"wgo*\" udp dport 4789 @th,96,24 100 ip saddr { 10.99.0.2, 10.99.0.3 } accept",
                    "iifname \"wgo*\" udp dport 4789 @th,96,24 200 ip saddr { 10.99.0.2 } accept",
                    "iifname \"wgo*\" udp dport 4789 counter drop",
                ]
            );
        }
    }

    /// Compatibility: the wire format did not change, and every line a client
    /// of this build (or an older one) legitimately emits still passes. The
    /// shapes are those of the `format!`s in `attach_container`,
    /// `attach_extra`, `set_net_rate`, `sync_tunnel`,
    /// `set_vxlan`, `vmtap_line`, `set_l4_guard`.
    #[test]
    fn every_legitimate_line_still_passes() {
        let k = key();
        for line in [
            "ping".to_string(),
            "attach abc123def456 10.200.0.5 delonix0 10.200.0.1".into(),
            "attach abc123def456 172.20.4.9 dlxnabc 172.20.4.1 team-a".into(),
            // A namespace is hashed, never an argv: a leading `-` stays legal there.
            "attach abc123def456 10.200.0.5 delonix0 10.200.0.1 -odd".into(),
            "attach-extra abc123def456 eth1 10.201.0.5 dlxnabc 10.201.0.1".into(),
            "attach-extra abc123def456 eth1 10.201.0.5 dlxnabc 10.201.0.1 team-a".into(),
            "netrate vh1a2b3c4d 1000000 12500".into(),
            "l4guard 50 200".into(),
            format!("wg-sync 51820 {k} 10.99.0.1 {k}@192.168.1.10:51820@10.99.0.2>10.99.0.1"),
            "wg-sync 51820 - - -".into(),
            "vxlan dlxv000064 100 dlxnabc 10.201.0.1 -".into(),
            "vxlan dlxv000064 100 dlxnabc 10.201.0.1 192.168.1.10,192.168.1.11".into(),
            "vmtap dlxt1234 delonix0 10.200.0.1".into(),
            "vmtap dlxt1234 delonix0 10.200.0.1 10.200.0.9 team-a".into(),
        ] {
            let parts: Vec<&str> = line.split_whitespace().collect();
            assert!(
                validate_control_tokens(&parts).is_ok(),
                "{line:?} is a legitimate line: {:?}",
                validate_control_tokens(&parts)
            );
        }
    }
}

/// Acceptance for the private-egress guard: a workload behind the uplink
/// cannot open a connection into private address space unless the node grants the
/// destination, and its own network and the networks routed to it stay reachable.
#[cfg(test)]
mod tests_private_egress {
    use super::*;

    fn deny_record(allowed: &[&str]) -> Vec<u8> {
        serde_json::to_vec(&PrivateEgressGuard {
            mode: PrivateEgressMode::Deny,
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
        })
        .unwrap()
    }

    /// No record, and `mode: off`: nothing is installed in the container's netns.
    #[test]
    fn a_container_gets_no_egress_table_without_a_guard() {
        assert_eq!(
            container_egress_script_for_record(None, &[INFRA_TAP_SUBNET], &[]),
            (None, None)
        );
        let off = serde_json::to_vec(&PrivateEgressGuard::default()).unwrap();
        assert_eq!(
            container_egress_script_for_record(Some(&off), &[INFRA_TAP_SUBNET], &[]),
            (None, None)
        );
    }

    /// RED before the fix: there was no container-side guard at all, and a default
    /// `--net private` container reached the host's LAN under `denyPrivateEgress`
    /// (measured on 0.2.1). The table drops private space on the container's OWN
    /// `output` hook, keeps the slirp's network (its resolver and gateway) and the
    /// grants open, and does it in that order — a drop before the accepts would
    /// refuse DNS.
    #[test]
    fn a_container_with_its_own_uplink_gets_the_guard_in_its_netns() {
        let (script, problem) = container_egress_script_for_record(
            Some(&deny_record(&["192.168.50.10/32"])),
            &[INFRA_TAP_SUBNET],
            &[],
        );
        assert_eq!(problem, None);
        let s = script.expect("a deny guard installs a table");
        assert!(
            s.contains(&format!("add table inet {CONTAINER_EGRESS_TABLE}")),
            "{s}"
        );
        assert!(
            s.contains("type filter hook output priority 0; policy accept;"),
            "{s}"
        );
        let pos = |needle: &str| {
            s.find(needle)
                .unwrap_or_else(|| panic!("missing {needle:?} in\n{s}"))
        };
        let est = pos("ct state established,related accept");
        let slirp = pos(&format!("ip daddr {INFRA_TAP_SUBNET} accept"));
        let grant = pos("ip daddr 192.168.50.10/32 accept");
        let drop = pos(
            "ip daddr { 10.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, 192.168.0.0/16 } counter drop",
        );
        assert!(est < slirp && slirp < grant && grant < drop, "order:\n{s}");
        assert_eq!(s.matches("counter drop").count(), 1, "{s}");
    }

    /// `warn` counts and lets through, exactly like the holder's guard.
    #[test]
    fn a_warn_guard_counts_without_dropping_in_the_container() {
        let raw = serde_json::to_vec(&PrivateEgressGuard {
            mode: PrivateEgressMode::Warn,
            allowed: vec![],
        })
        .unwrap();
        let s = container_egress_script_for_record(Some(&raw), &[INFRA_TAP_SUBNET], &[])
            .0
            .unwrap();
        assert!(s.contains("192.168.0.0/16 } counter\n"), "{s}");
        assert!(!s.contains("drop"), "{s}");
    }

    /// The same fail-closed reading as the holder: a record that does not parse, or a
    /// grant that is not canonical, refuses every range and grants nothing.
    #[test]
    fn a_broken_record_fails_closed_in_the_container_too() {
        for raw in [&b"{not json"[..], &deny_record(&["192.168.1.0/16"])[..]] {
            let (script, problem) = container_egress_script_for_record(Some(raw), &[], &[]);
            assert!(problem.is_some(), "{}", String::from_utf8_lossy(raw));
            let s = script.unwrap();
            assert!(s.contains("counter drop"), "{s}");
            assert!(!s.contains("192.168.1.0/16 accept"), "{s}");
        }
    }

    /// The rootful uplink hands the container the host's resolvers: port 53 to the
    /// private ones stays open, and nothing else of them.
    #[test]
    fn private_resolvers_keep_dns_and_only_dns() {
        let conf =
            "# generated\nnameserver 192.168.1.1\nnameserver 1.1.1.1\nnameserver 127.0.0.53\n\
                    nameserver 10.0.0.2 # comment\nsearch lan\n";
        assert_eq!(private_resolvers(conf), ["192.168.1.1", "10.0.0.2"]);
        let s = container_egress_script_for_record(
            Some(&deny_record(&[])),
            &[],
            &private_resolvers(conf),
        )
        .0
        .unwrap();
        assert!(
            s.contains("ip daddr 192.168.1.1 udp dport 53 accept"),
            "{s}"
        );
        assert!(
            s.contains("ip daddr 192.168.1.1 tcp dport 53 accept"),
            "{s}"
        );
        assert!(
            !s.contains("ip daddr 192.168.1.1 accept"),
            "only port 53:\n{s}"
        );
    }

    fn deny(allowed: &[&str]) -> PrivateEgressGuard {
        PrivateEgressGuard {
            mode: PrivateEgressMode::Deny,
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// The v6 half: since the uplink carries IPv6, the guard refuses the private
    /// v6 ranges too, with the same verdict as the v4 ones, and only when on.
    #[test]
    fn the_guard_also_refuses_private_ipv6() {
        let v6 = |s: &str| {
            s.lines()
                .find(|l| l.contains("ip6 daddr"))
                .map(str::to_string)
        };
        let on = private_egress_guard_script(&deny(&[])).unwrap();
        let rule = v6(&on).expect("a v6 rule when the guard is on");
        assert!(rule.contains("oifname \"tap0\""), "{rule}");
        assert!(
            rule.contains("fc00::/7") && rule.ends_with("counter drop"),
            "{rule}"
        );
        let warn = render_private_egress(PrivateEgressMode::Warn, &[]);
        assert!(v6(&warn).is_some_and(|r| r.ends_with(" counter")), "{warn}");
        let off = render_private_egress(PrivateEgressMode::Off, &[]);
        assert!(v6(&off).is_none(), "{off}");
    }

    /// The verdict the guard chain gives a NEW connection forwarded out of `oif` to
    /// `daddr`, read from the rendered script: `Some("accept"|"drop")` for the first
    /// rule that decides, `None` when the packet falls through the chain undecided.
    ///
    /// Understands only the grammar [`render_private_egress`] writes, which is the
    /// point: it reads the TEXT that goes to `nft`, so a rule that stops being
    /// anchored on the uplink, or a grant emitted after the drop, changes the answer.
    fn verdict(script: &str, oif: &str, daddr: &str) -> Option<&'static str> {
        let ip = u32::from(daddr.parse::<std::net::Ipv4Addr>().expect("an IPv4"));
        let prefix = format!("add rule {INGRESS_FAMILY} {INGRESS_TABLE} {PRIVATE_EGRESS_CHAIN} ");
        for line in script.lines() {
            let Some(rule) = line.strip_prefix(&prefix) else {
                continue;
            };
            // Only NEW connections are asked about; the state rule never matches one.
            if rule.starts_with("ct state ") {
                continue;
            }
            let rest = rule
                .strip_prefix("oifname \"")
                .expect("every rule names the interface it filters");
            let (iface, rest) = rest.split_once("\" ").expect("a quoted interface");
            if iface != oif {
                continue;
            }
            // This interpreter judges IPv4 destinations; the v6 rule has its own test.
            if rest.starts_with("ip6 ") {
                continue;
            }
            let rest = rest.strip_prefix("ip daddr ").expect("a destination");
            let (targets, action): (Vec<&str>, &str) = match rest.strip_prefix("{ ") {
                Some(set) => {
                    let (inner, action) = set.split_once(" } ").expect("a closed set");
                    (inner.split(", ").collect(), action)
                }
                None => {
                    let (one, action) = rest.split_once(' ').expect("an action");
                    (vec![one], action)
                }
            };
            let hit = targets
                .iter()
                .any(|t| crate::Cidr::parse(t).expect("a prefix").contains(ip));
            if !hit {
                continue;
            }
            match action {
                "accept" => return Some("accept"),
                "counter drop" => return Some("drop"),
                // A bare counter (warn) observes and lets the packet go on.
                "counter" => continue,
                other => panic!("unexpected action {other:?} in {line:?}"),
            }
        }
        None
    }

    /// Acceptance, the refusal half: RFC 1918 and CGNAT behind the uplink are
    /// dropped — the node's own LAN, a hypervisor API, the engine's node API or a
    /// Kubernetes API on the host network all live there.
    #[test]
    fn a_denying_guard_drops_private_destinations_through_the_uplink() {
        let script = private_egress_guard_script(&deny(&[])).unwrap();
        for daddr in [
            "192.168.200.10",
            "192.168.0.1",
            "10.0.0.1",
            "10.255.255.254",
            "172.16.0.1",
            "172.31.255.254",
            "100.64.0.1",
            "100.127.255.254",
            // The slirp's own gateway and resolver are the host too.
            "10.0.2.2",
            "10.0.2.3",
        ] {
            assert_eq!(
                verdict(&script, "tap0", daddr),
                Some("drop"),
                "{daddr}: {script}"
            );
        }
        // Public destinations are not this chain's business.
        for daddr in [
            "1.1.1.1",
            "8.8.8.8",
            "172.32.0.1",
            "192.169.0.1",
            "100.128.0.1",
        ] {
            assert_eq!(verdict(&script, "tap0", daddr), None, "{daddr}: {script}");
        }
    }

    /// Acceptance, the other half: the workload's OWN network and a network
    /// routed to it (`kind: NetworkRoute`) are reached through a holder bridge, never
    /// through the uplink, so the guard never matches them — whatever private prefix
    /// they use. Isolation between networks stays the job of `fwdeny`'s `@netpair`.
    #[test]
    fn the_own_network_and_a_routed_network_are_never_matched() {
        let script = private_egress_guard_script(&deny(&[])).unwrap();
        // The default network, a custom network, and a peer routed to it.
        for (oif, daddr) in [
            (INFRA_BRIDGE, "10.200.0.7"),
            ("dlxn1a2b3c4d", "10.88.0.5"),
            ("dlxn9f8e7d6c", "192.168.77.20"),
            ("dlxn5a5a5a5a", "172.20.4.9"),
        ] {
            assert_eq!(
                verdict(&script, oif, daddr),
                None,
                "{oif} {daddr}: {script}"
            );
        }
        // Structural, not a list of exceptions: every rule that can decide a new
        // connection is anchored on the uplink.
        for line in script.lines().filter(|l| l.starts_with("add rule ")) {
            assert!(
                line.contains("ct state established,related accept")
                    || line.contains("oifname \"tap0\""),
                "a rule not anchored on the uplink would also match bridge traffic: {line}"
            );
        }
    }

    /// A grant from the node policy (a resolver, a gateway, a registry) is accepted
    /// BEFORE the drop, and only that destination.
    #[test]
    fn a_granted_destination_is_accepted_before_the_drop() {
        let script =
            private_egress_guard_script(&deny(&["192.168.50.10/32", "10.20.0.0/16"])).unwrap();
        assert_eq!(verdict(&script, "tap0", "192.168.50.10"), Some("accept"));
        assert_eq!(verdict(&script, "tap0", "10.20.3.4"), Some("accept"));
        assert_eq!(verdict(&script, "tap0", "192.168.50.11"), Some("drop"));
        assert_eq!(verdict(&script, "tap0", "10.21.0.1"), Some("drop"));
        let drop_at = script.find("counter drop").unwrap();
        assert!(
            script.find("192.168.50.10/32 accept").unwrap() < drop_at,
            "{script}"
        );
    }

    /// Overlapping grants are legitimate (a /16 and a /24 inside it), and `nft`
    /// refuses overlapping intervals inside ONE set — so each grant is its own rule,
    /// sorted and de-duplicated for a stable script.
    #[test]
    fn grants_are_one_rule_each_sorted_and_deduplicated() {
        let script =
            private_egress_guard_script(&deny(&["10.20.0.0/16", "10.20.5.0/24", "10.20.0.0/16"]))
                .unwrap();
        let grants: Vec<&str> = script.lines().filter(|l| l.ends_with(" accept")).collect();
        assert_eq!(grants.len(), 3, "established + two grants: {script}");
        assert!(
            grants[1].contains("ip daddr 10.20.0.0/16 accept"),
            "{script}"
        );
        assert!(
            grants[2].contains("ip daddr 10.20.5.0/24 accept"),
            "{script}"
        );
    }

    /// A reply is not a new connection: a LAN client that reached a published port gets
    /// its answer through the uplink, to a private address. The state rule comes first.
    #[test]
    fn replies_to_private_clients_are_not_refused() {
        let script = private_egress_guard_script(&deny(&[])).unwrap();
        let rules: Vec<&str> = script
            .lines()
            .filter(|l| l.starts_with("add rule "))
            .collect();
        assert!(
            rules[0].ends_with("ct state established,related accept"),
            "{script}"
        );
    }

    /// A grant that is not a canonical prefix is refused before anything reaches
    /// `nft` — never widened, never passed through.
    #[test]
    fn a_grant_that_is_not_a_canonical_prefix_is_refused() {
        for bad in [
            "10.20.0.1/16",
            "10.20",
            "10.20.0.0",
            "10.20.0.0/33",
            "010.20.0.0/16",
            "10.20.0.0/16 accept; flush ruleset",
            "10.20.0.0/+16",
            "",
        ] {
            assert!(
                private_egress_guard_script(&deny(&[bad])).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(canonical_ipv4_prefix("192.168.50.10/32").is_some());
        assert!(canonical_ipv4_prefix("0.0.0.0/0").is_some());
    }

    /// Off is the node that never asked: the chain exists and is empty.
    #[test]
    fn off_leaves_the_chain_empty() {
        let script = private_egress_guard_script(&PrivateEgressGuard::default()).unwrap();
        assert!(!script.contains("add rule"), "{script}");
        assert!(script.contains(&format!(
            "flush chain {INGRESS_FAMILY} {INGRESS_TABLE} {PRIVATE_EGRESS_CHAIN}"
        )));
        assert_eq!(verdict(&script, "tap0", "192.168.200.10"), None);
    }

    /// `mode: warn` counts and lets through — never a drop.
    #[test]
    fn warn_counts_and_never_drops() {
        let g = PrivateEgressGuard {
            mode: PrivateEgressMode::Warn,
            allowed: Vec::new(),
        };
        let script = private_egress_guard_script(&g).unwrap();
        assert!(!script.contains("drop"), "{script}");
        assert!(script.contains("192.168.0.0/16 } counter\n"), "{script}");
        assert_eq!(verdict(&script, "tap0", "192.168.200.10"), None);
    }

    /// The script is one idempotent transaction: it creates the chain a table built
    /// by an older holder lacks, at the right priority, and flushes before refilling.
    #[test]
    fn the_script_creates_flushes_then_refills_the_chain() {
        let script = private_egress_guard_script(&deny(&["10.20.0.0/16"])).unwrap();
        let add = format!(
            "add chain {INGRESS_FAMILY} {INGRESS_TABLE} {PRIVATE_EGRESS_CHAIN} {{ type filter hook forward \
             priority {PRIVATE_EGRESS_PRIORITY}; }}"
        );
        let flush = format!("flush chain {INGRESS_FAMILY} {INGRESS_TABLE} {PRIVATE_EGRESS_CHAIN}");
        let first_rule = script.find("add rule").unwrap();
        assert!(
            script.find(&add).unwrap() < script.find(&flush).unwrap(),
            "{script}"
        );
        assert!(script.find(&flush).unwrap() < first_rule, "{script}");
        assert!(!script.contains("delete"), "{script}");
    }

    /// No record is no guard; a record that cannot be read FAILS CLOSED — every range
    /// refused, nothing granted, and the reason surfaced.
    #[test]
    fn a_record_that_cannot_be_read_fails_closed() {
        let (script, problem) = private_egress_script_for_record(None);
        assert!(problem.is_none());
        assert_eq!(verdict(&script, "tap0", "192.168.200.10"), None);

        let unreadable: [&[u8]; 4] = [
            b"{ not json",
            br#"{"mode":"deny","allowed":["10.20.0.1/16"]}"#,
            br#"{"mode":"deny","alowed":[]}"#,
            br#"{"mode":"block"}"#,
        ];
        for raw in unreadable {
            let (script, problem) = private_egress_script_for_record(Some(raw));
            assert!(problem.is_some(), "{}", String::from_utf8_lossy(raw));
            assert_eq!(verdict(&script, "tap0", "192.168.200.10"), Some("drop"));
            // Nothing granted: the only accept left is the one for replies.
            assert_eq!(
                script.lines().filter(|l| l.ends_with(" accept")).count(),
                1,
                "{script}"
            );
        }

        let good = serde_json::to_vec(&deny(&["192.168.50.10/32"])).unwrap();
        let (script, problem) = private_egress_script_for_record(Some(&good));
        assert!(problem.is_none());
        assert_eq!(verdict(&script, "tap0", "192.168.50.10"), Some("accept"));
    }

    /// The record's wire form: what the engine writes is what the holder reads.
    #[test]
    fn the_record_round_trips() {
        let g = deny(&["192.168.50.10/32"]);
        let raw = serde_json::to_string(&g).unwrap();
        assert!(raw.contains("\"mode\":\"deny\""), "{raw}");
        assert!(raw.contains("\"allowed\":[\"192.168.50.10/32\"]"), "{raw}");
        assert_eq!(serde_json::from_str::<PrivateEgressGuard>(&raw).unwrap(), g);
        assert_eq!(
            serde_json::from_str::<PrivateEgressGuard>("{}").unwrap(),
            PrivateEgressGuard::default()
        );
    }

    /// RED on a ruleset without the guard chain. The PRIORITY is the requirement: after
    /// `fwguard`, and before `fwdeny` (-10), where a network's own `allowlist:` lives —
    /// a `drop` in an earlier base chain is final, so no network or per-workload accept
    /// can reopen a range the node refuses.
    #[test]
    fn the_base_ruleset_places_the_private_egress_chain_before_the_network_policy() {
        let rs = ingress_table_ruleset();
        let prio = |chain: &str| -> i32 {
            let at = rs
                .find(&format!(
                    "chain {chain} {{ type filter hook forward priority "
                ))
                .unwrap_or_else(|| panic!("no forward chain {chain}: {rs}"));
            rs[at..]
                .split_once("priority ")
                .and_then(|(_, r)| r.split(';').next()?.trim().parse().ok())
                .expect("a numeric priority")
        };
        let guard = prio("fwguard");
        let private = prio("fwprivate");
        let network = prio("fwdeny");
        assert!(guard < private && private < network, "{rs}");
        // Nothing shares its priority: equal priorities have no defined order.
        assert_eq!(
            rs.matches(&format!("priority {private};")).count(),
            1,
            "{rs}"
        );
    }

    /// The chain the base ruleset declares is the one the script fills, at the same
    /// priority — a script for another chain would leave the declared one empty.
    #[test]
    fn the_script_fills_the_chain_the_base_ruleset_declares() {
        let rs = ingress_table_ruleset();
        assert!(
            rs.contains(&format!(
                "chain {PRIVATE_EGRESS_CHAIN} {{ type filter hook forward priority \
                 {PRIVATE_EGRESS_PRIORITY};"
            )),
            "{rs}"
        );
        let script = private_egress_guard_script(&deny(&[])).unwrap();
        assert!(script.contains(&format!(
            "add chain {INGRESS_FAMILY} {INGRESS_TABLE} {PRIVATE_EGRESS_CHAIN} {{ type filter hook forward \
             priority {PRIVATE_EGRESS_PRIORITY}; }}"
        )));
    }
}

/// Property fuzzing of the parsers the holder runs on bytes a workload sends:
/// a DNS query from any container, a DHCP request from any VM guest, and a
/// control line (from the engine's own CLI, but built from manifest values).
/// Stable and in `cargo test`; a panic in the holder takes the node's DNS,
/// DHCP and control plane down with it.
#[cfg(test)]
mod holder_input_fuzz {
    use super::*;
    use proptest::prelude::*;

    fn dhcp_like() -> impl Strategy<Value = Vec<u8>> {
        (
            proptest::collection::vec(any::<u8>(), 236),
            proptest::collection::vec(any::<u8>(), 0..300),
        )
            .prop_map(|(head, opts)| {
                let mut p = head;
                p.extend_from_slice(&[99, 130, 83, 99]);
                p.extend_from_slice(&opts);
                p
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4096))]

        #[test]
        fn dns_packet_fuzz(q in proptest::collection::vec(any::<u8>(), 0..600)) {
            if let Some((_, _, qend)) = dns_question(&q) {
                prop_assert!(qend >= 16 && qend <= q.len());
                for rcode in [RCODE_NOERROR, RCODE_NXDOMAIN] {
                    let r = negative_reply(&q, qend, rcode);
                    prop_assert_eq!(r.len(), qend);
                    prop_assert_eq!(&r[0..2], &q[0..2]);
                }
            }
        }

        #[test]
        fn dns_question_keeps_a_wellformed_name(
            labels in proptest::collection::vec("[a-z0-9-]{1,20}", 1..5),
            qtype in any::<u16>(),
        ) {
            let mut q = vec![0u8; 12];
            for l in &labels {
                q.push(l.len() as u8);
                q.extend_from_slice(l.as_bytes());
            }
            q.push(0);
            q.extend_from_slice(&qtype.to_be_bytes());
            q.extend_from_slice(&[0, 1]);
            let (name, t, qend) = dns_question(&q).expect("a well-formed question parses");
            prop_assert_eq!(name, labels.join("."));
            prop_assert_eq!(t, qtype);
            prop_assert_eq!(qend, q.len());
        }

        #[test]
        fn dhcp_packet_fuzz(
            req in prop_oneof![proptest::collection::vec(any::<u8>(), 0..400), dhcp_like()],
            prefix in prop_oneof![
                Just("10.200.0.0/16".to_string()),
                Just("172.20.4.0/22".to_string()),
                Just("10.0.0.0/30".to_string()),
                Just("10.0.0.0/32".to_string()),
                Just("0.0.0.0/0".to_string()),
                "[0-9./]{0,20}",
            ],
        ) {
            if let Some(r) = dhcp_reply(&prefix, &req, None) {
                prop_assert!(r.len() > 240);
                prop_assert_eq!(&r[236..240], &[99u8, 130, 83, 99][..]);
                prop_assert_eq!(&r[4..8], &req[4..8]);
            }
            if req.len() >= 240 {
                let _ = dhcp_opt(&req[240..], 53);
            }
        }

        #[test]
        fn control_line_fuzz(
            verb in prop_oneof![
                Just("attach"), Just("attach-extra"), Just("vmtap"), Just("vxlan"),
                Just("spoofbind"), Just("spoofallow"), Just("spoofallowtap"),
                Just("netrate"), Just("l4guard"),
                Just("wg-sync"), Just("firewall"),
                Just("publish"), Just("unpublish"), Just("detach"), Just("x"),
            ],
            rest in proptest::collection::vec("[ -~]{0,24}", 0..8),
        ) {
            let mut parts: Vec<&str> = vec![verb];
            parts.extend(rest.iter().map(String::as_str));
            let _ = validate_control_tokens(&parts);
        }
    }
}

/// The Neighbour Discovery guard is in a new spoof table and is added once to
/// an existing one.
#[cfg(test)]
mod tests_nd_guard {
    use super::*;

    #[test]
    fn a_new_table_carries_the_guard_before_any_ipv6_accept() {
        let t = spoof_table_script(SpoofFamily::Bridge);
        let guard = t.find("icmpv6 taddr").expect("the NA target guard");
        let first_v6_accept = t.find("ether type ip6").expect("the v6 rules");
        assert!(guard < first_v6_accept, "{t}");
        assert!(t.contains("nd-redirect counter drop"), "{t}");
    }

    #[test]
    fn an_old_table_gets_the_guard_once() {
        let old = "table bridge dlxspoof {\n set srcll6 { type ifname . ipv6_addr; }\n chain pre {\n }\n}";
        let script = nd_guard_migration(old).expect("added");
        assert!(
            script.starts_with(
                "insert rule bridge dlxspoof pre iifname @ports icmpv6 type nd-redirect"
            ),
            "{script}"
        );
        assert!(
            script.lines().nth(1).unwrap().contains("icmpv6 taddr"),
            "{script}"
        );
        assert!(
            nd_guard_migration(&spoof_table_script(SpoofFamily::Bridge)).is_none(),
            "already there"
        );
        assert!(
            nd_guard_migration("table bridge dlxspoof { set src6 }").is_none(),
            "no srcll6 set"
        );
    }
}

/// ULA step 1 (2026-12-02 production review): two networks never hand out IPv6
/// addresses from the same `fd00:<group>::/64`.
#[cfg(test)]
mod tests_v6_groups {
    use super::*;

    fn net(name: &str, prefix: &str, ipv6: Option<bool>) -> NetDef {
        let mut d = NetDef::new(name, prefix);
        d.ipv6 = ipv6;
        d
    }

    #[test]
    fn a_network_created_into_a_held_group_is_ipv4_only() {
        let existing = [net("a", "172.20.0.0/24", None)];
        // Same 2nd octet, different first octet: the same `fd00:20::/64`.
        assert!(!v6_group_is_free(
            &net("b", "10.20.5.0/24", None),
            &existing
        ));
        // Another 2nd octet is free.
        assert!(v6_group_is_free(
            &net("c", "172.21.0.0/24", None),
            &existing
        ));
        // Group 0 is the slirp's `fd00::/64`; group 200 is the infra's.
        assert!(!v6_group_is_free(&net("d", "10.0.4.0/24", None), &[]));
        assert!(!v6_group_is_free(&net("e", "192.200.1.0/24", None), &[]));
        // A held group whose holder is itself IPv4-only does not block.
        let off = [net("a", "172.20.0.0/24", Some(false))];
        assert!(v6_group_is_free(&net("b", "10.20.5.0/24", None), &off));
    }

    #[test]
    fn exactly_one_network_holds_a_shared_group() {
        // Two records from before the decision (both `None`): the first by
        // name holds the group, and no address is handed out twice.
        let nets = [
            net("beta", "10.20.5.0/24", None),
            net("alpha", "172.20.5.0/24", None),
        ];
        assert!(
            v6_allowed_in("172.20.5.9", &nets),
            "alpha holds fd00:20::/64"
        );
        assert!(
            !v6_allowed_in("10.20.5.9", &nets),
            "beta would collide with it"
        );
        // A network recorded IPv4-only never gets IPv6, even if it sorts first.
        let nets = [
            net("aaa", "10.20.5.0/24", Some(false)),
            net("zzz", "172.20.5.0/24", None),
        ];
        assert!(!v6_allowed_in("10.20.5.9", &nets));
        assert!(v6_allowed_in("172.20.5.9", &nets));
        // The infra always holds its own group; a network in it never does.
        assert!(v6_allowed_in(
            "10.200.0.7",
            &[net("x", "192.200.0.0/24", None)]
        ));
        assert!(!v6_allowed_in(
            "192.200.0.7",
            &[net("x", "192.200.0.0/24", None)]
        ));
        // Group 0 never.
        assert!(!v6_allowed_in("10.0.4.7", &[net("y", "10.0.4.0/24", None)]));
        // A network alone in its group keeps IPv6.
        assert!(v6_allowed_in("10.233.1.7", &[net("z", "10.233", None)]));
    }
}

/// ADR-0112 step 3: a workload's IPv6 is in its network's own `/64`, decided at
/// attach and recorded, and every reader takes the record.
#[cfg(test)]
mod tests_v6_step3 {
    use super::*;

    fn cidr(s: &str) -> crate::Cidr {
        crate::Cidr::parse(s).expect("cidr")
    }

    fn addr(s: &str) -> u32 {
        crate::Cidr::parse_addr(s).expect("addr")
    }

    #[test]
    fn the_address_is_the_hosts_offset_inside_the_networks_64() {
        let p = "fd12:3456:789a:1::/64";
        let n = cidr("10.20.5.0/24");
        assert_eq!(
            v6_in_prefix(p, &n, addr("10.20.5.9")).as_deref(),
            Some("fd12:3456:789a:1::9")
        );
        // The gateway (offset 1) is `::1`, as in the derived scheme.
        assert_eq!(
            v6_in_prefix(p, &n, addr("10.20.5.1")).as_deref(),
            Some("fd12:3456:789a:1::1")
        );
        // A wide network: the offset fills the low 32 bits.
        let wide = cidr("10.0.0.0/8");
        assert_eq!(
            v6_in_prefix(p, &wide, addr("10.1.2.3")).as_deref(),
            Some("fd12:3456:789a:1::1:203")
        );
        // A host outside the network has no address there.
        assert_eq!(v6_in_prefix(p, &n, addr("10.20.6.9")), None);
        // A malformed prefix gives nothing rather than a wrong address.
        assert_eq!(v6_in_prefix("not-a-prefix", &n, addr("10.20.5.9")), None);
    }

    /// The step-1 collision, closed: `172.20.5.9` and `10.20.5.9` shared
    /// `fd00:20::5:9`. With a `/64` each they get distinct addresses.
    #[test]
    fn two_networks_that_shared_a_group_get_distinct_addresses() {
        let mut tmp = crate::testenv::TempRoot::new();
        tmp.env().unset("DELONIX_DISABLE_IPV6");
        let store = crate::NetworkStore::open(base_root()).expect("store");
        store
            .create_with_cidr("alpha", cidr("172.20.5.0/24"))
            .expect("alpha");
        store
            .create_with_cidr("beta", cidr("10.20.5.0/24"))
            .expect("beta");
        let pa = store.assign_subnet6("alpha", None).expect("alpha /64");
        let pb = store.assign_subnet6("beta", None).expect("beta /64");
        assert_ne!(pa, pb);

        let (a, gwa) = v6_planned("172.20.5.9", "172.20.5.1").expect("alpha has v6");
        let (b, gwb) = v6_planned("10.20.5.9", "10.20.5.1").expect("beta has v6");
        assert_ne!(a, b, "the step-1 collision is back");
        assert_eq!(
            v6_of("172.20.5.9"),
            v6_of("10.20.5.9"),
            "the old rule collided"
        );
        let head = |p: &str| p.trim_end_matches("::/64").to_string();
        assert!(a.starts_with(&format!("{}::", head(&pa))), "{a} in {pa}");
        assert!(b.starts_with(&format!("{}::", head(&pb))), "{b} in {pb}");
        assert_eq!(gwa, format!("{}::1", head(&pa)));
        assert_eq!(gwb, format!("{}::1", head(&pb)));

        // The infra network takes subnet ID 0 of the node's `/48`, which no
        // user network is ever given.
        let (infra, _) = v6_planned("10.200.0.7", "10.200.0.1").expect("infra has v6");
        let node = crate::node_ula_prefix(&base_root()).expect("node /48");
        let n: std::net::Ipv6Addr = node.split_once('/').unwrap().0.parse().unwrap();
        let s = n.segments();
        let id0 = std::net::Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 7);
        assert_eq!(infra, id0.to_string());
        let net0 = std::net::Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0);
        assert_ne!(pa, format!("{net0}/64"));
        assert_ne!(pb, format!("{net0}/64"));

        // IPv6 off on the node: nobody plans an address.
        tmp.env().set("DELONIX_DISABLE_IPV6", "1");
        assert_eq!(v6_planned("172.20.5.9", "172.20.5.1"), None);
    }

    /// The record wins over any recomputation, so a workload attached before the
    /// upgrade keeps being filtered on the address it really has, and one
    /// attached after it is filtered on its new one.
    #[test]
    fn readers_take_the_recorded_address_and_forget_drops_it() {
        let mut tmp = crate::testenv::TempRoot::new();
        tmp.env().unset("DELONIX_DISABLE_IPV6");
        // Nothing recorded: the derived ULA (an attach from before step 3).
        assert_eq!(v6_for("10.233.1.7").as_deref(), Some("fd00:233::1:7"));
        assert!(record_v6("10.233.1.7", "fd12:3456:789a:4::107"));
        assert_eq!(
            v6_for("10.233.1.7").as_deref(),
            Some("fd12:3456:789a:4::107")
        );
        assert_eq!(
            container_ip6("10.233.1.7").as_deref(),
            Some("fd12:3456:789a:4::107")
        );
        // A record that is not an address is not trusted.
        std::fs::write(v6_record_path("10.233.1.8"), "nonsense\n").expect("write");
        assert_eq!(recorded_v6("10.233.1.8"), None);
        forget_v6("10.233.1.7");
        assert_eq!(v6_for("10.233.1.7").as_deref(), Some("fd00:233::1:7"));
        // IPv6 off on the node: even a recorded address is not reported.
        assert!(record_v6("10.233.1.7", "fd12:3456:789a:4::107"));
        tmp.env().set("DELONIX_DISABLE_IPV6", "1");
        assert_eq!(v6_for("10.233.1.7"), None);
    }

    /// The firewall keys `@fwmap6` and the v6 chain on the recorded address, not
    /// on the derived one — keying on an address the workload does not have
    /// would leave its real IPv6 unfiltered.
    #[test]
    fn the_firewall_filters_the_recorded_address() {
        let mut env = crate::testenv::lock();
        env.unset("DELONIX_DISABLE_IPV6");
        use super::tests::{fw_rule, fw_with};
        let mut fw = fw_with(vec![fw_rule("in", "tcp", "22", "", "allow")]);
        fw.policy_in = "deny".into();
        let mut rec = std::collections::BTreeMap::new();
        rec.insert("10.200.0.5".to_string(), "fd12:3456:789a::5".to_string());
        let s = firewall_script(&["10.200.0.5"], &fw, "", "", &[], &rec).expect("valid");
        assert!(
            s.contains("add element inet dlxing fwmap6 { fd12:3456:789a::5 : jump"),
            "{s}"
        );
        assert!(
            s.contains("ip6 daddr fd12:3456:789a::5 counter drop"),
            "{s}"
        );
        assert!(
            !s.contains("fd00:200::0:5"),
            "the derived address leaked: {s}"
        );
    }
}

/// Acceptance for the L4 guard's chain: `net l4guard clear` has to scrub the
/// chain `net l4guard set` wrote to. Both sides name their own chain, and until
/// this test nothing compared them — which is how c07990ec (2026-06-22) left
/// `clear` reading `fwdeny` while the writer kept adding to `forward`. The
/// symptom is invisible from the exit code: `clear` finds nothing to delete,
/// returns 0, prints "l4guard: cleared", and the meter rules stay live.
/// N13 of the 2026-12-02 production review: a bridge's egress is replaced in
/// ONE `nft` transaction — the old rules' deletes and the new rules in the same
/// script — so there is never a moment with no `drop` on a `deny` network.
#[cfg(test)]
mod tests_stale_control {
    #[test]
    fn a_replaced_binary_is_told_apart_by_the_kernels_spelling() {
        assert!(super::exe_was_replaced(
            "/home/u/.local/bin/delonix (deleted)"
        ));
        assert!(!super::exe_was_replaced("/home/u/.local/bin/delonix"));
    }
}

#[cfg(test)]
mod tests_egress_atomic {
    use super::*;

    #[test]
    fn the_replacement_deletes_and_inserts_in_one_script() {
        let listed = "table inet dlxing {\n chain fwdeny {\n\
            iifname \"dlxn0011aabb\" oifname \"tap0\" drop # handle 41\n\
            iifname \"dlxnffff0000\" oifname \"tap0\" drop # handle 42\n }\n}\n";
        let state = EgressState {
            policy: Some("deny".into()),
            ..Default::default()
        };
        let script = egress_replace_script("dlxn0011aabb", &state, listed);
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(
            lines,
            [
                "delete rule inet dlxing fwdeny handle 41",
                "insert rule inet dlxing fwdeny iifname dlxn0011aabb oifname tap0 drop",
                "insert rule inet dlxing fwdeny iifname dlxn0011aabb oifname tap0 \
                 ct state established,related accept",
            ],
            "another bridge's rule is never touched, and the drop rides the same transaction"
        );
    }

    #[test]
    fn an_allowlist_keeps_its_order_and_creates_its_set_first() {
        let state = EgressState {
            policy: Some("allowlist:10.0.0.0/8".into()),
            hosts: vec!["example.com".into()],
        };
        let script = egress_replace_script("dlxn0011aabb", &state, "");
        let set_at = script.find("add set").expect("the set is created");
        let rule_at = script.find('@').expect("a rule reads the set");
        assert!(set_at < rule_at, "{script}");
        // Inserted in reverse, so the drop is the FIRST insert and ends up last.
        let inserts: Vec<&str> = script.lines().filter(|l| l.starts_with("insert")).collect();
        assert!(inserts[0].ends_with("drop"), "{script}");
        // The answers of a published port leave this way too: first of all (#1789).
        assert!(
            inserts
                .last()
                .unwrap()
                .ends_with("ct state established,related accept"),
            "{script}"
        );
        assert!(inserts[inserts.len() - 2].contains("dport 53"), "{script}");
    }
}

#[cfg(test)]
mod tests_l4guard_chain {
    /// #1033: a probe that does not answer is killed and reaped within its
    /// deadline, never waited on without end; one that answers is read whole.
    #[test]
    fn a_probe_that_does_not_answer_is_given_up_on_and_reaped() {
        let t0 = std::time::Instant::now();
        let mut slow = std::process::Command::new("sh");
        slow.args(["-c", "echo $$ >&2; exec sleep 30"]);
        assert_eq!(
            super::output_within(&mut slow, std::time::Duration::from_millis(300)),
            None
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            t0.elapsed()
        );
        let mut quick = std::process::Command::new("sh");
        quick.args(["-c", "echo --enable-sandbox; echo --enable-seccomp >&2"]);
        let out = super::output_within(&mut quick, std::time::Duration::from_secs(5)).unwrap();
        assert!(
            out.contains("--enable-sandbox") && out.contains("--enable-seccomp"),
            "{out}"
        );
    }

    use super::*;

    /// The chain each `add rule` in the install script targets, read positionally
    /// out of `add rule ip <table> <chain> ...`.
    fn chains_written() -> Vec<String> {
        l4guard_add_script(50, 200)
            .lines()
            .filter(|l| l.contains("dlx_conn_rate") || l.contains("dlx_conn_count"))
            .map(|l| l.split_whitespace().nth(4).unwrap_or_default().to_string())
            .collect()
    }

    #[test]
    fn clear_scrubs_the_chain_set_writes_to() {
        let written = chains_written();
        assert_eq!(written.len(), 2, "two meter rules: {written:?}");
        let scrubbed = l4guard_scrub_argv()[5];
        for chain in &written {
            assert_eq!(
                chain, scrubbed,
                "`set` installs the meter rule in `{chain}` but `clear` deletes handles \
                 from `{scrubbed}`: clearing the guard is a silent no-op"
            );
        }
    }

    /// The scrub reads the chain with handles (`-a`), or there is no `# handle N`
    /// to parse and the delete loop never fires even on the right chain.
    /// The meters go at the TOP of `forward`: the chain accepts `iifname
    /// "tap0"` before its end, so an appended rule never saw a packet.
    #[test]
    fn the_guard_is_inserted_before_the_tap0_accept() {
        let script = l4guard_add_script(50, 200);
        let rules: Vec<&str> = script.lines().filter(|l| l.contains("dlx_conn_")).collect();
        assert_eq!(rules.len(), 2);
        for r in rules {
            assert!(r.trim_start().starts_with("insert rule"), "{r}");
        }
        assert!(
            ingress_table_ruleset().contains("iifname \"tap0\" accept"),
            "the accept that shadowed an appended guard is still there"
        );
    }

    #[test]
    fn the_record_round_trips_and_refuses_garbage() {
        assert_eq!(parse_l4guard_record("20 100\n"), Some((20, 100)));
        for bad in ["", "20", "20 x", "20 100 7", "-1 5"] {
            assert_eq!(parse_l4guard_record(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn scrub_lists_handles() {
        let argv = l4guard_scrub_argv();
        assert!(argv.contains(&"-a"), "no handles requested: {argv:?}");
        assert_eq!(argv[4], INGRESS_TABLE, "wrong table: {argv:?}");
    }
}

#[cfg(test)]
mod tests_join_net_argv {
    use super::join_net_argv;

    /// `vm ssh` joins the holder's user and net namespaces and NOT its mount
    /// namespace: there the caller's ssh-agent socket does not exist.
    #[test]
    fn the_net_only_join_enters_the_user_and_net_namespaces_but_not_the_mounts() {
        let argv = join_net_argv(4242);
        assert_eq!(&argv[..3], ["nsenter", "-t", "4242"]);
        assert!(argv.iter().any(|a| a == "-U"), "{argv:?}");
        assert!(argv.iter().any(|a| a == "-n"), "{argv:?}");
        assert!(!argv.iter().any(|a| a == "-m"), "{argv:?}");
        assert_eq!(argv.last().map(String::as_str), Some("--"));
    }
}

#[cfg(test)]
mod tests_ip_refusal_message {
    use super::ip_refusal_message;

    /// e2e 2026-12-08 (`net-ipam-message`): a `--subnet 10.250.7.0/24` network
    /// printed as `10.250.7.0/24.0.0/16`, because the message appended `.0.0/16`
    /// to a prefix that was already a CIDR.
    #[test]
    fn an_outside_address_names_the_subnet_once_and_whole() {
        let m = ip_refusal_message("n3", "10.250.7.0/24", "10.9.9.9");
        assert_eq!(
            m,
            "IP 10.9.9.9 does not belong to network n3 (10.250.7.0/24)"
        );
        // The legacy two-octet prefix still reads as the /16 it always meant.
        let m = ip_refusal_message("old", "10.210", "10.9.9.9");
        assert_eq!(
            m,
            "IP 10.9.9.9 does not belong to network old (10.210.0.0/16)"
        );
    }

    /// The gateway belongs to the subnet: saying it «does not belong» was false.
    #[test]
    fn a_reserved_address_is_named_for_what_it_is() {
        let gw = ip_refusal_message("n3", "10.250.7.0/24", "10.250.7.1");
        assert!(
            gw.starts_with("IP 10.250.7.1 is the gateway of network n3 (10.250.7.0/24)"),
            "{gw}"
        );
        assert!(!gw.contains("does not belong"), "{gw}");
        let base = ip_refusal_message("n3", "10.250.7.0/24", "10.250.7.0");
        assert!(base.contains("is the network address of"), "{base}");
        let bcast = ip_refusal_message("n3", "10.250.7.0/24", "10.250.7.255");
        assert!(bcast.contains("is the broadcast address of"), "{bcast}");
        // And a usable address is never one of them — the caller only asks for
        // a message after `valid_ip_in_subnet` said no.
        assert!(delonix_net_rules::valid_ip_in_subnet(
            "10.250.7.0/24",
            "10.250.7.2"
        ));
    }
}

#[cfg(test)]
mod tests_ra_router_lifetime {
    use super::{build_ra, has_default_v6_route, ra_router_lifetime};

    /// This host, measured: no v6 uplink, only the kernel's `::/0` REJECT on `lo`.
    const NO_V6: &str = "\
fc00f8530ccde7930000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 br-0a42800bef09
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo
";
    /// A host with a default route learnt from its own router (RTF_UP|GATEWAY|
    /// DEFAULT|EXPIRES|ADDRCONF).
    const WITH_V6: &str = "\
20010db8000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 eth0
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00450003 eth0
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo
";

    #[test]
    fn the_reject_route_on_lo_is_not_a_default_route() {
        assert!(!has_default_v6_route(NO_V6));
        assert!(has_default_v6_route(WITH_V6));
        assert!(!has_default_v6_route(""));
    }

    /// e2e 2026-12-08: the VM took a default v6 route on a host with none, and
    /// `curl -6` hung. The RA built for each host state, byte by byte: the
    /// router lifetime is bytes 6..8 of the ICMPv6 message.
    #[test]
    fn the_ra_offers_a_default_route_only_when_the_host_has_one() {
        let prefix = [0xfd, 0, 0, 0x2a, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let lifetime = |ra: &[u8]| u16::from_be_bytes([ra[6], ra[7]]);

        let ra = build_ra(&prefix, ra_router_lifetime(Some(NO_V6)), None);
        assert_eq!(lifetime(&ra), 0, "no host uplink: not a default router");
        // The prefix is still announced, on-link and autonomous: SLAAC and
        // east-west v6 are untouched.
        assert_eq!(&ra[16..20], &[3, 4, 64, 0xc0]);
        assert_eq!(&ra[ra.len() - 16..], &prefix);

        let ra = build_ra(&prefix, ra_router_lifetime(Some(WITH_V6)), None);
        assert_eq!(lifetime(&ra), 1800);

        // An unreadable table changes nothing.
        assert_eq!(ra_router_lifetime(None), 1800);
    }
}
