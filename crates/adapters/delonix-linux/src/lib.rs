//! `delonix-linux` — the Delonix Engine's low-level OCI runtime.
//!
//! It is Month 5's `mini-runc`, promoted to a library: it creates containers with
//! `clone` (namespaces) + `pivot_root` (rootfs) + cgroup (memory) + seccomp
//! (confinement), runs commands inside an existing container with `setns`
//! (`exec`), and manages their lifecycle (`stop`/`remove`).
//!
//! The entire `syscall` boundary lives here; the rest of Delonix never touches it.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

pub mod accelerator;
pub mod attach;
pub mod capabilities;
pub mod cdi;
mod error;
pub mod finops;
pub mod finops_advice;
pub mod finops_reclaim;
pub mod launch_spec;
pub mod pressure;
pub mod provider_report;
pub mod regulate;
pub mod resource_advice;
pub mod run_host;
pub mod seccomp_profile;
pub mod sigproxy;
pub mod supervise;
pub mod usage;
pub mod volume_seed;
pub mod wake;
pub mod workload;
pub mod workload_view;

pub use error::{Error, Result};

use capabilities::{all_caps_mask, mask_from_names, resolve_cap_keep, CapSets};
use delonix_compute::{Container, KubeCgroupDriver, KubeCgroupParent, Mount};
use delonix_model::ports::StateRepository;
use delonix_model::records::Status;
use delonix_state::Store;

/// RFC3339 with nanosecond precision, for the *logging shim* (timestamped
/// container stdout). Deliberate local copy, to keep this crate's dependency
/// tree minimal — this helper is purely time formatting.
fn now_rfc3339_nano() -> String {
    fn rfc3339(secs: u64) -> String {
        let days = (secs / 86_400) as i64;
        let rem = secs % 86_400;
        let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = if m <= 2 { y + 1 } else { y };
        format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let base = rfc3339(now.as_secs());
    format!("{}.{:09}Z", &base[..base.len() - 1], now.subsec_nanos())
}

use nix::fcntl::{open, OFlag};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use nix::sched::{clone, setns, unshare, CloneFlags};
use nix::sys::signal::{kill, Signal};
use nix::sys::stat::Mode;
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::{chdir, execvp, fork, pivot_root, sethostname, ForkResult, Pid};

use seccompiler::{
    apply_filter, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule,
};

/// A *hook* invoked with the init PID, right after the container starts and before
/// any `waitpid`. Phase 3 uses it to configure the network (CNI-style).
pub type StartedHook<'a> = dyn Fn(i32) -> Result<()> + 'a;

fn syserr(context: &'static str) -> impl Fn(nix::Error) -> Error {
    move |e| Error::Syscall {
        context,
        message: e.to_string(),
    }
}

/// Phase profiler for the cold container-start path (`spawn`).
///
/// **Pure measurement — it changes no behavior.** Every entry point is a no-op
/// unless `DELONIX_PROFILE_SPAWN` is set in the environment, and the decision is
/// cached once (an atomic) so a disabled build pays nothing but a relaxed load
/// per `mark`. Nothing here touches the `clone`/`cg_sync` hot path: the marks
/// are placed in the PARENT's sequential orchestration only, between the
/// syscalls that already happen, and read only `Instant::now()`.
///
/// Why this exists: `docs/measured-comparison.md` measures ~91 ms of cold start
/// (rootless, `--net host`) end-to-end but cannot say WHERE those ms go. ADR-0095
/// says the warm/pooled plane must be designed on a measured profile, not a
/// guess. This emits one line per start, broken into the phases a reader cares
/// about: pre-clone setup (process/overlay prep in the parent), the `clone`
/// itself (namespaces), cgroup placement, the network hook, and the wait for the
/// child to finish shaping its mount namespace (overlay mount lives there).
///
/// `DELONIX_PROFILE_SPAWN=1` (or any value) prints the profile to stderr.
/// `DELONIX_PROFILE_SPAWN=<path>` ALSO appends one JSONL record per start to that
/// file (the path is detected by not being `1`/`true`/`yes`/`on`).
mod spawn_profile {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::Instant;

    // 0 = not yet decided, 1 = disabled, 2 = enabled. Cached once from the env.
    static STATE: AtomicU8 = AtomicU8::new(0);

    thread_local! {
        static MARKS: RefCell<Vec<(&'static str, Instant)>> = const { RefCell::new(Vec::new()) };
    }

    /// Whether profiling is on, deciding once from `DELONIX_PROFILE_SPAWN`.
    pub fn enabled() -> bool {
        match STATE.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => {
                let on = std::env::var_os("DELONIX_PROFILE_SPAWN").is_some();
                STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
                on
            }
        }
    }

    /// Start a fresh profile for one `spawn` call.
    pub fn begin() {
        if !enabled() {
            return;
        }
        MARKS.with(|m| {
            let mut v = m.borrow_mut();
            v.clear();
            v.push(("enter", Instant::now()));
        });
    }

    /// Stamp a phase boundary with a `'static` label.
    pub fn mark(label: &'static str) {
        if !enabled() {
            return;
        }
        MARKS.with(|m| m.borrow_mut().push((label, Instant::now())));
    }

    /// Emit the profile (stderr, and JSONL if the env var names a path) and reset.
    /// `container` names the run; `net_mode` records host vs isolated so the two
    /// can be compared as `docs/measured-comparison.md` asks.
    pub fn flush(container: &str, net_mode: &str) {
        if !enabled() {
            return;
        }
        MARKS.with(|m| {
            let marks = m.borrow();
            if marks.len() < 2 {
                return;
            }
            let t0 = marks[0].1;
            let total_us = marks[marks.len() - 1].1.duration_since(t0).as_micros();
            // Per-phase deltas between consecutive marks.
            let mut phases: Vec<(&'static str, u128)> = Vec::with_capacity(marks.len());
            for w in marks.windows(2) {
                phases.push((w[1].0, w[1].1.duration_since(w[0].1).as_micros()));
            }
            let human = phases
                .iter()
                .map(|(l, us)| format!("{l}={:.2}ms", *us as f64 / 1000.0))
                .collect::<Vec<_>>()
                .join(" ");
            eprintln!(
                "delonix spawn-profile [{container} net={net_mode}] total={:.2}ms | {human}",
                total_us as f64 / 1000.0
            );
            append_jsonl(&format!(
                "{{\"role\":\"parent\",\"container\":\"{container}\",\"net\":\"{net_mode}\",\"total_us\":{total_us},\"phases_us\":{{{}}}}}",
                phases_json(&phases)
            ));
        });
        MARKS.with(|m| m.borrow_mut().clear());
    }

    /// Emit the CHILD-side sub-profile of the `mounts` phase. Runs in the forked
    /// container init (a separate process), so it cannot flush through the parent;
    /// it prints to stderr and, when the env var names a path, appends its own
    /// JSONL record. `cid` ties it back to the parent line. This is what lets the
    /// ~87 ms `mounts` phase be split into `setup_rootfs` (overlay + pivot_root +
    /// /proc,/sys,/dev) and the confinement tail.
    pub fn child_flush(cid: &str) {
        if !enabled() {
            return;
        }
        MARKS.with(|m| {
            let marks = m.borrow();
            if marks.len() < 2 {
                return;
            }
            let t0 = marks[0].1;
            let total_us = marks[marks.len() - 1].1.duration_since(t0).as_micros();
            let mut phases: Vec<(&'static str, u128)> = Vec::with_capacity(marks.len());
            for w in marks.windows(2) {
                phases.push((w[1].0, w[1].1.duration_since(w[0].1).as_micros()));
            }
            let human = phases
                .iter()
                .map(|(l, us)| format!("{l}={:.2}ms", *us as f64 / 1000.0))
                .collect::<Vec<_>>()
                .join(" ");
            eprintln!(
                "delonix spawn-profile [{cid} CHILD mounts] total={:.2}ms | {human}",
                total_us as f64 / 1000.0
            );
            append_jsonl(&format!(
                "{{\"role\":\"child\",\"cid\":\"{cid}\",\"total_us\":{total_us},\"phases_us\":{{{}}}}}",
                phases_json(&phases)
            ));
        });
        MARKS.with(|m| m.borrow_mut().clear());
    }

    fn phases_json(phases: &[(&'static str, u128)]) -> String {
        phases
            .iter()
            .map(|(l, us)| format!("\"{l}\":{us}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    fn append_jsonl(record: &str) {
        if let Some(val) = std::env::var_os("DELONIX_PROFILE_SPAWN") {
            let s = val.to_string_lossy();
            if matches!(s.as_ref(), "1" | "true" | "yes" | "on" | "") {
                return; // a flag, not a path — stderr only
            }
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(s.as_ref())
            {
                let _ = f.write_all(record.as_bytes());
                let _ = f.write_all(b"\n");
            }
        }
    }
}

// `is_alive`, `proc_starttime` and `safe_to_signal` now live in
// `delonix-node`, alongside the host queries, with the `pid_starttime` they exist to
// hold — and so `delonix-vm` can use them without a SECOND copy of the
// PID-recycling rule. Re-exported: no caller of this crate changes.
pub use delonix_node::{is_alive, proc_starttime, safe_to_signal};

/// Short, stable reason code for WHY `safe_to_signal` failed — the two cases it
/// collapses into one bool. Precondition: only meaningful when `safe_to_signal(pid,
/// starttime)` is `false`; called right after that check fails, in `reconcile_status`.
pub fn crash_reason_of(pid: i32, _starttime: Option<u64>) -> &'static str {
    if !is_alive(pid) {
        "process_gone"
    } else {
        // is_alive was true, so safe_to_signal only failed because the starttime
        // didn't match: the kernel recycled the pid for an unrelated process.
        "pid_reused"
    }
}

/// `crash_reason` for a container the kernel's OOM killer took down.
pub const OOM_KILLED: &str = "oom_killed";

/// The `oom_kill` counter out of a cgroup v2 `memory.events` file's text.
fn parse_oom_kill(events: &str) -> Option<u64> {
    events.lines().find_map(|l| {
        let (key, value) = l.split_once(' ')?;
        (key == "oom_kill").then(|| value.trim().parse().ok())?
    })
}

/// How many times the OOM killer has fired INSIDE this cgroup.
///
/// `memory.events.local` first: the plain `memory.events` is hierarchical, and a
/// Kind node's leaf holds a whole systemd tree — one pod's OOM in there would
/// read as the NODE having been OOM-killed. The plain file is only the fallback
/// for a kernel without `.local` (< 5.2). `None` when neither is readable (no
/// memory controller, or the cgroup is already gone).
fn oom_kill_count(cgroup: &str) -> Option<u64> {
    ["memory.events.local", "memory.events"]
        .iter()
        .find_map(|f| std::fs::read_to_string(format!("{cgroup}/{f}")).ok())
        .and_then(|text| parse_oom_kill(&text))
}

/// Did THIS death come from the OOM killer?
///
/// Decided on the counter going UP across the wait, never on it being non-zero:
/// a leaf that survived an earlier run (a failed `rmdir`, a Kind node's leaf
/// reused on purpose) brings its old count along, and «> 0» would call a clean
/// `kill -9` an OOM. And only for a death that is a failure — a container whose
/// init exited 0 while a CHILD was OOM-killed did not die of it.
///
/// Why it has to be read here at all: the cgroup is removed right after the
/// wait, so the counter is gone by the time anyone else looks. Measured
/// (2026-09-15, `-m 48M tail /dev/zero`): `oom_kill 2` in `memory.events`, the
/// leaf gone 20 ms later, and the record left `Crashed` with `crash_reason: null`
/// — the CRI answering `Error` for what the kernel knew was an OOM.
fn died_of_oom(status: &Status, before: Option<u64>, after: Option<u64>) -> bool {
    let failed = matches!(status, Status::Crashed | Status::Failed(_));
    match (before, after) {
        (Some(b), Some(a)) => failed && a > b,
        (None, Some(a)) => failed && a > 0,
        _ => false,
    }
}

/// The counter to compare with once the container has ended: the one read while
/// its command was still held back.
///
/// Reading it when the wait begins is too late for a command that dies at once. The
/// kill can come first, the counter then reads the same on both sides, and a death
/// by OOM is recorded as a plain error (measured 2026-12-29, the CRI conformance
/// spec: `dd bs=20M` under 15 MiB was dead within 35 ms of the start). That late
/// reading only serves a container this process did not place in its cgroup.
fn oom_kills_before(container: &Container, cgroup: &str) -> Option<u64> {
    container
        .oom_kills_at_start
        .or_else(|| oom_kill_count(cgroup))
}

use delonix_node::now_unix;

fn wait_to_code(status: WaitStatus) -> i32 {
    match status {
        WaitStatus::Exited(_, code) => code,
        WaitStatus::Signaled(_, sig, _) => 128 + sig as i32,
        _ => -1,
    }
}

/// Waits for the grandchild (the exec'd process inside the container's PID
/// namespace), optionally with a deadline. Called ONLY from the MIDDLE process
/// of [`exec_with`] — the grandchild's DIRECT parent — so a timed-out kill is
/// also reaped here, with nothing orphaned to the container's PID 1. `None`
/// blocks forever (the `exec`/CRI default). On the deadline the process is
/// SIGKILLed and reaped, coming back as 137 (128+SIGKILL) — a failure by the
/// same rule as any non-zero, which is what a health probe that hangs IS.
///
/// The poll is WNOHANG + a 0.1s `nanosleep`, counted in tenths like the shell
/// deadline it replaces: a probe runs on an interval (default 30s), so a tenth-
/// second poll of a process that normally answers in milliseconds costs nothing
/// measurable and needs no signal plumbing (no SIGALRM handler, no second
/// process) in a child that must stay doing syscalls only after the `fork`.
fn wait_grandchild_deadline(child: nix::unistd::Pid, timeout_secs: Option<u64>) -> i32 {
    use nix::sys::wait::WaitPidFlag;
    let Some(secs) = timeout_secs else {
        return waitpid(child, None).map(wait_to_code).unwrap_or(-1);
    };
    let deadline_tenths = secs.saturating_mul(10);
    let mut tenths = 0u64;
    loop {
        match waitpid(child, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => {}
            Ok(status) => return wait_to_code(status),
            Err(_) => return -1,
        }
        if tenths >= deadline_tenths {
            // SAFETY: killing our OWN direct child by pid, then reaping it below —
            // no orphan, no zombie. 137 if the reap itself somehow fails.
            unsafe { libc::kill(child.as_raw(), libc::SIGKILL) };
            return waitpid(child, None).map(wait_to_code).unwrap_or(137);
        }
        let ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        // SAFETY: `nanosleep` with a valid timespec and a null remainder; EINTR
        // only shortens the sleep, which the tenths counter tolerates.
        unsafe { libc::nanosleep(&ts, std::ptr::null_mut()) };
        tenths += 1;
    }
}

/// Converts the `WaitStatus` into the correct terminal [`Status`]: exit 0 → Stopped,
/// exit ≠ 0 → Failed, killed by signal → Crashed.
fn wait_to_status(status: WaitStatus) -> Status {
    match status {
        WaitStatus::Exited(_, 0) => Status::Stopped,
        WaitStatus::Exited(_, code) => Status::Failed(code),
        WaitStatus::Signaled(..) => Status::Crashed,
        _ => Status::Crashed,
    }
}

// ----------------------------------------------------------------------------
// Create and run a container
// ----------------------------------------------------------------------------

/// A per-argument seccomp rule: the syscall matches (and is blocked) when
/// `(arg[index] & mask) == (value & mask)`.
fn rule_arg_masked(index: u8, mask: u64, value: u64) -> SeccompRule {
    SeccompRule::new(vec![SeccompCondition::new(
        index,
        SeccompCmpArgLen::Qword,
        SeccompCmpOp::MaskedEq(mask),
        value,
    )
    .expect("seccomp condition")])
    .expect("seccomp rule")
}

/// Installs a seccomp filter: blocks (with `EPERM`) the unconditional blacklist
/// PLUS per-argument rules that refine legitimate cases. Enables `no_new_privs`.
/// Loads the seccomp filter with `SECCOMP_FILTER_FLAG_LOG`: every DENIED syscall
/// (outside the allowlist) is **logged** to the kernel audit/dmesg — Falco-style
/// runtime detection (B12) — while still blocking it (still `EPERM`).
fn apply_filter_logged(prog: &seccompiler::BpfProgram) {
    const SET_MODE_FILTER: libc::c_ulong = 1;
    const FLAG_LOG: libc::c_ulong = 2;
    let fprog = libc::sock_fprog {
        len: prog.len() as u16,
        filter: prog.as_ptr() as *mut libc::sock_filter,
    };
    // SAFETY: `fprog` points to a valid BPF program; NO_NEW_PRIVS is already set.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            SET_MODE_FILTER,
            FLAG_LOG,
            &fprog as *const _,
        )
    };
    if rc != 0 {
        // last resort: apply without the log flag (security is preserved).
        let _ = apply_filter(prog);
    }
}

fn apply_seccomp(unconfined: bool, detect: bool, keep_privs: bool, profile: Option<&str>) {
    // A custom OCI profile REPLACES the built-in allowlist — it is the whole
    // point of passing one. Applied first and returned from: mixing the two
    // would enforce a policy neither the operator nor the engine wrote.
    if let Some(json) = profile {
        match seccomp_profile::parse(json).and_then(|(p, unknown)| {
            for u in &unknown {
                eprintln!(
                    "delonix: seccomp profile names '{u}', which this architecture does not have"
                );
            }
            seccomp_profile::compile(&p)
        }) {
            Ok(prog) => {
                let installed = if keep_privs {
                    install_filter_privileged(&prog).is_ok()
                } else {
                    apply_filter(&prog).is_ok()
                };
                if !installed {
                    eprintln!("delonix: failed to apply the seccomp profile; aborting");
                    // SAFETY: exits the container init; no destructors to run.
                    unsafe { libc::_exit(126) };
                }
            }
            Err(e) => {
                eprintln!("delonix: seccomp profile: {e}; aborting the container");
                // SAFETY: same.
                unsafe { libc::_exit(126) };
            }
        }
        return;
    }
    if unconfined {
        return; // `--security-opt seccomp=unconfined`: no filter (trusted use)
    }
    // ALLOWLIST (default-deny): only safe syscalls are permitted; everything
    // else — incl. FUTURE/unknown syscalls — returns EPERM. Docker model.
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for nr in allowed_syscalls() {
        rules.insert(nr, vec![]); // unconditional match -> on_match (Allow)
    }
    // `clone`: permit ONLY when it does NOT create a new USER namespace (prevents
    // escape via nested userns).
    rules.insert(
        libc::SYS_clone,
        vec![rule_arg_masked(0, libc::CLONE_NEWUSER as u64, 0)], // NEWUSER not set
    );
    // `personality`: permit only the personas that do not weaken the process's
    // own hardening. Docker's default profile restricts this syscall the same
    // way, and the reason is that `READ_IMPLIES_EXEC` (0x0400000) makes every
    // readable page executable — turning data the attacker controls into
    // shellcode-friendly memory — while `ADDR_NO_RANDOMIZE` (0x0040000) turns
    // ASLR off. Neither is an escape by itself; both remove a mitigation that
    // an exploit inside the container would otherwise have to defeat. The
    // allowed values are the ones a legitimate program actually asks for:
    // PER_LINUX (0), PER_LINUX32 (8), and the 0xffffffff query form.
    rules.insert(
        libc::SYS_personality,
        vec![
            rule_arg_masked(0, 0xffff_ffff, 0x0000_0000), // PER_LINUX
            rule_arg_masked(0, 0xffff_ffff, 0x0000_0008), // PER_LINUX32
            rule_arg_masked(0, 0xffff_ffff, 0xffff_ffff), // query, changes nothing
        ],
    );

    let arch = match std::env::consts::ARCH.try_into() {
        Ok(a) => a,
        Err(_) => {
            eprintln!("delonix: architecture without seccomp support; aborting the container");
            // SAFETY: `_exit` never returns and takes a plain integer; this is the container's
            // init, where skipping destructors and atexit handlers is the point.
            unsafe { libc::_exit(126) };
        }
    };

    // CRITICAL pre-filter: `clone3` → ENOSYS. The clone3 flags go in a pointer
    // (`struct clone_args`) and can NOT be inspected by classic seccomp,
    // so a clone3(CLONE_NEWUSER) would bypass the userns block above.
    // By returning ENOSYS we force glibc to fall back to `clone` (which IS filtered).
    // ENOSYS (ERRNO) takes precedence over the main filter's Allow, so it
    // wins even with clone3 still on the allowlist (needed for threads via clone).
    //
    // It is ALWAYS installed, **including in `detect`**: the `detect` mode tunes the *log*
    // of denied syscalls (FLAG_LOG on the main filter), it does NOT loosen the
    // confinement. If this pre-filter only ran with `!detect`, a container with
    // `--security-opt seccomp=detect` could `clone3(CLONE_NEWUSER)` and escape
    // via nested userns — exactly the hole the rest of the filter closes. The
    // userns attempt that results falls into the filtered `clone` (logged in the
    // main filter), so no detection is lost.
    let mut pre: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    pre.insert(libc::SYS_clone3, vec![]);
    if let Ok(pf) = SeccompFilter::new(
        pre,
        SeccompAction::Allow,                      // not matched: let it through
        SeccompAction::Errno(libc::ENOSYS as u32), // clone3 → ENOSYS
        arch,
    ) {
        if let Ok(pp) = TryInto::<seccompiler::BpfProgram>::try_into(pf) {
            // The clone3 pre-filter goes in through the SAME door as the main
            // one. Missing this is what made the first version of `keep_privs`
            // do nothing at all: this call runs first, and `apply_filter` sets
            // NO_NEW_PRIVS before the main filter ever gets a say.
            if keep_privs {
                // DF-1: the clone3 pre-filter must be installed EVEN when the
                // privileged (NNP-off) install is impossible. Without CAP_SYS_ADMIN
                // `install_filter_privileged` fails; the old code discarded that
                // error (`let _ =`) and never reinstalled, so a
                // `no_new_privs:false` container lacking CAP_SYS_ADMIN silently
                // lost `clone3 → ENOSYS` and could `clone3(CLONE_NEWUSER)` to escape
                // via a nested user namespace. Fall back to the NNP-on install —
                // the same trade-off the MAIN filter below already makes ("a
                // stricter NNP than asked for" beats "no confinement").
                if install_filter_privileged(&pp).is_err() {
                    let _ = apply_filter(&pp);
                }
            } else {
                let _ = apply_filter(&pp);
            }
        }
    }

    let prog: seccompiler::BpfProgram = match SeccompFilter::new(
        rules,
        SeccompAction::Errno(libc::EPERM as u32), // by default (not matched): EPERM
        SeccompAction::Allow,                     // matched (on the allowlist): permit
        arch,
    )
    .and_then(|f| f.try_into())
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("delonix: failed to build the seccomp filter: {e}; aborting");
            // SAFETY: `_exit` never returns and takes a plain integer; this is the container's
            // init, where skipping destructors and atexit handlers is the point.
            unsafe { libc::_exit(126) };
        }
    };
    if detect {
        apply_filter_logged(&prog); // B12: logs denied syscalls
    } else if keep_privs {
        // The caller asked for NO_NEW_PRIVS to stay OFF, and `seccompiler`'s
        // `apply_filter` turns it on unconditionally (lib.rs:347) — it has to,
        // because the kernel only lets an UNPRIVILEGED process install a filter
        // when NNP is set. With CAP_SYS_ADMIN that requirement does not apply,
        // so the same program goes in through the raw syscall and NNP is left
        // alone. This is what libseccomp's `SCMP_FLTATR_CTL_NNP=0` does, and it
        // is why this branch has to run BEFORE the capabilities are dropped.
        //
        // FALLS BACK rather than aborting. CAP_SYS_ADMIN is not there on every
        // path — a container joining a pod inherits the holder's user namespace
        // and does not necessarily have it — and the first version of this
        // branch exited 126 in exactly that case, taking twelve unrelated specs
        // down with it. Between "no filter", "no container" and "the filter,
        // plus a stricter NNP than asked for", the last is the only one that is
        // both safe and useful. It says so out loud.
        if let Err(e) = install_filter_privileged(&prog) {
            eprintln!(
                "delonix: could not keep NO_NEW_PRIVS off with a seccomp filter ({e}); \
applying the filter WITH NO_NEW_PRIVS instead"
            );
            if let Err(e2) = apply_filter(&prog) {
                eprintln!("delonix: failed to apply seccomp: {e2}; aborting the container");
                // SAFETY: `_exit` never returns and takes a plain integer; this is the
                // container's init, where skipping destructors and atexit handlers is the
                // point.
                unsafe { libc::_exit(126) };
            }
        }
    } else if let Err(e) = apply_filter(&prog) {
        eprintln!("delonix: failed to apply seccomp: {e}; aborting the container");
        // SAFETY: `_exit` never returns and takes a plain integer; this is the container's
        // init, where skipping destructors and atexit handlers is the point.
        unsafe { libc::_exit(126) };
    }
}

/// Installs a BPF program with `seccomp(SECCOMP_SET_MODE_FILTER)` directly,
/// WITHOUT touching `PR_SET_NO_NEW_PRIVS`.
///
/// Only valid while the caller still holds CAP_SYS_ADMIN in its user namespace —
/// that is the whole point: it is the one way to have a seccomp filter and no
/// NO_NEW_PRIVS at the same time. Anywhere else it fails with EACCES, which is
/// the honest outcome rather than a container that silently runs unfiltered.
fn install_filter_privileged(prog: &seccompiler::BpfProgram) -> std::result::Result<(), String> {
    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const seccompiler::sock_filter,
    }
    const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;
    let len = u16::try_from(prog.len()).map_err(|_| "filter too long".to_string())?;
    let fprog = SockFprog {
        len,
        filter: prog.as_ptr(),
    };
    // SAFETY: `fprog` describes a live, correctly sized BPF program owned by the
    // caller for the duration of this call; the syscall reads it and returns.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            SECCOMP_SET_MODE_FILTER,
            0 as libc::c_ulong,
            &fprog as *const SockFprog,
        )
    };
    if rc != 0 {
        return Err(format!(
            "seccomp(SET_MODE_FILTER) without NO_NEW_PRIVS needs CAP_SYS_ADMIN: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// `fchmodat2` (Linux 6.6): `fchmodat` with a working `flags` argument. glibc
/// 2.39 and musl 1.2.5 call it first for `fchmodat(…, AT_SYMLINK_NOFOLLOW)` and
/// fall back only on ENOSYS, so a filter that answers EPERM makes the call
/// fail. Measured: GNU tar 1.35 could not set the mode of any directory it
/// extracted (`Cannot change mode to rwxr-xr-x: Operation not permitted`, 579
/// times for the PHP source), which broke `docker-php-ext-install` and every
/// other build-from-source step in a container. It grants nothing `fchmodat`
/// does not, and Docker's default profile allows it.
///
/// A literal because the `libc` crate does not name it on every architecture
/// this crate builds for; syscalls added since Linux 5.x share one number
/// across architectures.
const SYS_FCHMODAT2: i64 = 452;

/// Allowlist of safe syscalls (based on Docker's default profile, for
/// x86_64). `clone` is handled separately (conditional). The dangerous ones (mount, ptrace,
/// bpf, kexec, init_module, setns, unshare, …) are LEFT OUT = denied.
fn allowed_syscalls() -> Vec<i64> {
    use libc::*;
    // PORTABLE allowlist (exists on x86_64 and aarch64). The legacy syscalls
    // that only exist on x86_64 (old open/stat/fork/*at…) are added
    // conditionally — on aarch64 the `*at`/`clone` variants are used.
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
    let mut v: Vec<i64> = vec![
        // files / FS
        SYS_read,
        SYS_write,
        SYS_openat,
        SYS_close,
        SYS_close_range,
        SYS_fstat,
        SYS_newfstatat,
        SYS_statx,
        SYS_ppoll,
        SYS_lseek,
        SYS_pread64,
        SYS_pwrite64,
        SYS_readv,
        SYS_writev,
        SYS_preadv,
        SYS_pwritev,
        SYS_preadv2,
        SYS_pwritev2,
        SYS_faccessat,
        SYS_faccessat2,
        SYS_dup,
        SYS_dup3,
        SYS_pipe2,
        SYS_fcntl,
        SYS_flock,
        SYS_fsync,
        SYS_fdatasync,
        SYS_truncate,
        SYS_ftruncate,
        SYS_getdents64,
        SYS_getcwd,
        SYS_chdir,
        SYS_fchdir,
        SYS_renameat,
        SYS_renameat2,
        SYS_mkdirat,
        SYS_linkat,
        SYS_unlinkat,
        SYS_symlinkat,
        SYS_readlinkat,
        SYS_fchmod,
        SYS_fchmodat,
        SYS_FCHMODAT2,
        SYS_fchown,
        SYS_fchownat,
        SYS_umask,
        SYS_utimensat,
        SYS_statfs,
        SYS_fstatfs,
        SYS_sync,
        SYS_syncfs,
        SYS_sync_file_range,
        SYS_fallocate,
        SYS_readahead,
        SYS_openat2,
        SYS_mknodat,
        SYS_splice,
        SYS_tee,
        SYS_vmsplice,
        SYS_copy_file_range,
        // Both exist on x86_64 AND aarch64, so they belong here and not in
        // the x86_64-only extension below. They were in that extension, which
        // on arm64 means simply ABSENT — and absent is denied, with this
        // engine's default action of EPERM. Measured on an Apple Silicon host
        // on 2026-11-30, nginx inside a container:
        //
        //     [alert] sendfile() failed (1: Operation not permitted) while
        //             sending response to client
        //
        // The client gets HTTP 200, a correct `Content-Length`, and ZERO
        // bytes of body. Every static file server takes that path — nginx,
        // Apache, Go's `http.ServeFile`, Java's `transferTo` — so it broke
        // silently on every arm64 host: Apple Silicon, Graviton, Ampere,
        // Raspberry Pi.
        SYS_sendfile,
        SYS_fadvise64,
        // xattr
        SYS_getxattr,
        SYS_lgetxattr,
        SYS_fgetxattr,
        SYS_setxattr,
        SYS_lsetxattr,
        SYS_fsetxattr,
        SYS_listxattr,
        SYS_llistxattr,
        SYS_flistxattr,
        SYS_removexattr,
        SYS_lremovexattr,
        SYS_fremovexattr,
        // memory
        SYS_mmap,
        SYS_munmap,
        SYS_mprotect,
        SYS_mremap,
        SYS_msync,
        SYS_mincore,
        SYS_madvise,
        SYS_brk,
        SYS_mlock,
        SYS_munlock,
        SYS_mlockall,
        SYS_munlockall,
        SYS_mlock2,
        SYS_memfd_create,
        SYS_membarrier,
        // processes / threads
        SYS_clone3,
        SYS_execve,
        SYS_execveat,
        SYS_exit,
        SYS_exit_group,
        SYS_wait4,
        SYS_waitid,
        SYS_kill,
        SYS_tgkill,
        SYS_tkill,
        SYS_getpid,
        SYS_getppid,
        SYS_gettid,
        SYS_set_tid_address,
        SYS_set_robust_list,
        SYS_get_robust_list,
        SYS_rseq,
        SYS_futex,
        SYS_prctl,
        SYS_personality,
        SYS_getrandom,
        SYS_uname,
        SYS_sysinfo,
        SYS_getcpu,
        SYS_capget,
        SYS_capset,
        // `seccomp(2)` — lets the payload sandbox ITSELF (nested seccomp).
        //
        // Allowing it grants no privilege. `seccomp(SECCOMP_SET_MODE_FILTER)`
        // requires either `CAP_SYS_ADMIN` or `no_new_privs`, and we set
        // `no_new_privs` before installing our own filter — so the only thing a
        // container can do with this syscall is restrict itself FURTHER. A filter
        // can never be relaxed once loaded: the kernel ANDs them, taking the most
        // restrictive answer. Docker, podman and containerd all allow it in their
        // default profiles for exactly this reason.
        //
        // Leaving it out was a gap, not hardening, and it broke real workloads
        // that sandbox themselves. Found live on 2026-08-17: the SonarQube preset
        // could not start, because its embedded Elasticsearch 8.14 installs a
        // system call filter of its own and treats the failure as a fatal
        // bootstrap check —
        //
        //   bootstrap check failure [1] of [1]: system call filters failed to
        //   install; check the logs and fix your configuration
        //
        // — exiting 78. Measured: with `--security-opt seccomp=unconfined` the
        // same image reached `Process[es] is up` and went on to boot the web
        // server; with the default allowlist it died every time. The same class of
        // payload (Chrome/Electron renderers, systemd-nspawn, other JVM search
        // engines) hit the same wall.
        SYS_seccomp,
        // ids / credentials (no extra privilege — NO_NEW_PRIVS+caps already limit)
        SYS_getuid,
        SYS_geteuid,
        SYS_getgid,
        SYS_getegid,
        SYS_setuid,
        SYS_setgid,
        SYS_setreuid,
        SYS_setregid,
        SYS_setresuid,
        SYS_setresgid,
        SYS_getresuid,
        SYS_getresgid,
        SYS_setfsuid,
        SYS_setfsgid,
        SYS_getgroups,
        SYS_setgroups,
        SYS_getpgid,
        SYS_setpgid,
        SYS_getsid,
        SYS_setsid,
        SYS_getpriority,
        SYS_setpriority,
        // limits / scheduling
        SYS_getrlimit,
        SYS_setrlimit,
        SYS_prlimit64,
        SYS_getrusage,
        SYS_sched_yield,
        SYS_sched_getaffinity,
        SYS_sched_setaffinity,
        SYS_sched_getparam,
        SYS_sched_setparam,
        SYS_sched_getscheduler,
        SYS_sched_setscheduler,
        SYS_sched_get_priority_max,
        SYS_sched_get_priority_min,
        SYS_sched_rr_get_interval,
        // signals
        SYS_rt_sigaction,
        SYS_rt_sigprocmask,
        SYS_rt_sigpending,
        SYS_rt_sigtimedwait,
        SYS_rt_sigqueueinfo,
        SYS_rt_sigreturn,
        SYS_rt_sigsuspend,
        SYS_sigaltstack,
        SYS_signalfd4,
        SYS_restart_syscall,
        // time / timers
        SYS_nanosleep,
        SYS_clock_nanosleep,
        SYS_clock_gettime,
        SYS_clock_getres,
        SYS_gettimeofday,
        SYS_times,
        SYS_timer_create,
        SYS_timer_settime,
        SYS_timer_gettime,
        SYS_timer_getoverrun,
        SYS_timer_delete,
        SYS_timerfd_create,
        SYS_timerfd_settime,
        SYS_timerfd_gettime,
        SYS_getitimer,
        SYS_setitimer,
        // epoll / eventfd / inotify
        SYS_pselect6,
        SYS_epoll_create1,
        SYS_epoll_ctl,
        SYS_epoll_pwait,
        SYS_eventfd2,
        SYS_inotify_init1,
        SYS_inotify_add_watch,
        SYS_inotify_rm_watch,
        // classic AIO (libaio) — nginx & co use it; Docker permits it by
        // default. (io_uring is LEFT OUT, as in Docker, being more sensitive.)
        SYS_io_setup,
        SYS_io_destroy,
        SYS_io_getevents,
        SYS_io_submit,
        SYS_io_cancel,
        // network
        SYS_socket,
        SYS_socketpair,
        SYS_bind,
        SYS_listen,
        SYS_accept,
        SYS_accept4,
        SYS_connect,
        SYS_getsockname,
        SYS_getpeername,
        SYS_sendto,
        SYS_recvfrom,
        SYS_sendmsg,
        SYS_recvmsg,
        SYS_sendmmsg,
        SYS_recvmmsg,
        SYS_shutdown,
        SYS_setsockopt,
        SYS_getsockopt,
        // IPC (System V + POSIX mq)
        SYS_shmget,
        SYS_shmat,
        SYS_shmdt,
        SYS_shmctl,
        SYS_semget,
        SYS_semop,
        SYS_semctl,
        SYS_semtimedop,
        SYS_msgget,
        SYS_msgsnd,
        SYS_msgrcv,
        SYS_msgctl,
        SYS_mq_open,
        SYS_mq_unlink,
        SYS_mq_timedsend,
        SYS_mq_timedreceive,
        SYS_mq_notify,
        SYS_mq_getsetattr,
        // ioctl
        SYS_ioctl,
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend_from_slice(&[
        SYS_access,
        SYS_alarm,
        SYS_arch_prctl,
        SYS_chmod,
        SYS_chown,
        SYS_dup2,
        SYS_epoll_create,
        SYS_epoll_wait,
        SYS_eventfd,
        SYS_fork,
        SYS_futimesat,
        SYS_getdents,
        SYS_getpgrp,
        SYS_inotify_init,
        SYS_lchown,
        SYS_link,
        SYS_lstat,
        SYS_mkdir,
        SYS_mknod,
        SYS_open,
        SYS_pause,
        SYS_pipe,
        SYS_poll,
        SYS_readlink,
        SYS_rename,
        SYS_rmdir,
        SYS_select,
        SYS_signalfd,
        SYS_stat,
        SYS_symlink,
        SYS_time,
        SYS_unlink,
        SYS_utime,
        SYS_utimes,
        SYS_vfork,
    ]);
    v
}

/// This engine's own syscall allowlist, rendered as NAMES instead of numbers.
///
/// The engine enforces its policy numerically (`allowed_syscalls` → seccompiler
/// BPF, never a names table). But an exported OCI bundle (`image export`) is run
/// by `runc`/`crun`, which take the policy as an OCI seccomp JSON keyed by NAME.
/// This resolves each allowed number back to its name (via the same table
/// `syscall_number` uses) so the exported bundle can carry the SAME allowlist the
/// engine itself enforces — no drift, no vendored upstream profile. A number with
/// no name in the table is skipped (and would be a table gap, not a policy gap).
/// Sorted and de-duplicated for a stable, reviewable profile.
pub fn allowed_syscall_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = allowed_syscalls()
        .into_iter()
        .filter_map(seccomp_profile::syscall_name)
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Enables `NO_NEW_PRIVS`: an `execve` never gains privileges (nullifies setuid/
/// setgid/file capabilities). Key defense against escalation — always active.
fn set_no_new_privs() {
    // SAFETY: simple prctl; idempotent; does not fail on supported kernels.
    unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    }
}

/// KRN-0004 (fatia 1): a BEST-EFFORT Landlock filesystem sandbox for the
/// container process, applied after `pivot_root` so every path is already the
/// container's own. Runs on the NO_NEW_PRIVS path, before seccomp.
///
/// Policy: read+execute the whole rootfs (`/`), and WRITE only where a container
/// legitimately writes — tmpfs (`/tmp`, `/run`, `/dev`, `/proc`, `/sys`) and each
/// read-write bind mount. For a `--read-only` container this denies exactly what
/// the rootfs remount already denied, so a well-behaved workload sees no change;
/// the kernel now enforces it too (defence in depth).
///
/// NEVER fatal. On a kernel without Landlock (< 5.13) or with the LSM disabled,
/// `CompatLevel::BestEffort` (the crate default) leaves the ruleset NotEnforced
/// and we carry on — a sandbox that could not be installed must not become a
/// reason to refuse an otherwise-valid container. Compare `apply_apparmor`,
/// which IS fatal, because there confinement was explicitly requested.
fn apply_landlock(mounts: &[Mount], tmpfs: &[String]) {
    use landlock::{
        Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr, ABI,
    };
    // ABI::V3 is what a recent kernel speaks; BestEffort downgrades cleanly to
    // whatever the running kernel actually supports (or to no-op).
    let abi = ABI::V3;
    let read_only = AccessFs::from_read(abi);
    let read_write = AccessFs::from_all(abi);

    // Paths that are always writable inside a container: the kernel/tmpfs mounts
    // set up before us, every `--tmpfs` the user asked for, and every read-write
    // bind. Missing paths are skipped (best-effort), the same tolerance
    // `apply_masked_paths` shows. The `--tmpfs` list MUST be here or the sandbox
    // would deny a tmpfs the container legitimately mounted rw.
    let mut writable: Vec<&str> = vec!["/tmp", "/run", "/dev", "/proc", "/sys", "/var/tmp"];
    for t in tmpfs {
        writable.push(t.as_str());
    }
    for m in mounts.iter().filter(|m| !m.readonly) {
        writable.push(m.target.as_str());
    }

    let add_rules =
        |rs: landlock::RulesetCreated| -> std::result::Result<_, landlock::RulesetError> {
            // `/` read+execute; the writable set read+write. `PathFd::new` opens with
            // O_PATH and fails on a path that does not exist — tolerated per path.
            let mut rs = rs;
            if let Ok(fd) = PathFd::new("/") {
                rs = rs.add_rule(PathBeneath::new(fd, read_only))?;
            }
            for p in &writable {
                if let Ok(fd) = PathFd::new(p) {
                    rs = rs.add_rule(PathBeneath::new(fd, read_write))?;
                }
            }
            Ok(rs)
        };

    let outcome = Ruleset::default()
        .handle_access(read_write)
        .and_then(|rs| rs.create())
        .and_then(add_rules)
        .and_then(|rs| rs.restrict_self());
    match outcome {
        Ok(status) => {
            // `RulesetStatus::NotEnforced` is the "old kernel" case — informative,
            // not an error.
            if matches!(status.ruleset, landlock::RulesetStatus::NotEnforced) {
                eprintln!("delonix: landlock not enforced (kernel without Landlock support)");
            }
        }
        Err(e) => eprintln!("delonix: landlock best-effort setup failed ({e}); continuing"),
    }
}

/// Becomes `uid`/`gid` (with `groups`) WITHOUT losing the capability sets, so
/// the confinement that follows can still narrow them.
///
/// `PR_SET_KEEPCAPS` keeps the PERMITTED set across `setuid` from 0; the kernel
/// still clears the EFFECTIVE set, which is then raised back to the permitted
/// one — `drop_capabilities` needs CAP_SETPCAP to shrink the bounding set, and
/// the NNP-off seccomp path needs CAP_SYS_ADMIN. KEEPCAPS does not survive the
/// `execve`. setgid BEFORE setuid (after setuid the group can no longer change).
fn switch_user_keeping_caps(
    uid: u32,
    gid: u32,
    groups: &[u32],
    warn_groups: bool,
) -> std::result::Result<(), String> {
    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    // SAFETY: plain prctl/setgroups/setgid/setuid on our own credentials, and
    // capget/capset with a valid v3 header and 2 data structs.
    unsafe {
        if libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0) != 0 {
            return Err(format!(
                "PR_SET_KEEPCAPS failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if libc::setgroups(groups.len(), groups.as_ptr()) != 0 && warn_groups {
            eprintln!(
                "delonix: setgroups({groups:?}) failed — are the gids inside the mapped range?"
            );
        }
        if libc::setgid(gid) != 0 {
            return Err(format!(
                "setgid({gid}) failed: {} — is the gid inside the mapped range?",
                std::io::Error::last_os_error()
            ));
        }
        if libc::setuid(uid) != 0 {
            return Err(format!(
                "setuid({uid}) failed: {} — is the uid inside the mapped range (subuid)?",
                std::io::Error::last_os_error()
            ));
        }
        let hdr = CapHeader {
            version: 0x2008_0522, // _LINUX_CAPABILITY_VERSION_3
            pid: 0,
        };
        let mut data = [CapData::default(); 2];
        if libc::syscall(libc::SYS_capget, &hdr as *const _, data.as_mut_ptr()) != 0 {
            return Err(format!(
                "capget failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        for d in &mut data {
            d.effective = d.permitted;
        }
        if libc::syscall(libc::SYS_capset, &hdr as *const _, data.as_ptr()) != 0 {
            return Err(format!(
                "capset failed: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

/// Installs the five OCI capability sets on the current thread. Without this,
/// the container's root is the REAL host root (can load modules, reboot the
/// machine, create device nodes for the host disk, etc.).
///
/// The order is dictated by the kernel's own rules:
///  1. Drop the bounding set first (needs `CAP_SETPCAP` in the still-full
///     effective set) so a cap outside it cannot be reacquired via setuid/exec.
///  2. `capset` the effective/permitted/inheritable triple. Inheritable is no
///     longer forced to zero: an ambient cap MUST be in both permitted and
///     inheritable before it can be raised.
///  3. Clear the ambient set and RAISE each requested ambient cap — the only
///     mechanism that lets a capability survive an `execve` into a
///     non-privileged program, which is exactly what the OCI ambient set means.
///
/// For the docker/CRI single-mask model (`CapSets::from_keep`) steps 2–3
/// degenerate to the previous behaviour (inheritable 0, no ambient raised), so
/// that path is byte-for-byte unchanged.
fn drop_capabilities(caps: &CapSets) {
    // 1) bounding set.
    for cap in 0..64i64 {
        if (caps.bounding >> cap) & 1 == 0 {
            // SAFETY: prctl is safe; nonexistent caps return EINVAL (ignored).
            unsafe {
                libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0);
            }
        }
    }
    // 2) effective/permitted/inheritable via capset.
    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let hdr = CapHeader {
        version: 0x2008_0522, // _LINUX_CAPABILITY_VERSION_3
        pid: 0,               // the thread itself
    };
    let split = |m: u64| ((m & 0xffff_ffff) as u32, (m >> 32) as u32);
    let (eff_lo, eff_hi) = split(caps.effective);
    let (prm_lo, prm_hi) = split(caps.permitted);
    let (inh_lo, inh_hi) = split(caps.inheritable);
    let data = [
        CapData {
            effective: eff_lo,
            permitted: prm_lo,
            inheritable: inh_lo,
        },
        CapData {
            effective: eff_hi,
            permitted: prm_hi,
            inheritable: inh_hi,
        },
    ];
    // SAFETY: capset with a valid v3 header and 2 data structs; reducing one's
    // own caps to a subset of the current permitted set is always permitted,
    // and at this point (before the execve) the thread still holds the full
    // permitted set it was created with.
    unsafe {
        libc::syscall(libc::SYS_capset, &hdr as *const _, data.as_ptr());
    }
    // 3) ambient set: clear all, then raise each requested one. A raise needs
    //    the cap present in BOTH permitted and inheritable (set in step 2);
    //    `oci-runtime` refuses a bundle whose ambient is not a subset of their
    //    intersection, so every raise here is expected to succeed. Best-effort
    //    on an old kernel that lacks PR_CAP_AMBIENT (pre-4.3): the raises become
    //    no-ops and `verify_confinement` still holds the bounding ceiling.
    const PR_CAP_AMBIENT: libc::c_int = 47;
    const PR_CAP_AMBIENT_RAISE: libc::c_ulong = 2;
    const PR_CAP_AMBIENT_CLEAR_ALL: libc::c_ulong = 4;
    // SAFETY: prctl with the ambient subfunctions; unknown values/caps return
    // EINVAL, which is ignored (the set simply stays unraised).
    unsafe {
        libc::prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0);
    }
    for cap in 0..64u64 {
        if (caps.ambient >> cap) & 1 == 1 {
            // SAFETY: as above; raising a cap already in permitted∩inheritable.
            unsafe {
                libc::prctl(
                    PR_CAP_AMBIENT,
                    PR_CAP_AMBIENT_RAISE,
                    cap as libc::c_ulong,
                    0,
                    0,
                );
            }
        }
    }
}

/// Decides whether the confinement REALLY took effect, from the fields read from
/// `/proc/self/status`. Pure logic (testable): requires `NO_NEW_PRIVS` when it was
/// requested, seccomp in
/// filter mode (2) when expected, and NO capability outside `cap_keep` in the
/// bounding set nor in the effective set. The inheritable (`CapInh`) and ambient
/// (`CapAmb`) sets must be EMPTY: the drop zeroes inheritable and never raises
/// ambient, so a non-zero value there is a cap that would survive the `execve`
/// into an unprivileged binary — exactly what the drop is meant to prevent.
/// `CapBnd`/`CapEff`/`CapInh`/`CapAmb` absent = unverifiable = error (fail-closed).
// The four capability sets plus the three policy flags are each a distinct
// `/proc/self/status` field; bundling them into a struct would only move the
// argument list to the call site without making the check clearer.
#[allow(clippy::too_many_arguments)]
fn confinement_ok(
    no_new_privs: Option<u32>,
    seccomp_mode: Option<u32>,
    cap_bnd: Option<u64>,
    cap_eff: Option<u64>,
    cap_inh: Option<u64>,
    cap_amb: Option<u64>,
    seccomp_expected: bool,
    cap_keep: u64,
    nnp_expected: bool,
) -> std::result::Result<(), String> {
    // Only assert what was ASKED for. The check used to demand NO_NEW_PRIVS
    // unconditionally, which was right while the engine always set it — the day a
    // caller could turn it off (the CRI's `no_new_privs: false`, which the
    // kubelet owns), the verifier started aborting those containers with 126.
    // A fail-closed check has to verify the requested policy, not a fixed one,
    // or it becomes a second policy nobody declared.
    if nnp_expected && no_new_privs != Some(1) {
        return Err(format!("NO_NEW_PRIVS inactive ({no_new_privs:?})"));
    }
    // 2 = SECCOMP_MODE_FILTER. (`detect` also applies a filter → mode 2.)
    if seccomp_expected && seccomp_mode != Some(2) {
        return Err(format!(
            "seccomp is not in filter mode (Seccomp={seccomp_mode:?})"
        ));
    }
    let bnd = cap_bnd.ok_or_else(|| "CapBnd missing from /proc/self/status".to_string())?;
    let eff = cap_eff.ok_or_else(|| "CapEff missing from /proc/self/status".to_string())?;
    let inh = cap_inh.ok_or_else(|| "CapInh missing from /proc/self/status".to_string())?;
    let amb = cap_amb.ok_or_else(|| "CapAmb missing from /proc/self/status".to_string())?;
    let extra_bnd = bnd & !cap_keep;
    let extra_eff = eff & !cap_keep;
    if extra_bnd != 0 || extra_eff != 0 {
        return Err(format!(
            "capabilities outside the allowlist persist (bnd_extra={extra_bnd:#x} eff_extra={extra_eff:#x})"
        ));
    }
    // Inheritable and ambient must be empty: unlike bounding/effective, there is
    // no allowlist here — the drop zeroes inheritable and leaves ambient clear,
    // so ANY bit set is a capability that would cross the `execve`.
    if inh != 0 || amb != 0 {
        return Err(format!(
            "inheritable/ambient capabilities persist (inh={inh:#x} amb={amb:#x})"
        ));
    }
    Ok(())
}

/// FAIL-CLOSED: reads `/proc/self/status` and confirms that `no_new_privs`, seccomp and the
/// cap drop REALLY took effect before the `execve`. Each of these controls
/// can fail silently (capset/prctl/seccomp are, in part, best-effort); a
/// security control that fails OPEN is worse than none, because it gives false
/// confidence. If the check fails, `container_init`/`exec` aborts. Explicit opt-out
/// by the OPERATOR (not the container, whose env has not yet been applied):
/// `DELONIX_INSECURE_BESTEFFORT=1`.
fn verify_confinement(
    seccomp_expected: bool,
    cap_keep: u64,
    nnp_expected: bool,
) -> std::result::Result<(), String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("/proc/self/status unreadable: {e}"))?;
    let (mut nnp, mut sec, mut bnd, mut eff, mut inh, mut amb) =
        (None, None, None, None, None, None);
    for line in status.lines() {
        if let Some(v) = line.strip_prefix("NoNewPrivs:") {
            nnp = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix("Seccomp:") {
            sec = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix("CapBnd:") {
            bnd = u64::from_str_radix(v.trim(), 16).ok();
        } else if let Some(v) = line.strip_prefix("CapEff:") {
            eff = u64::from_str_radix(v.trim(), 16).ok();
        } else if let Some(v) = line.strip_prefix("CapInh:") {
            inh = u64::from_str_radix(v.trim(), 16).ok();
        } else if let Some(v) = line.strip_prefix("CapAmb:") {
            amb = u64::from_str_radix(v.trim(), 16).ok();
        }
    }
    confinement_ok(
        nnp,
        sec,
        bnd,
        eff,
        inh,
        amb,
        seccomp_expected,
        cap_keep,
        nnp_expected,
    )
}

/// Did the operator turn off the fail-closed checks? (ENGINE variable, read before
/// `apply_env` clears the environment — a container cannot forge it.)
fn insecure_besteffort() -> bool {
    std::env::var_os("DELONIX_INSECURE_BESTEFFORT").is_some()
}

/// Detaches the terminal stdio in detached mode. `stdin` goes to `in_fd` (the
/// read end of the attach endpoint's pipe) if given, otherwise to
/// `/dev/null`; `stdout`/`stderr` go to `out_fd` (the write end of the *logging
/// shim* pipe) if given, otherwise to `/dev/null`.
///
/// Without this, whoever invoked `$(delonix run -d ...)` would block until the
/// container closed its stdout — that is, until it terminated.
fn detach_stdio(
    in_fd: Option<i32>,
    out_fd: Option<i32>,
    err_fd: Option<i32>,
) -> std::result::Result<(), String> {
    // SAFETY: direct FFI; duplicates the standard descriptors. A failing `dup2`
    // is fail-closed: a container whose stdout did NOT land on the log pipe would
    // run detached with its output going nowhere (or to a stale fd) and no `logs`.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        let input = in_fd.unwrap_or(null);
        if input >= 0 && libc::dup2(input, 0) < 0 {
            return Err("dup2(-> stdin) failed".into());
        }
        let out = out_fd.unwrap_or(null);
        // `err_fd` absent = the historical behaviour, both streams down the same
        // pipe. It is what the non-CRI log format wants (no stream tag, and two
        // pipes would just interleave worse). The CRI format DOES carry the tag,
        // and merging there made every line claim to be `stdout` — see `log_shim`.
        let err = err_fd.or(out_fd).unwrap_or(null);
        if out >= 0 && libc::dup2(out, 1) < 0 {
            return Err("dup2(log pipe -> stdout) failed".into());
        }
        if err >= 0 && libc::dup2(err, 2) < 0 {
            return Err("dup2(log pipe -> stderr) failed".into());
        }
        if null > 2 {
            libc::close(null);
        }
        // the original pipe ends are no longer needed (they were dup'd into 1/2).
        for fd in [out_fd, err_fd].into_iter().flatten() {
            if fd > 2 {
                libc::close(fd);
            }
        }
    }
    Ok(())
}

/// The foreground sibling of [`detach_stdio`]: stdout/stderr go down the log
/// pipes (the shim echoes them back to the operator's terminal), but stdin
/// stays the operator's — a foreground run keeps reading from where it always
/// did. No-op without a stdout pipe. This is what gives a run WITHOUT `-d` a
/// `container logs` history (Docker/Podman parity): before it, a foreground
/// container wrote straight to the terminal and the log file simply never
/// existed (seen live: `logs -f` on a foreground nginx → ENOENT).
/// Points fd 0 at `/dev/null` (a foreground run without `-i`). Fail-closed: a
/// container meant to have no stdin must not silently keep the operator's.
fn null_stdin() -> std::result::Result<(), String> {
    // SAFETY: direct FFI on our own descriptors; `null` is closed unless it
    // already is fd 0.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
        if null < 0 {
            return Err("open(/dev/null) failed".into());
        }
        if null != 0 {
            let rc = libc::dup2(null, 0);
            libc::close(null);
            if rc < 0 {
                return Err("dup2(/dev/null -> stdin) failed".into());
            }
        }
    }
    Ok(())
}

fn attach_log_stdio(out_fd: Option<i32>, err_fd: Option<i32>) -> std::result::Result<(), String> {
    let Some(out) = out_fd else { return Ok(()) };
    // SAFETY: direct FFI; duplicates our own just-created pipe ends onto 1/2. A
    // failing `dup2` is fail-closed: the foreground container's `logs` history
    // depends on 1/2 pointing at the pipe, so a silent miss would lose it.
    unsafe {
        if libc::dup2(out, 1) < 0 {
            return Err("dup2(log pipe -> stdout) failed".into());
        }
        // Absent stderr pipe = both streams down the stdout pipe, the same
        // merge `detach_stdio` documents.
        if libc::dup2(err_fd.unwrap_or(out), 2) < 0 {
            return Err("dup2(log pipe -> stderr) failed".into());
        }
        for fd in [out_fd, err_fd].into_iter().flatten() {
            if fd > 2 {
                libc::close(fd);
            }
        }
    }
    Ok(())
}

/// Inode of a path, or `None` if it is not there.
///
/// Used by the logging shim to notice that its file was rotated away from
/// under it: comparing the PATH's inode with the one it holds open is the only
/// way to tell, since an open handle survives a rename perfectly happily.
fn file_inode(path: &str) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.ino())
}

/// Maximum log file size before rotating (1 MiB).
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// The *logging shim*: reads the container's stdout/stderr (via the pipe's read
/// end) and writes it to `log_path`, **rotating** when it exceeds [`MAX_LOG_BYTES`]
/// (renames to `.1` and starts over). Runs in its own process that outlives
/// `delonix run` (reparented to init) and terminates when the container closes the pipe.
// `written` is written at the end of the `write_block!` macro and read at the START of the
// NEXT iteration (rotation accounting across calls); rustc's flow analysis
// does not see that cross-iteration read and marks the last write as "unused".
#[allow(unused_assignments)]
#[allow(clippy::too_many_arguments)]
fn log_shim(
    read_fd: i32,
    err_fd: Option<i32>,
    log_path: String,
    max_bytes: u64,
    driver: String,
    tag: String,
    cri: bool,
    echo: bool,
    mut hub: Option<attach::Hub>,
    mut console: Option<ConsoleHold>,
) -> ! {
    // journald/syslog driver: forwards each line to syslog (which journald
    // captures), instead of the file. `--log-driver journald|syslog`.
    if driver == "journald" || driver == "syslog" {
        log_shim_syslog(read_fd, tag, echo, console);
    }
    use std::io::Write;
    let open_log = |append: bool| {
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(&log_path)
    };
    let mut out = open_log(true);
    let mut written: u64 = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
    // Writes a block, rotating BEFORE if it would exceed `max_bytes` — in CRI mode
    // this is called only with COMPLETE records, so rotation never splits a
    // record in the middle (and the count includes the prefix, unlike before).
    // Inode of the file we currently hold open. The log can be MOVED out from
    // under us — the kubelet rotates by renaming and then calling
    // `ReopenContainerLog` — and a shim that keeps writing to the old inode
    // sends every subsequent line to a file nobody will ever read again.
    // Following the path instead of the handle is what makes rotation work at
    // all, and it costs one `stat` per batch.
    let mut cur_ino: Option<u64> = file_inode(&log_path);
    macro_rules! write_block {
        ($bytes:expr) => {{
            let b: &[u8] = $bytes;
            {
                let now = file_inode(&log_path);
                if now != cur_ino {
                    // Either it was renamed (a new file exists at the path) or
                    // it is gone. Reopening `create(true)` covers both.
                    out = open_log(true);
                    written = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
                    cur_ino = file_inode(&log_path);
                }
            }
            if written + b.len() as u64 > max_bytes && written > 0 {
                drop(out);
                let _ = std::fs::rename(
                    &log_path,
                    delonix_node::container_log::rotated_path(std::path::Path::new(&log_path)),
                );
                out = open_log(false);
                cur_ino = file_inode(&log_path);
                written = 0;
            }
            if let Ok(f) = out.as_mut() {
                let _ = f.write_all(b);
            }
            written += b.len() as u64;
        }};
    }

    // One source per stream. `err_fd` only exists in CRI mode (see `spawn`);
    // without it there is a single source and everything is `stdout`, which is
    // what the untagged format already meant.
    let mut srcs: Vec<(i32, &'static str, Vec<u8>)> = vec![(read_fd, "stdout", Vec::new())];
    if let Some(e) = err_fd {
        srcs.push((e, "stderr", Vec::new()));
    }
    let mut buf = [0u8; 8192];
    const MAX_LINE: usize = 256 * 1024;

    // `poll` and not two threads: the shim is a bare `fork()` that never execs,
    // and spawning threads in a forked child of a possibly-threaded parent is
    // the kind of thing this file already documents as a footgun. One loop, no
    // locks, and the write ordering is whatever the timestamps say.
    while !srcs.is_empty() {
        let mut fds: Vec<libc::pollfd> = srcs
            .iter()
            .map(|(fd, _, _)| libc::pollfd {
                fd: *fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        if let Some(h) = &hub {
            fds.extend(h.pollfds());
        }
        let hub_end = fds.len();
        fds.extend(console.as_ref().map(ConsoleHold::pollfd));
        // SAFETY: `fds` is a valid array of `len` pollfd; -1 = block indefinitely.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if n < 0 {
            // EINTR is ordinary here (the shim outlives the CLI and gets signals);
            // anything else and there is nothing sane left to do but stop.
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let mut closed: Vec<usize> = Vec::new();
        for (i, pfd) in fds.iter().take(srcs.len()).enumerate() {
            if pfd.revents == 0 {
                continue;
            }
            // SAFETY: `pfd.fd` is one of our inherited read ends; `buf` is ours.
            let got =
                unsafe { libc::read(pfd.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if got <= 0 {
                // EOF (or a hard error): this stream is done. POLLHUP alone with
                // data still buffered would come back as a readable poll first,
                // so nothing is lost by only acting on the read.
                closed.push(i);
                continue;
            }
            let (_, name, line) = &mut srcs[i];
            // Foreground echo: the operator's terminal gets the RAW bytes, on
            // the stream they came from (stdout→1, stderr→2) — the log file's
            // framing (CRI records, rotation) is the file's business, not the
            // terminal's. This is what lets a foreground run keep looking
            // exactly as it always did while the file is written alongside.
            if echo {
                write_all_fd(if *name == "stderr" { 2 } else { 1 }, &buf[..got as usize]);
            }
            if let Some(h) = &mut hub {
                h.output(if *name == "stderr" { 2 } else { 1 }, &buf[..got as usize]);
            }
            for &b in &buf[..got as usize] {
                if !cri {
                    continue;
                }
                line.push(b);
                let full = b == b'\n';
                if full || line.len() >= MAX_LINE {
                    let ts = now_rfc3339_nano();
                    // F = full line, P = partial (the line was cut by MAX_LINE).
                    // This is the CRI record's third field; the SECOND is the
                    // stream, and conflating the two is what made every line
                    // claim `stdout`.
                    let completeness = if full { "F" } else { "P" };
                    let body = String::from_utf8_lossy(line.strip_suffix(b"\n").unwrap_or(line));
                    let rec = format!("{ts} {name} {completeness} {body}\n");
                    write_block!(rec.as_bytes());
                    line.clear();
                }
            }
            if !cri {
                write_block!(&buf[..got as usize]);
            }
        }
        // Before `srcs` changes: the hub's descriptors come after them.
        if let Some(h) = &mut hub {
            h.handle(&fds[srcs.len()..hub_end]);
        }
        // The init exited: what it wrote is still read, and then the end comes.
        if fds.get(hub_end).is_some_and(|p| p.revents != 0) {
            console = None;
        }
        for i in closed.into_iter().rev() {
            // final line without `\n` (CRI mode) — emit it anyway as partial.
            let (fd, name, line) = &srcs[i];
            if cri && !line.is_empty() {
                let ts = now_rfc3339_nano();
                let rec = format!("{ts} {name} P {}\n", String::from_utf8_lossy(line));
                write_block!(rec.as_bytes());
            }
            // SAFETY: our own inherited read end, used nowhere else after this.
            unsafe { libc::close(*fd) };
            srcs.remove(i);
        }
    }
    if let Some(h) = hub {
        h.drain();
    }
    // SAFETY: exits without running destructors inherited from the parent process.
    unsafe { libc::_exit(0) }
}

/// Keeps a container's console alive for as long as its init is (#1778).
///
/// Reading a pty master answers `EIO` whenever NOBODY holds the slave, and an
/// init may close its stdio and open `/dev/console` again: systemd does it at
/// every start. Taken for the end of the stream, that ended the log and hung
/// the console up for good, and each unit systemd then started spent a second
/// retrying it. One slave held here means the hangup never comes, so the end
/// is the init's own exit, read from a pidfd.
struct ConsoleHold {
    init: OwnedFd,
    _slave: OwnedFd,
}

impl ConsoleHold {
    /// `None` when the kernel cannot open the peer: the end is then the first
    /// `EIO`, as it was.
    fn open(master: i32, init: OwnedFd) -> Option<Self> {
        // SAFETY: the ioctl reads no memory of ours (its argument is the open flags) and
        // returns a fresh descriptor, or -1. `O_NOCTTY`: the shim leads a session with no
        // terminal, and must not take the container's.
        let slave = unsafe {
            libc::ioctl(
                master,
                libc::TIOCGPTPEER as _,
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if slave < 0 {
            return None;
        }
        // SAFETY: `slave` is the fresh descriptor the ioctl returned, owned by nobody else.
        let _slave = unsafe { OwnedFd::from_raw_fd(slave) };
        Some(Self { init, _slave })
    }

    fn pollfd(&self) -> libc::pollfd {
        libc::pollfd {
            fd: self.init.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }
    }

    /// Blocks until `master` has something to say, dropping the hold when the
    /// init exits. Returns at once without a hold: the read is what blocks then.
    fn wait_output(hold: &mut Option<Self>, master: i32) {
        while let Some(h) = hold {
            let mut fds = [
                libc::pollfd {
                    fd: master,
                    events: libc::POLLIN,
                    revents: 0,
                },
                h.pollfd(),
            ];
            // SAFETY: `fds` is a valid array of two pollfd; -1 blocks indefinitely.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            let interrupted =
                n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted;
            if interrupted {
                continue;
            }
            if n < 0 || fds[1].revents != 0 {
                *hold = None;
            }
            if fds[0].revents != 0 {
                return;
            }
        }
    }
}

/// Variant of the *logging shim* that writes each line to **syslog** (captured
/// by journald on systemd systems). `tag` = `delonix/<name>`.
fn log_shim_syslog(read_fd: i32, tag: String, echo: bool, mut console: Option<ConsoleHold>) -> ! {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    // the tag must live as long as syslog is open -> deliberate leak.
    let ctag = std::ffi::CString::new(tag).unwrap_or_default();
    // SAFETY: openlog with a valid pointer that outlives the process (leaked).
    unsafe {
        libc::openlog(
            Box::leak(ctag.into_boxed_c_str()).as_ptr(),
            libc::LOG_PID,
            libc::LOG_USER,
        )
    };
    // SAFETY: `read_fd` is the pipe's read end.
    let mut reader = unsafe { std::fs::File::from_raw_fd(read_fd) };
    let mut buf = [0u8; 8192];
    let mut line = Vec::new();
    let fmt = c"%s";
    loop {
        ConsoleHold::wait_output(&mut console, read_fd);
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                // Foreground echo, same contract as `log_shim`'s: raw bytes to
                // the operator's stdout (this driver has a single, untagged
                // source), syslog keeps its line framing.
                if echo {
                    write_all_fd(1, &buf[..n]);
                }
                for &b in &buf[..n] {
                    if b == b'\n' {
                        if let Ok(c) = std::ffi::CString::new(line.clone()) {
                            // SAFETY: format and argument are valid C pointers.
                            unsafe { libc::syslog(libc::LOG_INFO, fmt.as_ptr(), c.as_ptr()) };
                        }
                        line.clear();
                    } else {
                        line.push(b);
                    }
                }
            }
        }
    }
    if !line.is_empty() {
        if let Ok(c) = std::ffi::CString::new(line) {
            // SAFETY: `fmt` is the static C string `%s` and `c` a NUL-terminated `CString`
            // alive for the call; the log line is passed as the argument, never as the format.
            unsafe { libc::syslog(libc::LOG_INFO, fmt.as_ptr(), c.as_ptr()) };
        }
    }
    // SAFETY: exits without running inherited destructors.
    unsafe { libc::_exit(0) }
}

/// Mounts a volume/bind into the rootfs (before `pivot_root`). Zero-copy: the
/// `MS_BIND` shares `source`'s blocks, it does not copy data.
/// Is a bind-mount `target` safe? (absolute and WITHOUT `..` components). Defense
/// against escape: `bind_volume` runs before `pivot_root`, so a relative/`..`
/// target would mount over the HOST filesystem.
fn mount_target_safe(target: &str) -> bool {
    let p = std::path::Path::new(target);
    p.is_absolute()
        && !p
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// Resolves `target` (an in-container path, already lexically validated by
/// `mount_target_safe`) against `rootfs`, the way the container itself would:
/// a symlink is followed, and it can never lead out of `rootfs`.
///
/// `bind_volume` runs BEFORE `pivot_root`, while `/` is still the real host
/// filesystem, and `create_dir_all`/`open` on the joined path FOLLOW symlinks.
/// So a link an image ships (`/etc -> /root`, or the final component itself)
/// would, taken literally, send the mount and the directories created for it
/// to a real host path. Each component is therefore resolved by hand: an
/// absolute link restarts at `rootfs`, and `..` stops at `rootfs` — the scoped
/// resolution runc does.
///
/// It used to REFUSE any symlink on the way. That was safe and wrong: Alpine
/// and Debian ship `/var/run -> /run`, and the kubelet mounts every pod's
/// service-account token at `/var/run/secrets/…`, so on a Kubernetes node each
/// pod from such an image failed with `failed to prepare the rootfs: EINVAL`
/// (measured on a kubeadm node, k8s 1.36).
///
/// `None` only for a link chain too long to be anything but a loop.
///
/// `pub` because `container cp` needs the EXACT same scoped resolution for the
/// `container:/path` side: a stopped container's rootfs is a plain host
/// directory (no kernel-confined `/proc/<pid>/root`), so `cp` has to confine the
/// path by hand just like a bind or a `COPY` does — reusing this instead of
/// writing the primitive out a third time (the whole lesson of the `cp`/`COPY`
/// symlink-escape class).
///
/// The scoped walk itself lives once, in `delonix_compute::owners::scoped_resolve`
/// (the lowest crate both this adapter and the OCI whiteout paths share), so the
/// `&str`-typed `bind`/`cp`/`COPY` API here and the `Path`-typed OCI callers
/// cannot drift apart. This wrapper is only the string → `Path` adaptation.
pub fn safe_bind_target(rootfs: &str, target: &str) -> Option<std::path::PathBuf> {
    delonix_compute::owners::scoped_resolve(
        std::path::Path::new(rootfs),
        std::path::Path::new(target),
    )
}

/// The mount flags the kernel LOCKS on a mount that a user namespace merely
/// inherited (`ro`, `nosuid`, `nodev`, `noexec` and the atime family), read out
/// of `mountinfo` for the mount `source` lives on.
///
/// A rootless `MS_REMOUNT` that would CLEAR any locked flag is refused with
/// EPERM — the kernel will let an unprivileged remount add restrictions, never
/// remove one. The remount below adds `nosuid`/`nodev` and deliberately does
/// not add `noexec`; on a source under `/run` (mounted `nosuid,nodev,noexec,
/// relatime` on every systemd host) that reads as "clear noexec and relatime"
/// and the whole bind fails. Measured on `--gpus all`: the CDI spec mounts
/// `/run/nvidia-persistenced/socket`, and one EPERM there aborted the run.
///
/// So: carry the source's locked flags forward, then add ours on top.
fn locked_flags_from(mountinfo: &str, source: &std::path::Path) -> MsFlags {
    let mut best: Option<(usize, &str)> = None;
    for line in mountinfo.lines() {
        // `id parent maj:min root MOUNTPOINT OPTIONS [optional...] - fstype ...`
        let mut it = line.split(' ');
        let (Some(_), Some(_), Some(_), Some(_)) = (it.next(), it.next(), it.next(), it.next())
        else {
            continue;
        };
        let (Some(mountpoint), Some(options)) = (it.next(), it.next()) else {
            continue;
        };
        // `mountinfo` octal-escapes space, tab, newline and backslash in paths.
        let mountpoint = mountpoint.replace("\\040", " ");
        if !source.starts_with(&mountpoint) && mountpoint != "/" {
            continue;
        }
        if best.is_none_or(|(len, _)| mountpoint.len() > len) {
            best = Some((mountpoint.len(), options));
        }
    }
    let Some((_, options)) = best else {
        return MsFlags::empty();
    };
    let mut flags = MsFlags::empty();
    for opt in options.split(',') {
        flags |= match opt {
            "ro" => MsFlags::MS_RDONLY,
            "nosuid" => MsFlags::MS_NOSUID,
            "nodev" => MsFlags::MS_NODEV,
            "noexec" => MsFlags::MS_NOEXEC,
            "noatime" => MsFlags::MS_NOATIME,
            "nodiratime" => MsFlags::MS_NODIRATIME,
            "relatime" => MsFlags::MS_RELATIME,
            _ => continue,
        };
    }
    flags
}

fn locked_flags_for(source: &std::path::Path) -> MsFlags {
    let canonical = std::fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(text) => locked_flags_from(&text, &canonical),
        Err(_) => MsFlags::empty(),
    }
}

/// `true` if the mount point for `source` has to be created as a DIRECTORY.
///
/// Split out of `bind_volume` so the rule is testable without `mount(2)`: it is
/// the rule itself that was wrong (see the comment at the call site), not the
/// mounting around it.
fn mount_point_should_be_dir(source: &std::path::Path) -> bool {
    std::fs::metadata(source)
        .map(|md| md.is_dir())
        .unwrap_or(true)
}

/// The per-mount propagation flag for a mount's `propagation` field, applied as
/// its OWN `mount()` after the bind (the kernel ignores a propagation flag
/// combined with `MS_BIND`). Pure, so the mapping is testable without `mount(2)`.
///
/// `None` (and any unknown string) maps to `MS_PRIVATE`, and it is applied
/// anyway rather than skipped: under the rec-SHARED root an `rshared` mount
/// forces ([`root_propagation`]) a plain bind would otherwise INHERIT the shared
/// root's peer group and could leak a non-propagating volume back to the host.
/// Saying `private` severs that. Under the rec-private / rec-slave roots the
/// other modes use it is a harmless no-op (a fresh bind is already private
/// there, bar the slave inheritance it is right to drop).
fn per_mount_propagation(propagation: Option<&str>) -> MsFlags {
    let base = match propagation {
        Some("rslave" | "slave") => MsFlags::MS_SLAVE,
        Some("rshared" | "shared") => MsFlags::MS_SHARED,
        _ => MsFlags::MS_PRIVATE,
    };
    base | MsFlags::MS_REC
}

/// The container mount-ns ROOT propagation for the NON-`rshared` cases, decided
/// by what the mounts ask for. Pure (no `mount(2)`), so the choice is unit-tested
/// directly.
///
/// - No mount wants host events → `MS_REC | MS_PRIVATE`: full isolation, the
///   default, and it stays the default.
/// - A mount wants `rslave` (host→container) → `MS_REC | MS_SLAVE`: the one-way
///   link host events need, and what Docker and runc give EVERY container. It
///   costs nothing to a container that did not ask.
///
/// `rshared` (bidirectional) does NOT go through here: a recursive change on `/`
/// would drag the host source's mount out of its peer group (which it can never
/// rejoin), so `setup_rootfs` leaves the root untouched for `rshared` and confines
/// the work to the rootfs subtree instead (ADR-0093). `wants_propagation` is true
/// for `rshared` too, so a stray `rshared` reaching here would fall to the safe
/// `MS_SLAVE` arm — but the caller routes it away first.
fn root_propagation(mounts: &[Mount]) -> MsFlags {
    if mounts.iter().any(Mount::wants_propagation) {
        MsFlags::MS_REC | MsFlags::MS_SLAVE
    } else {
        MsFlags::MS_REC | MsFlags::MS_PRIVATE
    }
}

/// May this engine honour an `rshared` (bidirectional) mount? Pure.
///
/// Bidirectional propagation is container→host: a mount made inside the
/// container appears on the host. That is real privilege over the host's mount
/// tree, so Kubernetes requires a privileged container for
/// `mountPropagation: Bidirectional`, and the same bar applies here. A ROOTLESS
/// engine is refused even for a "privileged" container: privilege there is
/// confined to the user namespace and cannot touch the host's peer groups, so
/// the propagation would silently do nothing — the class of silent failure this
/// engine refuses. [`spawn`] turns a `false` here into a named refusal, never a
/// quiet downgrade to `rslave`.
fn rshared_allowed(privileged: bool, rootless: bool) -> bool {
    privileged && !rootless
}

/// The mount point of the mount that CONTAINS `path` — the longest mount point in
/// `mountinfo` that is a prefix of `path` (a path component boundary, so `/run`
/// matches `/run/dlx/...` but `/ru` does not). Used by the `rshared` setup to
/// make the rootfs's enclosing mount PRIVATE before the overlay lands on it, so a
/// container mount under a rec-SHARED root does not propagate out to the host
/// (ADR-0093 blast radius). Returns `None` if `mountinfo` can't be read.
fn enclosing_mount_point(path: &str) -> Option<String> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    enclosing_mount_point_from(&text, path)
}

/// The pure core of [`enclosing_mount_point`]: the longest mount point in a
/// `mountinfo` body that contains `path` at a component boundary. Split out so the
/// prefix rule is unit-testable without `/proc`.
fn enclosing_mount_point_from(mountinfo: &str, path: &str) -> Option<String> {
    let mut best: Option<String> = None;
    for line in mountinfo.lines() {
        // field 4 (0-based) is the mount point.
        let Some(mp) = line.split_whitespace().nth(4) else {
            continue;
        };
        let is_prefix = path == mp
            || (path.starts_with(mp)
                && (mp == "/" || path.as_bytes().get(mp.len()) == Some(&b'/')));
        if is_prefix && best.as_deref().is_none_or(|b| mp.len() > b.len()) {
            best = Some(mp.to_string());
        }
    }
    best
}

fn bind_volume(rootfs: &str, m: &Mount) -> nix::Result<()> {
    if !mount_target_safe(&m.target) {
        return Err(nix::errno::Errno::EINVAL);
    }
    let Some(dst_path) = safe_bind_target(rootfs, &m.target) else {
        return Err(nix::errno::Errno::EINVAL);
    };
    let dst = dst_path.to_string_lossy().into_owned();
    // The mount point must have the SHAPE of the source: a directory source
    // needs a directory, anything else needs a file-shaped placeholder.
    //
    // The test used to be `is_file()`, which is true only for regular files and
    // therefore sent every socket, fifo and device node down the directory
    // branch — bind-mounting one onto a freshly created directory fails with
    // ENOTDIR. Not hypothetical: `--gpus all` on a host with the NVIDIA
    // persistence daemon aborts the whole run there, because the CDI spec
    // `nvidia-ctk` generates mounts `/run/nvidia-persistenced/socket`.
    //
    // A source that does not exist keeps the old behaviour (directory) on
    // purpose: callers that pre-create a host directory elsewhere in the
    // pipeline depend on it, and the mount fails with its own clear ENOENT
    // either way.
    if mount_point_should_be_dir(std::path::Path::new(&m.source)) {
        let _ = std::fs::create_dir_all(&dst);
    } else {
        if let Some(parent) = std::path::Path::new(&dst).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&dst);
    }
    mount(
        Some(m.source.as_str()),
        dst.as_str(),
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )?;
    // Remount to apply `nosuid`+`nodev` — a bind ignores these flags on the first
    // `mount`, so without this a volume could bring setuid binaries or device
    // nodes into the container. Additional `rdonly` if requested. (`noexec` NOT,
    // so as not to break volumes with legitimate executables, e.g. code.)
    let mut rflags = MsFlags::MS_BIND
        | MsFlags::MS_REMOUNT
        | MsFlags::MS_NOSUID
        | MsFlags::MS_NODEV
        | locked_flags_for(std::path::Path::new(&m.source));
    if m.readonly {
        rflags |= MsFlags::MS_RDONLY;
    }
    mount(
        None::<&str>,
        dst.as_str(),
        None::<&str>,
        rflags,
        None::<&str>,
    )?;
    // Propagation LAST, and as its OWN `mount()` by kernel rule: the propagation
    // flag cannot be combined with `MS_BIND` in a single call — passed together
    // it is silently ignored, the same trap `MS_RDONLY` on a first bind has.
    //
    // Applied for EVERY mount, including the ones that asked for nothing: see
    // `per_mount_propagation` — a bind left alone under the rec-shared root an
    // `rshared` mount forces would inherit that sharedness and could leak back
    // to the host, so each non-propagating mount is pinned `rprivate`. `private`
    // is also the right thing under a SLAVE root another mount may have forced,
    // where a fresh bind would otherwise be slave.
    mount(
        None::<&str>,
        dst.as_str(),
        None::<&str>,
        per_mount_propagation(m.propagation.as_deref()),
        None::<&str>,
    )?;
    Ok(())
}

/// Does this mount target land where the engine mounts `/sys` LATER, so a bind
/// placed before `pivot_root` would end up underneath it?
///
/// `setup_rootfs` injects the caller's mounts over the rootfs and only then
/// mounts `/sys` (a fresh `sysfs`, or — for a privileged container in a user ns
/// that does not own the netns — a recursive bind of the host's `/sys`). Either
/// way the new mount at `/sys` covers everything the earlier loop put inside
/// it, so a `-v /sys/...` was invisible at best; with the recursive bind it was
/// worse, because that bind CARRIES the host's own mount at the same path and
/// the mount point ends up with two `mountinfo` entries.
///
/// Measured on a kubeadm node (ADR-0078): the Cilium agent asks for
/// `hostPath /sys/fs/bpf` and refuses to start with `multiple mount points
/// detected at /sys/fs/bpf`, on a host that has exactly one bpffs. Inside the
/// container:
///
/// ```text
/// 4921 4920 0:34 / /sys/fs/bpf rw,... shared:1241 master:12 - bpf bpf rw,mode=700
/// 4923 4920 0:25 / /sys        rw,...             master:7  - sysfs sysfs rw
/// 4928 4923 0:34 / /sys/fs/bpf rw,...             master:12 - bpf bpf rw,mode=700
/// ```
///
/// `4921` is the caller's bind, now buried under `4923`; `4928` is the copy the
/// recursive bind brought along — and note that it does NOT carry the
/// `rshared` the caller asked for, which only `4921` got. So the request was
/// both duplicated and silently downgraded.
///
/// The test is lexical, on the target as requested. A target that reaches
/// `/sys` only through a symlink in the image stays on the early path and
/// stays shadowed, exactly as before — no behaviour is invented for a shape
/// nobody has asked for.
fn target_under_sys(target: &str) -> bool {
    let mut parts = std::path::Path::new(target).components();
    matches!(parts.next(), Some(std::path::Component::RootDir))
        && matches!(parts.next(), Some(std::path::Component::Normal(n)) if n == "sys")
}

// WHY THERE IS NO `target_under_proc`, measured rather than assumed.
//
// `/proc` has the same shape as `/sys` — `setup_rootfs` injects the caller's
// volumes and only then mounts `/proc`, as a fresh `procfs` or (under
// `--host-pid`) a RECURSIVE bind of `/.delonix_old/proc` — and it produces both
// of the same symptoms. Measured on this host, which mounts `/proc/fs/nfsd`
// and `/proc/sys/fs/binfmt_misc`:
//
//     # run --privileged --host-pid -v /proc/fs/nfsd:/proc/fs/nfsd
//     4938 4937 / /proc/fs/nfsd nfsd rw   <- the caller's bind, buried
//     4939 4937 / /proc         proc rw   <- the engine's, on top of it
//     4942 4939 / /proc/fs/nfsd nfsd rw   <- the copy the rbind carried
//
// Two entries at one point, the `/sys` defect exactly. And a target the host
// does NOT mount is simply lost: `-v /tmp/x:/proc/x` leaves one buried entry
// and the container cannot read the volume at all — with OR without
// `--host-pid`, since a fresh `procfs` covers it just the same.
//
// Deferring these the way `bind_sys_mounts` defers `/sys` was NOT done, for a
// reason that only showed up when measured: `mask_proc_paths` runs right after
// the `/proc` mount and binds `/dev/null` over `/proc/kcore` and
// `/proc/sysrq-trigger`, and `apply_sysctls`/`mask_proc_paths` bind over
// `/proc/sys`. A caller mount deferred past those lands ON TOP of the mask. It
// is the current burying that ENFORCES it:
//
//     # run -v /proc/kcore:/proc/kcore   (non-privileged)
//     kcore dev=7 ino=5 character special file      <- /dev/null, masked
//
// Defer that mount and the same command yields `ino=4026532028`, the host's
// real kernel-memory image, in an unprivileged container. So the mechanical
// reuse of the `/sys` fix here would trade a shadowed volume for a sandbox
// escape, and a correct version has to decide precedence per masked path
// rather than just "the caller last".
//
// Weighed against that: no workload is known to want a mount AT a `/proc`
// subpath. The ones that read the host's `/proc` (node-exporter, cAdvisor,
// Cilium) mount it at `/host/proc`, an ordinary target nothing of the
// engine's touches. So the cost of leaving it is a `-v` that is silently
// ignored in a shape nobody asks for, and the cost of the quick fix is a
// measured privilege boundary. It stays shadowed, and stays NAMED — see the
// `warn_mount` call in `setup_rootfs`, which is how the user now finds out
// instead of guessing.

/// Does this mount target land under the `/proc` the engine mounts later, so a
/// bind placed before `pivot_root` ends up underneath it?
///
/// The `/proc` counterpart of [`target_under_sys`], and the same lexical test —
/// but used only to WARN, never to reorder. The long note above says why, and
/// what it would take to do more.
fn target_under_proc(target: &str) -> bool {
    let mut parts = std::path::Path::new(target).components();
    matches!(parts.next(), Some(std::path::Component::RootDir))
        && matches!(parts.next(), Some(std::path::Component::Normal(n)) if n == "proc")
}

/// How many mounts `mountinfo` lists at EXACTLY `path`.
///
/// Split from the mounting so the rule the fix rests on — one mount point, one
/// entry — is testable against a real `mountinfo` without `mount(2)`. It is
/// also the count Cilium itself does before refusing to start.
fn mount_entries_at(mountinfo: &str, path: &str) -> usize {
    mountinfo
        .lines()
        .filter(|line| {
            // `id parent maj:min root MOUNTPOINT OPTIONS [optional...] - fstype ...`
            let Some(mountpoint) = line.split(' ').nth(4) else {
                return false;
            };
            // `mountinfo` octal-escapes space, tab, newline and backslash in paths.
            mountpoint.replace("\\040", " ") == path
        })
        .count()
}

/// [`mount_entries_at`] against this process's own `mountinfo`.
fn mount_entries_at_path(path: &str) -> usize {
    match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(text) => mount_entries_at(&text, path),
        Err(_) => 0,
    }
}

/// [`mount_entries_at`] against the mount table of the namespace `pid` lives
/// in, with `path` as a path INSIDE that namespace's root.
///
/// Read from the host, which is the only place it can be read from for a
/// RUNNING container: a process that enters the container's mnt ns without
/// also entering its pid ns cannot resolve `/proc/self` there — the container's
/// procfs only lists its own pid namespace, so the obvious
/// [`mount_entries_at_path`] silently returns 0 (measured: the first version of
/// the [`mount_live`] check never fired because of exactly this).
///
/// `/proc/<pid>/mountinfo` does not have that problem and renders each mount
/// point relative to `pid`'s own root, so the paths are the container's:
/// reading the probe container's gave `/`, `/sys/fs/cgroup` and `/sys/fs/bpf`,
/// not the host paths its overlay lives at.
fn mount_entries_at_pid(pid: i32, path: &str) -> usize {
    match std::fs::read_to_string(format!("/proc/{pid}/mountinfo")) {
        Ok(text) => mount_entries_at(&text, path),
        Err(_) => 0,
    }
}

/// Are `a` and `b` the very same directory (same device AND same inode)?
///
/// Used to tell "the caller asked for a mount the engine's `/sys` already
/// delivers" from "the caller asked for something else here": after the
/// recursive bind, the container's `/sys/fs/bpf` IS the host's bpffs root that
/// the `hostPath` names, so the two paths resolve to one object and stacking a
/// second mount over it would only recreate the duplication.
fn same_mount_object(a: &str, b: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// [`same_mount_object`] when the two paths cannot be stat'd by the same
/// process: `path` here, against a `(dev, ino)` taken elsewhere.
///
/// That is the hot-plug case ([`mount_live`]): the source only exists in the
/// HOST's mount namespace and the target only in the CONTAINER's, so one side
/// is measured before the `setns` and carried in. `dev`+`ino` are properties of
/// the inode and its superblock, not of the namespace that is looking, so the
/// comparison holds across the two.
fn same_object_as(path: &str, id: (u64, u64)) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == id)
}

/// Applies a mount's `readonly` and `propagation` to a mount that is ALREADY at
/// its target — case 1 of [`bind_sys_mounts`].
///
/// `readonly` carries the target's locked flags forward for the same reason
/// [`locked_flags_for`] exists: in a user namespace a remount may add
/// restrictions, never clear one. Nothing else is remounted — the mount came
/// from the host's `/sys` with the host's own flags, and tightening what the
/// caller did not ask about is how a privileged container loses the writable
/// `/sys` it was given on purpose.
fn reflag_existing_mount(m: &Mount) -> nix::Result<()> {
    if m.readonly {
        mount(
            None::<&str>,
            m.target.as_str(),
            None::<&str>,
            MsFlags::MS_BIND
                | MsFlags::MS_REMOUNT
                | MsFlags::MS_RDONLY
                | locked_flags_for(std::path::Path::new(&m.target)),
            None::<&str>,
        )?;
    }
    if let Some(p) = m.propagation.as_deref() {
        let flag = match p {
            "rslave" | "slave" => MsFlags::MS_SLAVE,
            "rshared" | "shared" => MsFlags::MS_SHARED,
            _ => MsFlags::MS_PRIVATE,
        };
        mount(
            None::<&str>,
            m.target.as_str(),
            None::<&str>,
            flag | MsFlags::MS_REC,
            None::<&str>,
        )?;
    }
    Ok(())
}

/// Applies the caller's mounts under `/sys` AFTER the engine's own `/sys` is in
/// place, so each mount point carries exactly ONE mount — see
/// [`target_under_sys`] for the defect this exists to prevent.
///
/// Runs post-`pivot_root`, so the host sources live under `old_root` (the same
/// trick [`setup_dev_userns`] and [`bind_devices`] use), and the targets are
/// resolved against `/`, which is now the container's own root.
///
/// Three cases, in the order they are decided:
///
/// 1. The engine's `/sys` ALREADY delivers this exact object (the common one: a
///    `hostPath` whose source and target are the same path, arriving through
///    the recursive bind). Nothing is stacked; only the flags the caller asked
///    for are applied, because a dropped `readonly` would be a silent loss and
///    a dropped `rshared` is what made the measured mount useless.
/// 2. Something else is mounted there. It is detached first — an explicit
///    mount from the caller wins over what the engine put there, which is also
///    what `runc` does with an ordered spec — and then bound.
/// 3. Nothing is mounted there: a plain bind.
///
/// Case 2 detaches what the ENGINE mounted (its own `cgroup2`, a fresh
/// `sysfs`); a mount the recursive bind inherited from the host refuses it.
/// Measured: `umount2("/sys/fs/bpf", MNT_DETACH)` → `EINVAL`, because the
/// kernel locks a mount copied in from another namespace so that a user ns
/// cannot unveil what it covers. So a caller who asks for a DIFFERENT source
/// at a path the host already mounts (`-v /tmp/x:/sys/fs/bpf`) gets their
/// mount on top — authoritative for every path lookup, which is what they
/// asked for — and the point keeps two `mountinfo` entries. That shape is not
/// what a `hostPath` produces and not what the measured failure was; the
/// identity case above is, and it ends at exactly one entry.
///
/// A `mount(2)` failure here WARNS and carries on instead of refusing to start
/// the container: before this function existed the same mount was silently
/// shadowed, so a container that starts today must keep starting. A source
/// that has gone missing is not fatal here either — `setup_rootfs` has already
/// named every missing source, for these mounts too.
fn bind_sys_mounts(old_root: &str, mounts: &[&Mount]) -> nix::Result<()> {
    for m in mounts {
        if !mount_target_safe(&m.target) {
            return Err(nix::errno::Errno::EINVAL);
        }
        let src = format!("{old_root}{}", m.source);
        if !std::path::Path::new(&src).exists() {
            warn_mount(
                m,
                "skipped (the source is gone); the container starts without it",
            );
            continue;
        }
        if same_mount_object(&src, &m.target) {
            if let Err(e) = reflag_existing_mount(m) {
                warn_mount(
                    m,
                    &format!("already mounted there, but its flags could not be applied ({e})"),
                );
            }
            continue;
        }
        for _ in 0..mount_entries_at_path(&m.target) {
            let _ = umount2(m.target.as_str(), MntFlags::MNT_DETACH);
        }
        // Same mounting as every other volume (mount point shape, `nosuid`
        // +`nodev` remount with the source's locked flags, `readonly`,
        // propagation) — only the root and the source prefix differ.
        let moved = Mount {
            source: src,
            ..(*m).clone()
        };
        if let Err(e) = bind_volume("/", &moved) {
            warn_mount(
                m,
                &format!("skipped ({e}); the container starts without it"),
            );
        }
    }
    Ok(())
}

/// Says, BY NAME, that a mount did not land the way it was asked for.
///
/// One place for the sentence because four conditions now reach it, and
/// because the whole point of the `-v` diagnostics in [`setup_rootfs`] is that
/// a mount which did not happen must be findable without reading a JSON
/// record. Writes to the child's stderr on purpose: this runs after `fork` and
/// before `exec`, where the parent's tracing subscriber is not reachable.
fn warn_mount(m: &Mount, what: &str) {
    eprintln!("delonix: mount {} -> {}: {what}", m.source, m.target);
}

/// The essential device nodes every container should have in `/dev`.
const ESSENTIAL_DEVS: &[&str] = &["null", "zero", "full", "random", "urandom", "tty"];

/// Mounts a clean `/dev` (tmpfs) and wires up the host's essential device nodes.
///
/// Without this, the image brings an empty `/dev` and, with a user namespace, the container
/// cannot even create files there (the `/dev` belongs to an unmapped uid). Runs
/// BEFORE `pivot_root` (the host nodes are still accessible) and while we have
/// `CAP_DAC_OVERRIDE` (creator of the user ns). The nodes are character devices → the device
/// cgroup eBPF permits them.
fn setup_dev(rootfs: &str) -> nix::Result<()> {
    let dev = format!("{rootfs}/dev");
    let _ = std::fs::create_dir_all(&dev);
    mount(
        Some("tmpfs"),
        dev.as_str(),
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("mode=0755,size=1m"),
    )?;
    for name in ESSENTIAL_DEVS {
        let target = format!("{dev}/{name}");
        let _ = std::fs::File::create(&target); // mount point (we have CAP_DAC_OVERRIDE)
                                                // bind of the host's real node (survives pivot_root).
        let _ = mount(
            Some(format!("/dev/{name}").as_str()),
            target.as_str(),
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        );
    }
    dev_std_symlinks(&dev); // /dev/stdout→/proc/self/fd/1 etc. (nginx/etc. logs)
    mount_devpts(&dev, true); // own pseudo-terminals (gid=5 = host's tty group)
    mount_dev_shm(&dev); // /dev/shm tmpfs (POSIX shared memory)
    Ok(())
}

/// Mounts the POSIX shared-memory tmpfs at `<dev>/shm`, the OCI default mount
/// every real runtime (runc/containerd/Docker) provides and this engine did
/// not. Its absence was a real failure, not a nicety: the Cilium agent's
/// `cilium-envoy` sidecar aborts at startup with «cannot open shared memory
/// region /envoy_shared_memory_0 … No such file or directory» because
/// `/dev/shm` was simply missing — and anything using `shm_open`/`/dev/shm`
/// (Envoy, Chromium, PostgreSQL's dynamic shared memory, many test harnesses)
/// hits the same wall.
///
/// A SEPARATE tmpfs over `<dev>/shm`, so its 64 MiB are its own and not carved
/// from the 1 MiB `/dev`. `mode=1777` (world-writable, sticky) and
/// `nosuid,noexec,nodev` match what runc mounts; the size is runc's default.
/// Best-effort: a container whose image has no `/dev/shm` mount point still
/// starts, exactly as before — this only ADDS the mount when it can.
fn mount_dev_shm(dev: &str) {
    let shm = format!("{dev}/shm");
    let _ = std::fs::create_dir_all(&shm); // mount point on the /dev tmpfs
    let _ = mount(
        Some("tmpfs"),
        shm.as_str(),
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV,
        Some("mode=1777,size=65536k"),
    );
}

/// Creates the standard *stream* symlinks in `<dev>`: `/dev/stdout`, `/dev/stderr`,
/// `/dev/stdin` and `/dev/fd` → `/proc/self/fd/...`. It is what runc/Docker do —
/// and what makes programs like nginx (which link `access.log` → `/dev/stdout`)
/// write to the CAPTURED stdout, instead of to a lost file. The
/// targets resolve at runtime using the container's `/proc`.
fn dev_std_symlinks(dev: &str) {
    use std::os::unix::fs::symlink;
    let _ = symlink("/proc/self/fd", format!("{dev}/fd"));
    let _ = symlink("/proc/self/fd/0", format!("{dev}/stdin"));
    let _ = symlink("/proc/self/fd/1", format!("{dev}/stdout"));
    let _ = symlink("/proc/self/fd/2", format!("{dev}/stderr"));
}

/// Mounts its own `devpts` (`newinstance`) at `<dev>/pts` and creates `<dev>/ptmx`
/// → `pts/ptmx`. Gives the container its **own** pseudo-terminals — this is what
/// makes `exec -it` a real interactive shell and makes the terminal name
/// (`/dev/pts/N`) resolve inside it (like Docker). Best-effort.
fn mount_devpts(dev: &str, with_gid: bool) {
    let pts = format!("{dev}/pts");
    let _ = std::fs::create_dir_all(&pts);
    // `newinstance` isolates these ptys from the host's; `ptmxmode=0666` lets the
    // multiplexer be opened without a CAP. No `gid=5` in a user ns (gid not mappable).
    let opts = if with_gid {
        "newinstance,ptmxmode=0666,mode=0620,gid=5"
    } else {
        "newinstance,ptmxmode=0666,mode=0620"
    };
    let _ = mount(
        Some("devpts"),
        pts.as_str(),
        Some("devpts"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some(opts),
    );
    let ptmx = format!("{dev}/ptmx");
    let _ = std::fs::remove_file(&ptmx);
    let _ = std::os::unix::fs::symlink("pts/ptmx", &ptmx);
}

/// `/dev` for a container with a user namespace. Runs AFTER `setuid(0)` — only
/// then is the container's uid 0 mappable, and the `/dev` tmpfs ends up owned by uid 0 (if
/// mounted before, it would be owned by `overflow` and the container's root could not
/// write there). In a user ns there is no CAP_MKNOD, so we bind the
/// REAL host device nodes over the mount points — the only way to have real
/// `crw-rw-rw-` inside, like runc/Docker. The host nodes remain
/// accessible under `old_root` (the old root preserved by `pivot_root`, still to
/// be unmounted). The caller unmounts `old_root` right after.
fn setup_dev_userns(old_root: &str, devices: &[String]) {
    // Create `/dev` FIRST, or the tmpfs below has no mount point. A `FROM
    // scratch` (or distroless) rootfs ships no `/dev`, so this mount — and every
    // node under it, including `/dev/null` — silently no-op'd (`let _ =`), and
    // the container then died LATER with "could not mask '/proc/sysrq-trigger':
    // ENOENT" when `mask_proc_paths` reached for the missing `/dev/null` as its
    // bind SOURCE. `setup_dev` (the non-userns twin) always did this; the
    // userns path did not.
    let _ = std::fs::create_dir_all("/dev");
    let _ = mount(
        Some("tmpfs"),
        "/dev",
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("mode=0755,size=1m"),
    );
    for name in ESSENTIAL_DEVS {
        let target = format!("/dev/{name}");
        let _ = std::fs::File::create(&target); // mount point
        let _ = mount(
            Some(format!("{old_root}/dev/{name}").as_str()),
            target.as_str(),
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        );
    }
    bind_devices(old_root, "", devices); // --device (host's real nodes, via the old root)
    dev_std_symlinks("/dev"); // /dev/stdout→/proc/self/fd/1 etc.
    mount_devpts("/dev", false); // no gid=5 (not mappable in the user ns)
    mount_dev_shm("/dev"); // /dev/shm tmpfs (POSIX shared memory)
}

/// Wires the requested devices (`--device /dev/host[:/dev/cont]`) into the container's
/// `/dev` (bind of the host's real node). Char devices are permitted by the device
/// cgroup eBPF; block ones remain denied.
///
/// `src_prefix` prefixes the host node's path (empty without a user ns — the host is still
/// the root, before `pivot_root`; `/.delonix_old` with a user ns — the old root
/// preserved by `pivot_root`, where the host's `/dev` remains accessible after
/// the `setuid`). `rootfs` prefixes the mount point inside the container.
fn bind_devices(src_prefix: &str, rootfs: &str, devices: &[String]) {
    for spec in devices {
        let mut it = spec.split(':');
        let host = it.next().unwrap_or("");
        if host.is_empty() {
            continue;
        }
        // A `run` refuses all of these before it creates anything (`check_devices`);
        // here they are what a device that went away since looks like to a `start`.
        if is_forbidden_device(host) {
            eprintln!(
                "delonix: --device {host}: refused (raw memory/port access would compromise \
                 the host); char devices other than /dev/mem, /dev/kmem and /dev/port are allowed"
            );
            continue;
        }
        let src = format!("{src_prefix}{host}");
        // Refuses BLOCK devices in code (does not rely solely on eBPF, which is
        // best-effort and may fail to load): giving `/dev/sda` to a container =
        // raw access to the host disk. Only char devices are permitted.
        match nix::sys::stat::stat(src.as_str()) {
            Ok(st) => {
                let mode = st.st_mode & libc::S_IFMT;
                if mode == libc::S_IFBLK {
                    eprintln!("delonix: --device {host}: block device refused (char devices only)");
                    continue;
                }
            }
            Err(_) => {
                eprintln!("delonix: --device {host}: node does not exist, ignored");
                continue;
            }
        }
        // destination: 2nd field if it starts with '/', otherwise = host path.
        let cont = match it.next() {
            Some(c) if c.starts_with('/') => c,
            _ => host,
        };
        // Confine the destination exactly as `bind_volume` does. Without this the
        // target was built by raw concatenation, so a `--device /dev/null:/../../etc/x`
        // (reachable from an untrusted manifest's `spec.devices`) escaped the rootfs
        // and `File::create` TRUNCATED that host file before mounting over it. Same
        // bug class already closed for `-v` and for the build's COPY; this was the
        // last bind path in the engine without it.
        if !mount_target_safe(cont) {
            eprintln!("delonix: --device {host}: invalid destination '{cont}' (must be absolute, no '..')");
            continue;
        }
        // An empty `rootfs` means the destination is already relative to the
        // container's own `/` (post-`pivot_root` call site) — anchor at `/` so the
        // walk is absolute, not relative to the cwd.
        let base = if rootfs.is_empty() { "/" } else { rootfs };
        let Some(dst_path) = safe_bind_target(base, cont) else {
            eprintln!("delonix: --device {host}: destination '{cont}' crosses a symlink; refused");
            continue;
        };
        let target = dst_path.to_string_lossy().into_owned();
        if let Some(parent) = std::path::Path::new(&target).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Mount point WITHOUT truncating: `File::create` would zero an existing
        // file, which is destructive on its own even when the path is confined.
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&target);
        let _ = mount(
            Some(src.as_str()),
            target.as_str(),
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        );
    }
}

/// Device nodes never handed to a container, even in root mode where the caps
/// would make them real. These are char devices, so the block-device check
/// above lets them through: `/dev/mem` and `/dev/kmem` are raw physical/kernel
/// memory and `/dev/port` is raw I/O port access — any of them is a complete
/// host compromise, not an isolation weakening. Rootless makes them inert (the
/// nodes are root-owned and unmapped in the user ns), but the engine also runs
/// as root for the CRI/kubelet path, where they are not.
fn is_forbidden_device(host: &str) -> bool {
    matches!(
        host.trim_end_matches('/'),
        "/dev/mem" | "/dev/kmem" | "/dev/port"
    )
}

/// Would the engine really hand this device over? `spec` is a `--device` value:
/// `/dev/host[:/dev/cont]`, or a CDI name (`vendor.com/class=name`).
///
/// [`bind_devices`] runs after the clone, too late to refuse anything: a node it
/// cannot give is skipped and the container starts without it. That is why a
/// caller that has to answer «yes» or «no» BEFORE the container exists asks
/// here. The CRI is one: a kubelet that is told nothing believes its pod has the
/// GPU it was scheduled for.
pub fn check_device(spec: &str) -> std::result::Result<(), String> {
    if !spec.starts_with('/') {
        if !cdi::is_cdi_qualified(spec) {
            return Err("not a path and not a CDI name (vendor.com/class=name)".into());
        }
        return cdi::resolve_cdi_device(spec, &mut cdi::CdiEdits::default())
            .map_err(|e| e.to_string());
    }
    let (host, cont) = spec.split_once(':').unwrap_or((spec, spec));
    if !mount_target_safe(cont) {
        return Err(format!(
            "invalid container path '{cont}' (must be absolute, no '..')"
        ));
    }
    // `canonicalize`, so that `/dev/x/../mem` or a link to it is judged by what
    // it is and not by how it is spelled.
    let real = std::fs::canonicalize(host).map_err(|e| format!("{host}: {e}"))?;
    if is_forbidden_device(host) || is_forbidden_device(&real.to_string_lossy()) {
        return Err(format!(
            "{host}: raw memory/port access would compromise the host"
        ));
    }
    use std::os::unix::fs::FileTypeExt as _;
    let kind = std::fs::metadata(&real)
        .map_err(|e| format!("{host}: {e}"))?
        .file_type();
    if kind.is_block_device() {
        return Err(format!("{host}: block device (char devices only)"));
    }
    if !kind.is_char_device() {
        return Err(format!("{host}: not a device node"));
    }
    Ok(())
}

#[cfg(test)]
mod check_device_tests {
    use super::check_device;

    #[test]
    fn a_char_device_is_accepted_and_what_the_engine_would_skip_is_refused() {
        assert_eq!(check_device("/dev/null"), Ok(()));
        assert_eq!(check_device("/dev/null:/dev/other"), Ok(()));
        for (spec, why) in [
            ("/dev/delonix-no-such-node", "No such file"),
            ("/dev", "not a device node"),
            ("/dev/null:/dev/../etc/passwd", "invalid container path"),
            ("null", "not a CDI name"),
        ] {
            let e = check_device(spec).expect_err(spec);
            assert!(e.contains(why), "{spec}: {e}");
        }
    }

    /// `/dev/mem` through a link is still `/dev/mem`. Where the node does not
    /// exist (a container, some kernels) the refusal is for that instead.
    #[test]
    fn a_link_to_a_forbidden_node_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("innocent");
        std::os::unix::fs::symlink("/dev/mem", &link).unwrap();
        assert!(check_device(link.to_str().unwrap()).is_err());
    }

    #[test]
    fn a_cdi_name_no_spec_declares_is_refused() {
        assert!(check_device("example.invalid/gpu=0").is_err());
    }
}

/// Mounts the container's overlay when `rootfs` is an overlay `merged/` prepared
/// by `ImageStore::prepare_overlay` (marked by a sibling `overlay-lowers` file).
/// A no-op for a flat rootfs, so the legacy and root-mode paths are untouched.
///
/// **This has to run HERE and cannot run in the CLI.** In rootless the engine is
/// an unprivileged uid on the host and `mount(2)` is EPERM; inside the clone we
/// are the user namespace's creator and hold full caps over it — the same window
/// that already lets `setup_rootfs` bind-mount and `pivot_root`. Measured on
/// this host (kernel 7.0): an unprivileged `mount -t overlay` inside
/// `unshare --user --map-root-user --mount` succeeds, reads through to the
/// lower, and sends writes to the upper.
///
/// The lower stack stays READ-ONLY by construction, which is what makes sharing
/// one extracted layer across containers safe: overlayfs copies a file up before
/// the first write and records deletions as whiteouts in the upper. Verified
/// against a container running as uid 0 in its user namespace — after writing to
/// and unlinking a lower file, the lower kept the same inode and the same bytes.
/// Public because a SECOND caller needs the exact same mount: `cmd::mapped::ovlhold`
/// remounts a stopped container's overlay inside a throwaway namespace so `cp`/
/// `commit` can read it. Two copies of the option string would diverge the day the
/// layout changes, and the divergence would only show as a container reading a
/// tree that is not the one it runs against.
///
/// **Mounted through the NEW mount API** (`fsopen`/`fsconfig`/`fsmount`/
/// `move_mount`, Linux 5.2+; overlayfs's incremental `lowerdir+` append since
/// 6.5) — one `fsconfig()` call per lower directory, never one joined
/// `"lowerdir=a:b:c"` string. The classic single-call `mount(2)` this replaced
/// packs every option into ONE `data` argument capped at `PAGE_SIZE` (4096
/// bytes on this architecture): past that the kernel truncates it in silence
/// instead of erroring, and the truncated last path then fails to resolve —
/// measured live, in this exact rootless `unshare --user --map-root-user
/// --mount` sandbox, with a synthetic 100-layer overlay (ADR-0037): a classic
/// mount with 20 real layer paths (4084 bytes) succeeds, 30 (5994 bytes)
/// fails with a bare `ENOENT` — the exact symptom a real build against
/// `paketobuildpacks/builder-jammy-base` (91 layers, ~8.8 KB) hit. The new API
/// mounted that same 100-layer case (19 KB of raw path data) correctly in the
/// same sandbox, whiteout/copy-up semantics included.
pub fn mount_overlay_if_marked(rootfs: &str) -> nix::Result<()> {
    let merged = std::path::Path::new(rootfs);
    let Some(base) = merged.parent() else {
        return Ok(());
    };
    let marker = base.join("overlay-lowers");
    if !marker.exists() {
        return Ok(()); // flat rootfs (legacy or root mode) — nothing to mount
    }
    // Fail closed: the marker says this container HAS no usable tree until the
    // overlay is up. Falling through would `pivot_root` into an empty `merged/`
    // and the container would start against a rootfs with no image in it.
    let lowers = std::fs::read_to_string(&marker).map_err(|_| nix::errno::Errno::EIO)?;
    let lower_paths: Vec<&str> = lowers.lines().filter(|l| !l.is_empty()).collect();
    if lower_paths.is_empty() {
        return Err(nix::errno::Errno::EINVAL);
    }
    // Recreate the scratch directories rather than assuming they survived. On
    // `stop`, `unmount_rootfs` deletes `merged/` and `work/` — they hold no state
    // — and keeps only `upper/`, which is the container's data. A `start` then
    // arrives with the mountpoint and the workdir gone, and overlayfs needs both
    // to exist (ENOENT for the target, EINVAL for a missing workdir). Doing it
    // here rather than in `start` keeps the mount self-sufficient: every path
    // that reaches this function gets a working overlay, whatever cleanup ran
    // before it. `upper/` is deliberately NOT created — if it is missing, this
    // container's writes are gone and the honest outcome is the mount failing.
    //
    // A `volatile` overlay (ADR-0056, marker written for `--rm`) leaves
    // `work/work/incompat/volatile` behind, and the kernel refuses to mount that
    // workdir again even after a clean unmount. A `--rm` container can still be
    // mounted twice — `--restart` re-creates it over the same directory — so the
    // workdir is emptied first. It is scratch: nothing in it is state.
    let volatile = base.join("overlay-volatile").exists();
    if volatile {
        let _ = std::fs::remove_dir_all(base.join("work"));
    }
    for d in ["merged", "work"] {
        let _ = std::fs::create_dir_all(base.join(d));
    }
    let upperdir = base.join("upper");
    let workdir = base.join("work");
    // Translate the OCI whiteouts baked into the lower layers (`.wh.<name>`,
    // `.wh..wh..opq`) into what the KERNEL overlay honours: char-dev 0:0
    // whiteouts and opaque directories, in per-container sidecar lowerdirs
    // interleaved into the stack. The shared per-digest layer dirs are left
    // untouched. See `build_whiteout_sidecars`.
    let (expanded_lowers, opaque) = build_whiteout_sidecars(base, &lower_paths);
    let userxattr = needs_userxattr(opaque, in_userns());
    let mounted = match fsopen_overlay(
        &expanded_lowers,
        &upperdir,
        &workdir,
        merged,
        volatile,
        userxattr,
    ) {
        // A kernel without `volatile` (before 5.10) refuses the flag with EINVAL:
        // the container still starts, without the optimisation (ADR-0056 D3).
        Err(e) if volatile && e == rustix::io::Errno::INVAL => fsopen_overlay(
            &expanded_lowers,
            &upperdir,
            &workdir,
            merged,
            false,
            userxattr,
        ),
        other => other,
    };
    mounted.map_err(|e| nix::errno::Errno::from_i32(e.raw_os_error()))
}

/// Whether the overlay keeps its marks in `user.overlay.*` instead of
/// `trusted.overlay.*`.
///
/// Always inside a user namespace, which may not set a `trusted.` xattr. The
/// kernel needs one to remove or rename a directory that exists in a lower
/// layer: it first marks the directory opaque. Without the option that failed
/// with `EIO` halfway, so `rm -r` of anything the image ships left an emptied
/// directory behind and `pip install --upgrade` broke a build (#1777).
///
/// In the initial user namespace only for an opaque directory this engine
/// synthesised, whose mark is a `user.` one.
fn needs_userxattr(synthesised_opaque: bool, in_userns: bool) -> bool {
    synthesised_opaque || in_userns
}

/// The new-mount-API half of [`mount_overlay_if_marked`] — split out so the
/// per-layer loop is the only thing that differs from the classic call it
/// replaced, and so `rustix::io::Errno` never leaks past this function (the
/// two callers of `mount_overlay_if_marked` and the rest of this file all
/// speak `nix::errno::Errno`; converting once at the boundary above keeps it
/// that way instead of spreading two error types through the caller side).
fn fsopen_overlay(
    lowers: &[String],
    upperdir: &std::path::Path,
    workdir: &std::path::Path,
    target: &std::path::Path,
    volatile: bool,
    userxattr: bool,
) -> rustix::io::Result<()> {
    use rustix::mount::{
        fsconfig_create, fsconfig_set_flag, fsconfig_set_string, fsmount, fsopen, move_mount,
        FsMountFlags, FsOpenFlags, MountAttrFlags, MoveMountFlags,
    };
    let fs = fsopen("overlay", FsOpenFlags::FSOPEN_CLOEXEC)?;
    // Highest layer first, same order `lower_dirs`/the old joined string
    // always used — overlayfs reads `lowerdir+` appends in the order given,
    // identically to the old colon-joined list.
    for lower in lowers {
        fsconfig_set_string(&fs, "lowerdir+", lower.as_str())?;
    }
    fsconfig_set_string(&fs, "upperdir", upperdir.to_string_lossy().as_ref())?;
    fsconfig_set_string(&fs, "workdir", workdir.to_string_lossy().as_ref())?;
    if volatile {
        fsconfig_set_flag(&fs, "volatile")?;
    }
    // Tells overlayfs to read whiteout/opaque markers from the `user.overlay.*`
    // xattr namespace instead of `trusted.overlay.*`. An unprivileged user (even
    // root inside a user namespace) cannot set `trusted.*`, so the opaque dirs
    // this engine synthesises for OCI `.wh..wh..opq` markers are tagged
    // `user.overlay.opaque` and are only honoured under this flag (podman's
    // rootless default). See `needs_userxattr`.
    if userxattr {
        fsconfig_set_flag(&fs, "userxattr")?;
    }
    fsconfig_create(&fs)?;
    let mount_fd = fsmount(&fs, FsMountFlags::FSMOUNT_CLOEXEC, MountAttrFlags::empty())?;
    move_mount(
        &mount_fd,
        "",
        rustix::fs::CWD,
        target.to_string_lossy().as_ref(),
        MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH,
    )
}

/// A whiteout marker found inside an extracted image layer: `rel` is its path
/// relative to the layer root, `opaque` tells apart the two OCI kinds — a
/// per-file deletion (`<dir>/.wh.<name>`) from an opaque directory
/// (`<dir>/.wh..wh..opq`, which hides everything the lower layers put in `<dir>`).
struct Whiteout {
    rel: std::path::PathBuf,
    opaque: bool,
}

/// Synthesises the kernel-honoured whiteouts for the OCI whiteouts baked into
/// `lowers` and returns the lower stack to actually mount, plus whether any
/// opaque directory was produced (so the caller knows to pass `userxattr`).
///
/// # Why this exists
///
/// An image records a deletion as a FILE in the layer that makes it:
/// `.wh.<name>` removes `<name>` from the layers below, `.wh..wh..opq` makes a
/// directory opaque. A userspace unpack writes those files verbatim into the
/// per-digest layer cache. The KERNEL overlay driver does not read the `.wh.`
/// naming convention at all — it honours a whiteout only as a character device
/// `0:0`, and an opaque directory only as an `overlay.opaque` xattr — so the
/// markers leak into the merged rootfs as unreadable `000`-root files and the
/// deletions they encode never happen (measured: `rabbitmq:4.0-management-alpine`
/// exits 1 with `failed_to_parse_configuration_file`, its config loader tripping
/// over `/etc/rabbitmq/conf.d/.wh.20-...conf`).
///
/// # How
///
/// The shared per-digest layer directories are immutable and cannot be touched.
/// For each layer `Li` that carries whiteouts, up to two throwaway sidecar
/// directories are built under `<base>/wh/` and spliced into the stack around
/// `Li` (highest-first order: `[Ai, Li, Bi]`):
///
/// - `Ai`, directly ABOVE `Li`, carries char-dev `0:0` whiteouts. For a file
///   whiteout it gets one at the TARGET (to delete the lower copy) and one at the
///   marker path itself (so the `.wh.` file does not show in the merge). Above
///   `Li` so a higher layer that re-adds the same path still wins, and so the
///   marker that lives in `Li` is covered.
/// - `Bi`, directly BELOW `Li`, carries an opaque directory per `.wh..wh..opq`.
///   Below `Li` on purpose: an opaque dir hides everything in the layers UNDER
///   it, so placing it under `Li` hides the lower layers' contents while `Li`'s
///   own entries in that directory survive — exactly the OCI opaque semantics.
///   The opaque marker itself is hidden by a char-dev in `Ai`.
///
/// Sidecars are per-container and rebuilt on every mount (a handful of `mknod`s);
/// `mknod` of a char-dev `0:0` and setting a `user.*` xattr are both allowed for
/// the user-namespace root this runs as. Best-effort per marker: a whiteout that
/// cannot be synthesised is skipped rather than failing the whole mount.
fn build_whiteout_sidecars(base: &std::path::Path, lowers: &[&str]) -> (Vec<String>, bool) {
    let wh_root = base.join("wh");
    // A previous start of this same container may have left sidecars behind
    // (`unmount_rootfs` keeps `upper/` and does not know about `wh/`). Rebuild
    // from scratch so a stale sidecar can never shadow the current layers.
    let _ = std::fs::remove_dir_all(&wh_root);
    let mut expanded: Vec<String> = Vec::with_capacity(lowers.len());
    let mut any_opaque = false;
    for (i, lower) in lowers.iter().enumerate() {
        let plan = plan_layer(&layer_whiteouts(std::path::Path::new(lower)));
        let above = wh_root.join(format!("a{i}"));
        let below = wh_root.join(format!("b{i}"));
        let mut has_above = false;
        let mut has_below = false;
        for rel in &plan.above_whiteouts {
            has_above |= mknod_whiteout(&above.join(rel)).is_ok();
        }
        for rel in &plan.below_opaque {
            if set_opaque_dir(&below.join(rel)).is_ok() {
                has_below = true;
                any_opaque = true;
            }
        }
        // Highest-first: the synthesised deletions sit directly above their
        // layer, the opaque dirs directly below it.
        if has_above {
            expanded.push(above.to_string_lossy().into_owned());
        }
        expanded.push((*lower).to_string());
        if has_below {
            expanded.push(below.to_string_lossy().into_owned());
        }
    }
    (expanded, any_opaque)
}

/// What one layer's whiteouts translate to, as sidecar-relative paths. PURE — the
/// decomposition is here so it can be tested without the privilege `mknod`/`setxattr`
/// need. See [`build_whiteout_sidecars`] for how the two sets are placed in the stack.
struct LayerPlan {
    /// Char-dev `0:0` whiteouts for the ABOVE sidecar: per file whiteout, the
    /// target to delete AND the marker to hide; per opaque dir, the opq marker.
    above_whiteouts: Vec<std::path::PathBuf>,
    /// Directories for the BELOW sidecar to tag opaque.
    below_opaque: Vec<std::path::PathBuf>,
}

fn plan_layer(whs: &[Whiteout]) -> LayerPlan {
    let mut above = Vec::new();
    let mut below = Vec::new();
    for w in whs {
        if !is_confined_rel(&w.rel) {
            continue;
        }
        if w.opaque {
            if let Some(dir) = w.rel.parent() {
                below.push(dir.to_path_buf());
            }
            // Hide the `.wh..wh..opq` marker file itself.
            above.push(w.rel.clone());
        } else {
            // `<dir>/.wh.<name>` → delete `<dir>/<name>` from the lower layers...
            if let (Some(dir), Some(name)) = (
                w.rel.parent(),
                w.rel
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix(".wh.")),
            ) {
                above.push(dir.join(name));
            }
            // ...and hide the marker file itself.
            above.push(w.rel.clone());
        }
    }
    LayerPlan {
        above_whiteouts: above,
        below_opaque: below,
    }
}

/// The whiteouts in one extracted layer, cached next to it so a large image is
/// only ever walked once. The cache key is the layer's content-addressed digest,
/// so it never goes stale; a missing or unreadable cache just means another walk.
fn layer_whiteouts(layer: &std::path::Path) -> Vec<Whiteout> {
    let cache = layer.with_file_name(format!(
        "{}.whiteouts",
        layer.file_name().unwrap_or_default().to_string_lossy()
    ));
    if let Ok(text) = std::fs::read_to_string(&cache) {
        return parse_whiteout_cache(&text);
    }
    let whs = walk_whiteouts(layer);
    write_whiteout_cache(&cache, &whs);
    whs
}

/// Walks `layer` and collects every `.wh.`-prefixed entry. Does not descend into
/// a whiteout entry (a layer never has children under one) or follow symlinks.
fn walk_whiteouts(layer: &std::path::Path) -> Vec<Whiteout> {
    let mut out = Vec::new();
    let mut stack = vec![layer.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name();
            let name = name.to_string_lossy();
            let is_whiteout = name.starts_with(".wh.");
            if is_whiteout {
                if let Ok(rel) = e.path().strip_prefix(layer) {
                    out.push(Whiteout {
                        rel: rel.to_path_buf(),
                        opaque: name == ".wh..wh..opq",
                    });
                }
            } else if ft.is_dir() {
                stack.push(e.path());
            }
        }
    }
    out
}

/// `<kind> <rel>` per line, `o` opaque or `f` file. `rel` runs to end-of-line, so
/// a marker whose name contains a space is preserved.
fn parse_whiteout_cache(text: &str) -> Vec<Whiteout> {
    text.lines()
        .filter_map(|line| {
            let (kind, rel) = line.split_once(' ')?;
            let opaque = match kind {
                "o" => true,
                "f" => false,
                _ => return None,
            };
            Some(Whiteout {
                rel: std::path::PathBuf::from(rel),
                opaque,
            })
        })
        .collect()
}

/// Writes the cache atomically (temp + rename) so a concurrent start never reads
/// a half-written file. Best-effort: a failure just costs the next start a walk.
fn write_whiteout_cache(cache: &std::path::Path, whs: &[Whiteout]) {
    let mut body = String::new();
    for w in whs {
        body.push_str(if w.opaque { "o " } else { "f " });
        body.push_str(&w.rel.to_string_lossy());
        body.push('\n');
    }
    let tmp = cache.with_extension(format!("whiteouts.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, body.as_bytes()).is_ok() && std::fs::rename(&tmp, cache).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// A relative path is safe to splice under a sidecar only if every component is a
/// plain name — no `..`, no root — so a crafted marker path cannot escape it.
fn is_confined_rel(rel: &std::path::Path) -> bool {
    !rel.as_os_str().is_empty()
        && rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Creates a char-dev `0:0` at `path` (an overlay whiteout), making its parents.
fn mknod_whiteout(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let c = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `c` is a valid NUL-terminated path owned by this frame; a char
    // device with rdev 0 is overlayfs's whiteout, and `mode` 0 matches the
    // `000` the image's own marker carried.
    let r = unsafe { libc::mknod(c.as_ptr(), libc::S_IFCHR, 0) };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Creates `dir` and tags it `user.overlay.opaque=y` (honoured under `userxattr`).
fn set_opaque_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let c = CString::new(dir.as_os_str().as_encoded_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let name = CString::new("user.overlay.opaque").expect("static xattr name has no NUL");
    // SAFETY: `c` and `name` are valid NUL-terminated C strings owned by this
    // frame; the value/len pair points at a one-byte buffer that outlives the call.
    let r = unsafe { libc::setxattr(c.as_ptr(), name.as_ptr(), b"y".as_ptr().cast(), 1, 0) };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Mount-ordering depth of a target (see the sort in `setup_rootfs`): the
/// number of path components, with any trailing slash trimmed first so a parent
/// written `/a/b/` sorts BEFORE its child `/a/b/c` instead of tying with it.
/// Stable-sorting by this lifts every parent above its own descendants and
/// leaves siblings in arrival order.
fn mount_target_depth(target: &str) -> usize {
    target.trim_end_matches('/').matches('/').count()
}

/// Mounts the container rootfs and does `pivot_root` (runs INSIDE the `clone`).
// The last one in this crate: `setup_rootfs` runs BEFORE the spec is
// destructured, so it takes the pieces individually. Group it the way
// `container_init` was grouped if it grows again.
#[allow(clippy::too_many_arguments)]
fn setup_rootfs(
    rootfs: &str,
    hostname: &str,
    mounts: &[Mount],
    userns: bool,
    devices: &[String],
    sysctls: &[String],
    host_pid: bool,
    privileged: bool,
    has_own_netns: bool,
    has_own_ipcns: bool,
    has_own_utsns: bool,
) -> nix::Result<()> {
    // Only set the hostname when we own a UTS namespace. Under `--uts host` the
    // UTS ns is the host's, and `sethostname` there would rename the host (and
    // fails EPERM for a rootless user anyway) — so it is skipped entirely.
    if has_own_utsns {
        sethostname(hostname)?;
    }
    // Root propagation. `MS_PRIVATE` severs every link with the host's mount
    // tree, which is the right default and stays the default — but it also makes
    // `rslave`/`rshared` on any individual mount a no-op, because there is no
    // peer group left to receive events from. `MS_SLAVE` keeps the one-way link
    // host→container needs. The two-way choice for those lives in
    // `root_propagation`, pure and unit-tested.
    //
    // `rshared` (bidirectional) is the exception, and its whole shape is dictated
    // by what `/proc/self/mountinfo` showed on a golden VM (ADR-0093), not theory.
    // Two forces pull opposite ways:
    //
    //  - A volume only lands as a PEER of the host source's group (`shared:N`, so
    //    a mount made inside the container reaches the host) when the host source
    //    keeps the peer group it was cloned with AND the bind's DESTINATION parent
    //    — the rootfs — is shared at bind time.
    //  - Any RECURSIVE propagation change on `/` destroys the first condition: it
    //    would drag the host source's own mount out of its peer group (to slave or
    //    private), and a mount can never REJOIN a peer group once it leaves. A
    //    rec-SHARED `/` keeps the source but then leaks the container's OWN mounts
    //    (overlay, `/dev`, the leaf cgroup) back to the host namespace where the
    //    CRI server runs — measured to break the cgroup setup there (`cgroup:
    //    could not create delonix.slice/...`): the blast radius the ADR warned of.
    //
    // So for `rshared` the root is NOT touched recursively at all. The host source
    // keeps its cloned `shared:N` group untouched; isolation of the container's
    // own mounts is confined to the rootfs subtree by making the mount that
    // ENCLOSES the rootfs (e.g. `/run` under the CRI) PRIVATE — nothing the
    // container mounts beneath it escapes. The rootfs is then bound and made
    // shared so the volumes bind as peers (see below), and `/` is made private
    // (non-recursively) only just before `pivot_root`, which refuses a shared
    // current root.
    let rshared_rootfs = mounts.iter().any(Mount::is_rshared);
    if rshared_rootfs {
        if let Some(enc) = enclosing_mount_point(rootfs) {
            mount(
                None::<&str>,
                enc.as_str(),
                None::<&str>,
                MsFlags::MS_PRIVATE,
                None::<&str>,
            )?;
        }
    } else {
        mount(
            None::<&str>,
            "/",
            None::<&str>,
            root_propagation(mounts),
            None::<&str>,
        )?;
    }
    // AFTER the root propagation (so the overlay never escapes into the host's
    // mount tree) and BEFORE the bind below, which needs `rootfs` to already
    // hold the merged image.
    mount_overlay_if_marked(rootfs)?;
    mount(
        Some(rootfs),
        rootfs,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )?;
    if rshared_rootfs {
        // rootfs → shared: the volumes bound below join the host source's peer
        // group through it (its enclosing mount is private, so this does not leak).
        mount(
            None::<&str>,
            rootfs,
            None::<&str>,
            MsFlags::MS_SHARED,
            None::<&str>,
        )?;
    }
    // clean /dev with the essential nodes (tmpfs + bind of the host's real device nodes:
    // the only way to have real `crw-rw-rw-` without CAP_MKNOD). Without a user ns it runs HERE,
    // before pivot_root, as real root and while the host's `/dev` is the root. With
    // a user ns it is done AFTER setuid (otherwise the tmpfs would be owned by `overflow`); the
    // host nodes remain accessible in pivot_root's old root — see the caller of
    // setup_rootfs and setup_dev_userns.
    if !userns {
        setup_dev(rootfs)?;
        bind_devices("", rootfs, devices); // --device (host's real nodes)
    }
    // Volumes and bind mounts: injected BEFORE pivot_root, over the rootfs.
    //
    // A source that does not exist is reported BY NAME, and all of them at
    // once, before anything is mounted.
    //
    // Found in production: a container with five bind mounts stopped starting
    // and said only `failed to prepare the rootfs: ENOENT: No such file or
    // directory`. The cause was one `-v` whose host path had been removed (a
    // git worktree), and the only way to learn WHICH was to read the JSON
    // record by hand — for a condition the engine already knows. `bind_volume`
    // returns a bare errno and has no room to say more, so the check belongs
    // here, before the loop.
    let missing: Vec<&str> = mounts
        .iter()
        .filter(|m| {
            !m.optional && !m.source.is_empty() && !std::path::Path::new(&m.source).exists()
        })
        .map(|m| m.source.as_str())
        .collect();
    if !missing.is_empty() {
        eprintln!(
            "delonix: these bind-mount sources no longer exist on the host:\n  {}",
            missing.join("\n  ")
        );
        return Err(nix::errno::Errno::ENOENT);
    }
    // ... except the ones aimed under `/sys`, which the engine mounts further
    // down and would bury (or duplicate) what this loop placed inside it. They
    // are applied by `bind_sys_mounts` once `/sys` is final — see
    // `target_under_sys`.
    let (sys_mounts, mut early_mounts): (Vec<&Mount>, Vec<&Mount>) =
        mounts.iter().partition(|m| target_under_sys(&m.target));
    // Shallower targets FIRST, so a child mount lands ON TOP of its parent
    // instead of being buried by it. runc does the same (it sorts by cleaned
    // destination). Measured on the Cilium agent's `cilium-envoy`: the pod binds
    // `/var/run/cilium/envoy/` READ-ONLY and `/var/run/cilium/envoy/sockets`
    // READ-WRITE, and the kubelet lists the read-write child BEFORE the
    // read-only parent — so applying them in arrival order put the RO parent
    // over the RW child, and Envoy died with «cannot bind
    // '/var/run/cilium/envoy/sockets/admin.sock': Read-only file system». A
    // stable sort by path depth keeps arrival order among siblings and only
    // lifts parents above their own descendants.
    early_mounts.sort_by_key(|m| mount_target_depth(&m.target));
    seed_empty_volumes(rootfs, &early_mounts)?;
    for m in early_mounts {
        // A target under `/proc` is mounted here and then COVERED by the
        // `/proc` the engine mounts further down — measured, and deliberately
        // not reordered: see the note above `mount_entries_at` for why
        // deferring it the way `/sys` is deferred would defeat
        // `mask_proc_paths`. Saying so is the whole remedy that is available
        // cheaply, and it goes through the same one sentence every other
        // did-not-land mount uses, so no new print site appears.
        if target_under_proc(&m.target) {
            warn_mount(
                m,
                "shadowed by the engine's own /proc and not visible in the container \
                 (mount it at a path outside /proc, e.g. /host/proc/...)",
            );
        }
        match bind_volume(rootfs, m) {
            Ok(()) => {}
            // An engine-injected mount that does not fit this image degrades
            // the container; it does not break it. Named, never silent — see
            // `warn_mount`, which now says this for the late `/sys` pass too.
            Err(e) if m.optional => {
                warn_mount(
                    m,
                    &format!("skipped ({e}); the container starts without it"),
                );
            }
            Err(e) => return Err(e),
        }
    }
    // Best-effort ld cache refresh for any driver libraries a CDI-derived
    // mount just injected (e.g. `libcuda.so.*` from `--gpus nvidia`/`--device
    // nvidia.com/gpu=...`) — a deliberately simpler substitute for executing
    // a real CDI spec's own `createContainer` hook (`nvidia-ctk hook
    // update-ldcache`, which needs the OCI-hook-stdin-state protocol this
    // engine doesn't implement). `rootfs` is still a normal host path here
    // (pre-`pivot_root`), so `ldconfig -r <rootfs>` scopes the cache rebuild
    // to the container's own view without needing to be inside it. Skipped
    // silently if `ldconfig` isn't on the host — never blocks a container
    // with no injected libraries over this.
    // ...but only when the image has a glibc loader cache to refresh. A
    // musl/scratch rootfs (alpine, distroless-static) has no `/etc/ld.so.cache`,
    // so `ldconfig -r` scans the lib dirs and does nothing useful — skipping it
    // removes a subprocess spawn and a filesystem scan from EVERY such
    // container's start (profiled as a measurable slice of the isolated-net
    // start cost). For glibc images the behaviour is unchanged: the cache exists,
    // so the CDI/driver-lib refresh still runs.
    if std::path::Path::new(&format!("{rootfs}/etc/ld.so.cache")).exists() {
        let _ = std::process::Command::new("ldconfig")
            .arg("-r")
            .arg(rootfs)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let put_old = format!("{rootfs}/.delonix_old");
    let _ = std::fs::create_dir_all(&put_old);
    // Essential mount points: MINIMAL images (e.g. the Kubernetes `e2e-test-images`)
    // may not bring `/proc` and `/sys`; create them on the overlay
    // (writable) BEFORE pivot_root, otherwise the `mount` of /proc fails with ENOENT and
    // the container does not start. It is what runc/Docker do (they create the mountpoints).
    let _ = std::fs::create_dir_all(format!("{rootfs}/proc"));
    let _ = std::fs::create_dir_all(format!("{rootfs}/sys"));
    // `rshared` only: the rootfs was made SHARED so the volumes joined the host
    // source's peer group, and `/` is still at its cloned (shared) propagation
    // because the root was deliberately not touched recursively. `pivot_root`
    // refuses to run while the CURRENT root is shared (`EINVAL`), so make `/`
    // private now that every volume is bound — non-recursively, so the volumes
    // (mounts of their own) keep `shared:N`. The rootfs itself is reverted to
    // private too (tidy; the new root's PARENT, the overlay, was already made
    // private via the enclosing-mount step before the self-bind).
    if rshared_rootfs {
        mount(
            None::<&str>,
            rootfs,
            None::<&str>,
            MsFlags::MS_PRIVATE,
            None::<&str>,
        )?;
        mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_PRIVATE,
            None::<&str>,
        )?;
    }
    chdir(rootfs)?;
    pivot_root(".", ".delonix_old")?;
    chdir("/")?;
    if host_pid {
        // Sharing the host's pidns, the kernel refuses to mount a NEW procfs (the
        // "fully visible" rule → EPERM); we bind the host's /proc (preserved in the old
        // root by pivot_root), which already has the correct view of the processes.
        mount(
            Some("/.delonix_old/proc"),
            "/proc",
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        )?;
    } else {
        mount(
            Some("proc"),
            "/proc",
            Some("proc"),
            MsFlags::empty(),
            None::<&str>,
        )?;
    }
    // --sysctl: BEFORE /proc/sys becomes read-only (B13).
    apply_sysctls(sysctls, has_own_netns, has_own_ipcns);
    // `mask_proc_paths` used to run HERE; it moved to `container_init`, beside
    // `apply_masked_paths`/`apply_readonly_paths` — the place this file already
    // documents for mask work — so a failure can NAME the path it could not
    // mask: this function returns `nix::Result`, and an `Errno` has no room for
    // one. The order that matters is unchanged: `apply_sysctls` above still runs
    // before anything makes `/proc/sys` read-only.
    //
    // `/sys` READ-ONLY (B13): prevents writing to kernel/device controls
    // from the container. nosuid/nodev/noexec for defense. (Skips if there is no /sys.)
    // --privileged EXCEPTION: `/sys` RW + `cgroup2` RW delegated, so the systemd inside
    // the container (Kind nodes) can create and manage sub-cgroups. Only with `--privileged`.
    let sys_base = MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC;
    let fresh_sysfs = mount(
        Some("sysfs"),
        "/sys",
        Some("sysfs"),
        if privileged {
            sys_base
        } else {
            sys_base | MsFlags::MS_RDONLY
        },
        None::<&str>,
    );
    if fresh_sysfs.is_err() && privileged {
        // Mounting a NEW sysfs in a user ns is only permitted if the userns OWNS the
        // netns — with `--net host` (the default) it does not, and the kernel returns EPERM,
        // leaving /sys EMPTY (this is what prevented kindest/node from starting:
        // without /sys/fs/cgroup, the kind entrypoint "detects cgroup v1" and dies).
        // Fallback = what rootless runc does: recursive bind of the host's /sys,
        // preserved in the old root by pivot_root. Only in --privileged (Docker
        // semantics: --privileged exposes the host's /sys RW); non-privileged keeps the
        // usual behavior (no /sys — never expose the host's without asking).
        let _ = mount(
            Some("/.delonix_old/sys"),
            "/sys",
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        );
    }
    if privileged {
        // cgroup2 RW over /sys/fs/cgroup. With CLONE_NEWCGROUP, the view is
        // rooted at the container's cgroup (delegated by the host — cgroup v2
        // Delegate=yes prerequisite). nsdelegate lets systemd manage its subtree.
        // NOTE: we are already AFTER pivot_root — the mountpoint is created at
        // `/sys/fs/cgroup` (the earlier `{rootfs}/...` no longer resolved here, and the
        // create_dir_all failed silently).
        let _ = std::fs::create_dir_all("/sys/fs/cgroup");
        let _ = mount(
            Some("cgroup2"),
            "/sys/fs/cgroup",
            Some("cgroup2"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
            Some("nsdelegate"),
        );
    }
    // The caller's own mounts under `/sys`, LAST: `/sys` is final now, so each
    // one lands exactly once and on top — an explicit mount from the caller
    // wins over the `cgroup2` just above it, the same precedence an ordered
    // runc spec gives. The host sources are still reachable in the old root
    // (unmounted below, or by the caller under a user ns).
    bind_sys_mounts("/.delonix_old", &sys_mounts)?;
    // With a user ns the old root is unmounted only AFTER setuid + setup_dev_userns
    // (which needs it to wire the host's real nodes into /dev) — done in the caller.
    if !userns {
        detach_old_root("/.delonix_old", rshared_rootfs)?;
    }
    Ok(())
}

/// Lazily detaches the pivoted-away old root tree.
///
/// For an `rshared` container the root was deliberately left at its cloned (often
/// SHARED) propagation so the host source keeps its peer group — which means this
/// `MNT_DETACH` would, through that sharing, propagate the unmount of EVERY old
/// submount (`/`, `/run`, `/sys/fs/cgroup`, …) back out to the host mount
/// namespace where the engine runs, tearing down the host's own `/sys/fs/cgroup`
/// (measured: the next container's `cgroup: could not create delonix.slice/...`,
/// ADR-0093). Making the old tree `MS_REC|MS_PRIVATE` first severs that
/// propagation; the container's volumes live under the NEW root, not here, so they
/// keep their peer group untouched. The other modes already rec-slaved the root,
/// so the detach never propagated — the extra call is a harmless reaffirmation.
fn detach_old_root(old: &str, rshared: bool) -> nix::Result<()> {
    if rshared {
        mount(
            None::<&str>,
            old,
            None::<&str>,
            MsFlags::MS_REC | MsFlags::MS_PRIVATE,
            None::<&str>,
        )?;
    }
    umount2(old, MntFlags::MNT_DETACH)?;
    let _ = std::fs::remove_dir(old);
    Ok(())
}

/// Masks the `/proc` entries that give host control: `sysrq-trigger`
/// (can cause host panic/reboot) and `kcore` (kernel memory). Wires them to
/// `/dev/null`/read-only. Best-effort: runs before seccomp, with caps still
/// present. (Replicates Docker's *masked paths*.)
///
/// `/proc/sys` is made read-only only when [`proc_sys_read_only`] says so —
/// see there for why a privileged container keeps it writable.
///
/// **Fail-closed, and every one of these used to be `let _ =`.** These are the
/// engine's OWN defaults rather than something the caller named, so the bar is
/// different from `apply_masked_paths`: a path that is NOT PRESENT is skipped,
/// because `/proc/kcore` is absent on plenty of kernels and refusing there would
/// trade a silence gap for an availability gap. A path that EXISTS and cannot be
/// masked refuses the container — the caller would otherwise get `sysrq-trigger`
/// writable, kernel RAM readable, or (worst, because the first bind succeeds and
/// the remount is what fails) a `/proc/sys` that looks mounted and still writes
/// the HOST's sysctls.
fn mask_proc_paths(privileged: bool, host_pid: bool) -> std::result::Result<(), String> {
    // bind /dev/null over sysrq-trigger -> writes go to the void.
    if std::fs::metadata("/proc/sysrq-trigger").is_ok() {
        mount(
            Some("/dev/null"),
            "/proc/sysrq-trigger",
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .map_err(|e| format!("could not mask '/proc/sysrq-trigger': {e}"))?;
    }
    // /proc/kcore (image of the kernel RAM): make it inaccessible.
    if std::fs::metadata("/proc/kcore").is_ok() {
        mount(
            Some("/dev/null"),
            "/proc/kcore",
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .map_err(|e| format!("could not mask '/proc/kcore': {e}"))?;
    }
    if !proc_sys_read_only(privileged) {
        return Ok(());
    }
    // /proc/sys read-only (prevents changing host sysctls). Two steps, and the
    // SECOND is the one that must not be ignored: without it the bind above
    // leaves `/proc/sys` writable behind a mount that looks right.
    if std::fs::metadata("/proc/sys").is_ok() {
        let masked = mount(
            Some("/proc/sys"),
            "/proc/sys",
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .and_then(|_| {
            mount(
                None::<&str>,
                "/proc/sys",
                None::<&str>,
                MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
                None::<&str>,
            )
        });
        if let Err(e) = masked {
            // `--host-pid` makes `/proc` a RECURSIVE BIND of the host's `/proc`
            // (the kernel refuses a fresh procfs in the host's pidns, see
            // `setup_rootfs`), so `/proc/sys` carries the host's submounts and
            // this self-bind fails `EINVAL` in a rootless user namespace —
            // aborting a container Docker/Podman would have started (`run --pid
            // host` died, worked only with `--privileged`). It is NOT a hole to
            // leave it writable here: as `proc_sys_read_only` documents, a user
            // namespace already refuses writes to the init-ns sysctls, so the
            // writable view changes nothing an unprivileged container could do.
            // So: DEGRADE to a warning under `--host-pid`, but stay FAIL-CLOSED
            // when `/proc` is our own fresh procfs (`!host_pid`), where the
            // remount is expected to work and a failure is a real fault.
            if ro_failure_is_tolerable(host_pid, "/proc/sys") {
                eprintln!(
                    "delonix: /proc/sys left writable under --host-pid — the shared host /proc \
                     cannot be remounted read-only rootless ({e}); the user namespace still \
                     refuses writes to the host's sysctls"
                );
            } else {
                return Err(format!("could not make '/proc/sys' read-only: {e}"));
            }
        }
    }
    Ok(())
}

/// Whether the engine itself remounts `/proc/sys` read-only.
///
/// Not for a privileged container. This remount is a SECOND mechanism, apart
/// from `readonly_paths`: the CRI stopped forwarding the kubelet's
/// `readonly_paths` for `privileged: true` (issue #237), and the CLI never
/// applies the defaults with `--privileged`, yet `/proc/sys` stayed read-only
/// because this one fired regardless. Measured on a kubeadm node (k8s 1.36.4,
/// `delonix-cri` as root): `kube-proxy` died in CrashLoopBackOff with
/// `open /proc/sys/net/netfilter/nf_conntrack_max: read-only file system`,
/// and `mountinfo` inside a `--privileged --net host` container showed exactly
/// one `ro` bind on `/proc/sys` (two without `--privileged`).
///
/// Writable `/proc/sys` is what `--privileged` means in Docker and runc. It
/// does not widen what an unprivileged user can do: in a user namespace the
/// kernel still refuses writes to sysctls owned by the initial namespace.
fn proc_sys_read_only(privileged: bool) -> bool {
    !privileged
}

/// Whether a FAILED read-only remount of `path` is tolerable (warn and carry on)
/// rather than fail-closed (abort the container).
///
/// Only under `--host-pid`, and only for a `/proc/*` subtree. That is the single
/// case the kernel forces on us: with the host's pidns shared it refuses a fresh
/// procfs ("fully visible" rule), so the engine binds the host's `/proc`
/// recursively, and a rootless user namespace then cannot remount those
/// host-owned, locked `/proc/*` submounts read-only (EINVAL/EPERM). Leaving them
/// writable is not a hole here: the user namespace already refuses the
/// host-level sysctl/PCI/IRQ writes the read-only guard existed to stop (see
/// `proc_sys_read_only`). Every other path, and the whole non-`--host-pid` case
/// (where `/proc` is our own fresh procfs), stays fail-closed. PURE.
fn ro_failure_is_tolerable(host_pid: bool, path: &str) -> bool {
    host_pid && path.starts_with("/proc/")
}

/// Base and size of the UID mapping for the user namespace: the container's
/// root (uid 0) becomes the uid `USERNS_UID_BASE` (unprivileged) on the
/// host. Without this, the container's root is the REAL host root.
pub const USERNS_UID_BASE: u32 = 100_000;
pub const USERNS_RANGE: u32 = 65_536;

/// The id a container sees for an id the HOST sees, under the rootless map this
/// engine writes (`0 <own> 1`, then `1 <base> USERNS_RANGE-1`): the invoking id
/// is 0, a subid is its offset into the range (from `base`), plus one. PURE.
///
/// An id outside both stays as it is: the container cannot see it as anything
/// (it reads as `nobody`), and inventing a number would be a guess.
///
/// `base` is this user's delegated subid START — the real one from
/// `/etc/subuid`/`/etc/subgid` (see [`rootless_subid_bases`]), NOT a fixed
/// constant: it is `USERNS_UID_BASE` only for whoever owns the first allocated
/// range.
pub fn container_id_of_with_base(host: u32, own: u32, base: u32) -> u32 {
    if host == own {
        0
    } else if (base..base + USERNS_RANGE - 1).contains(&host) {
        host - base + 1
    } else {
        host
    }
}

/// [`container_id_of_with_base`] using this user's real delegated UID base.
pub fn container_id_of(host: u32, own: u32) -> u32 {
    container_id_of_with_base(host, own, rootless_subid_bases().0)
}

/// [`container_id_of`] for a `(uid, gid)` pair as THIS process sees the host —
/// what a tar header packed outside the container's user namespace needs. Real
/// root has no map: the ids are already the container's.
pub fn container_ids(uid: u32, gid: u32) -> (u32, u32) {
    if !is_rootless() {
        return (uid, gid);
    }
    // SAFETY: geteuid/getegid have no preconditions.
    let (own_uid, own_gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    // UID and GID can have DIFFERENT subid starts (`/etc/subuid` vs
    // `/etc/subgid`), so translate each with its own base.
    let (ubase, gbase) = rootless_subid_bases();
    (
        container_id_of_with_base(uid, own_uid, ubase),
        container_id_of_with_base(gid, own_gid, gbase),
    )
}

/// Writes the uid/gid maps of a container with a user namespace (runs in the PARENT).
/// - **As root** (engine with `sudo`): maps the range `100000+65536` (container's
///   root = unprivileged uid on the host).
/// - **Rootless** (engine without `sudo`): maps a SINGLE uid — `0 <euid> 1` — because
///   without `newuidmap` (setuid helper) a non-root can only map its own uid.
fn write_userns_maps(pid: i32, want_range: bool) -> Result<()> {
    // SAFETY: geteuid/getegid have no preconditions.
    let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
    // ROOTLESS + image with USER≠0: the target uid (e.g. 1000) does NOT exist in a map of
    // a single uid. Maps a RANGE via `newuidmap`/`newgidmap` (setuid helpers that
    // consult /etc/subuid|subgid): container uid 0 → our euid, and 1..N → the
    // delegated subuids. This way the `setuid(1000)` inside the container becomes
    // valid. If the helpers/subuid do not exist, it falls back to the single-uid map (and the
    // caller degrades to running as root, with a warning).
    // `newuidmap` validates the requested range against `/etc/subuid` for the
    // REAL uid, so inside a nested user namespace it refuses whatever we ask —
    // skip it there rather than burn a failed exec on every container start.
    let nested = !delonix_node::in_initial_userns();
    // `can_map_id_range` and not `have_subid_helpers`: the helpers being
    // installed says nothing about THIS account. A user with no line in
    // `/etc/subuid`/`/etc/subgid` got a range asked of `newuidmap` anyway, from
    // the fallback base 100000, and `newuidmap` refused it ("uid range
    // [1-65536) -> [100000-165535) not allowed"). Every container start failed,
    // a plain `alpine` included, and the mapped re-execs (`reexec_mapped`,
    // `remove_tree_mapped`), which ignore this function's error, ran with no
    // map at all. Measured in a VM on 2026-12-13 with a user whose lines were
    // removed. Such a user now gets the single-uid map, as the comment above
    // always said.
    if want_range && euid != 0 && !nested && can_map_id_range() {
        // Do NOT write `setgroups=deny` here. It is only MANDATORY when a non-root
        // writes the `gid_map` BY HAND (see the branch below) — the kernel requires it to
        // prevent a restrictive group from being dropped. With `newgidmap` (setuid
        // helper, validates against /etc/subgid) the mapping is privileged and the
        // kernel lets `setgroups` stay at `allow`.
        //
        // Setting it to `deny` here broke half the official images: the
        // entrypoints that drop privilege (`su-exec`/`gosu`/`setpriv`) call
        // `setgroups()` BEFORE `setuid()` and got EPERM. `postgres` died
        // right away with `failed switching to 'postgres': operation not permitted`,
        // even though the target uid was well mapped and we had CAP_SETUID/SETGID.
        // docker/podman rootless also leave `allow` on this path.
        let range = USERNS_RANGE - 1; // 1..USERNS_RANGE delegated to the subuids
                                      // The host base is this user's REAL subid start, read from
                                      // `/etc/subuid`/`/etc/subgid` — not a fixed 100000. shadow-utils hands out
                                      // ranges sequentially (user1=100000, user2=165536, …), so a hard-coded
                                      // base made `newuidmap` refuse every tenant but the first, and no
                                      // container with USER≠0 could start for them. UID and GID bases may differ.
        let (ubase, gbase) = rootless_subid_bases();
        let map_uid = format!("0 {euid} 1 1 {ubase} {range}");
        let map_gid = format!("0 {egid} 1 1 {gbase} {range}");
        run_idmap("newuidmap", pid, &map_uid)?;
        run_idmap("newgidmap", pid, &map_gid)?;
        return Ok(());
    }
    // `setgroups=deny` before the gid_map (good practice; mandatory for non-root).
    let _ = std::fs::write(format!("/proc/{pid}/setgroups"), "deny");
    // `euid == 0` alone is NOT the root path. Inside a NESTED user namespace we
    // are uid 0 with a `uid_map` of `0 <parent-uid> 1` — we own exactly one uid,
    // and asking the kernel to map a 65536-wide range from it fails with EPERM.
    // The engine then reported `uid_map failed: Operation not permitted` and no
    // container started at all under `unshare --user --map-root-user`.
    //
    // Third place in this workspace where `geteuid()` was mistaken for "real
    // root" (after `is_rootless` and `delonix-sdn::runtime_dir`). Same predicate,
    // same fix: map the single uid we actually hold.
    let (uid_map, gid_map) = if euid == 0 && delonix_node::in_initial_userns() {
        let m = format!("0 {USERNS_UID_BASE} {USERNS_RANGE}\n");
        (m.clone(), m)
    } else {
        (format!("0 {euid} 1\n"), format!("0 {egid} 1\n"))
    };
    std::fs::write(format!("/proc/{pid}/uid_map"), &uid_map).map_err(|e| Error::Syscall {
        context: "uid_map",
        message: e.to_string(),
    })?;
    std::fs::write(format!("/proc/{pid}/gid_map"), &gid_map).map_err(|e| Error::Syscall {
        context: "gid_map",
        message: e.to_string(),
    })?;
    Ok(())
}

/// `true` if the `newuidmap`/`newgidmap` helpers exist (needed to map a
/// range of subuids in rootless — the image's `USER` ≠ root path).
fn have_subid_helpers() -> bool {
    ["/usr/bin/newuidmap", "/bin/newuidmap"]
        .iter()
        .any(|p| std::path::Path::new(p).exists())
        && ["/usr/bin/newgidmap", "/bin/newgidmap"]
            .iter()
            .any(|p| std::path::Path::new(p).exists())
}

/// **PURE** — does a `/proc/<pid>/setgroups` body say `setgroups()` is refused?
/// The kernel writes `allow` or `deny`, with a newline.
fn setgroups_denied(body: &str) -> bool {
    body.trim() == "deny"
}

/// Can a container on this host hold a user other than uid 0?
///
/// Real root maps any id. Rootless needs the `newuidmap`/`newgidmap` helpers and
/// a subordinate range for this account in BOTH `/etc/subuid` and `/etc/subgid`:
/// the helpers refuse a map the files do not grant, and without a range the user
/// namespace holds a single uid.
pub fn can_map_id_range() -> bool {
    if !is_rootless() {
        return true;
    }
    // SAFETY: geteuid/getegid have no preconditions.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let name = user_name_of(uid);
    let granted = |file: &str, id: u32| {
        std::fs::read_to_string(file)
            .map(|body| subid_file_grants(&body, id, name.as_deref()))
            .unwrap_or(false)
    };
    have_subid_helpers() && granted("/etc/subuid", uid) && granted("/etc/subgid", gid)
}

/// The id map a mapped child of this process gets ([`reexec_userns`]), as
/// text. An owners layer built in that child holds files owned by these host
/// ids, so the text is part of the layer's key (ADR-0125).
///
/// `None` when the map holds a single id. No owner other than the caller can be
/// given there, so no layer is built and the init's pass runs as before.
///
/// Mirrors [`write_userns_maps`]:
/// - real root maps from [`USERNS_UID_BASE`];
/// - a nested user namespace maps the one id it holds;
/// - rootless maps a range only with the helpers AND a subordinate range in
///   both files ([`can_map_id_range`]).
pub fn userns_map_identity() -> Option<String> {
    let initial = delonix_node::in_initial_userns();
    // SAFETY: geteuid/getegid have no preconditions.
    let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
    if euid == 0 && initial {
        return Some(format!("root {USERNS_UID_BASE} {USERNS_RANGE}"));
    }
    if !initial || !can_map_id_range() {
        return None;
    }
    let (ubase, gbase) = rootless_subid_bases();
    let range = USERNS_RANGE - 1;
    Some(format!(
        "uid 0 {euid} 1 1 {ubase} {range}; gid 0 {egid} 1 1 {gbase} {range}"
    ))
}

/// The login name of `uid`, from `$USER` or `/etc/passwd` — for matching
/// `/etc/subuid`/`/etc/subgid` entries keyed by name rather than number.
fn user_name_of(uid: u32) -> Option<String> {
    std::env::var("USER").ok().or_else(|| {
        let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
        passwd.lines().find_map(|l| {
            let mut f = l.split(':');
            let (name, _, id) = (f.next()?, f.next()?, f.next()?);
            (id.parse::<u32>().ok()? == uid).then(|| name.to_string())
        })
    })
}

/// The `(start, count)` a `/etc/subuid`-format body delegates to `id` (matched by
/// number or by `name`), if any. PURE.
fn subid_range_for(body: &str, id: u32, name: Option<&str>) -> Option<(u32, u32)> {
    body.lines().find_map(|line| {
        let mut f = line.trim().split(':');
        let (who, start, count) = (f.next()?, f.next()?, f.next()?);
        let mine = who == id.to_string() || name.is_some_and(|n| n == who);
        if !mine {
            return None;
        }
        Some((start.parse().ok()?, count.parse().ok()?))
    })
}

/// Does a `/etc/subuid`-format body grant `id` a range wide enough for the
/// engine's map? PURE.
fn subid_file_grants(body: &str, id: u32, name: Option<&str>) -> bool {
    subid_range_for(body, id, name).is_some_and(|(_, count)| count >= USERNS_RANGE - 1)
}

/// The host base UID/GID the rootless map delegates container ids `1..` onto —
/// the START of this user's range in `/etc/subuid` / `/etc/subgid`. shadow-utils
/// allocates these SEQUENTIALLY (user1=100000, user2=165536, …), so a fixed
/// [`USERNS_UID_BASE`] only ever matched the owner of the first range; every other
/// tenant's `newuidmap` was refused and no container with USER≠0 started. UID and
/// GID bases can differ. Falls back to [`USERNS_UID_BASE`] when a file has no
/// entry or cannot be read (e.g. real root, which uses no subids). Cached: the
/// files do not change under us during a run.
pub fn rootless_subid_bases() -> (u32, u32) {
    static BASES: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    *BASES.get_or_init(|| {
        // SAFETY: geteuid/getegid have no preconditions.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let name = user_name_of(uid);
        let base_of = |file: &str, id: u32| {
            std::fs::read_to_string(file)
                .ok()
                .and_then(|body| subid_range_for(&body, id, name.as_deref()))
                .map(|(start, _)| start)
                .unwrap_or(USERNS_UID_BASE)
        };
        (base_of("/etc/subuid", uid), base_of("/etc/subgid", gid))
    })
}

/// Runs `newuidmap`/`newgidmap <pid> <map...>` (the map args are triplets
/// `<id_in_ns> <id_on_host> <count>`).
fn run_idmap(tool: &str, pid: i32, map: &str) -> Result<()> {
    let mut cmd = std::process::Command::new(tool);
    cmd.arg(pid.to_string());
    for tok in map.split_whitespace() {
        cmd.arg(tok);
    }
    let st = cmd.status().map_err(|e| Error::Syscall {
        context: "idmap",
        message: format!("{tool}: {e}"),
    })?;
    if !st.success() {
        return Err(Error::Syscall {
            context: "idmap",
            message: format!(
                "{tool} failed (code {:?}) — check /etc/subuid and /etc/subgid",
                st.code()
            ),
        });
    }
    Ok(())
}

/// `true` if the engine runs without root privileges (*rootless* mode, A13).
pub fn is_rootless() -> bool {
    delonix_node::is_rootless()
}

/// Removes a file tree that may contain **subuid** files (chowned
/// to a rootless container's service uid — e.g. nginx chowns the
/// caches to 101 → host 100100). The user (real uid) can NOT delete them.
/// Solution (`podman unshare rm`-style): fork a child in a user namespace; the parent
/// maps the subuid range (`newuidmap`); the child becomes root IN THAT userns
/// (hence effective owner of the subuids) and re-execs `delonix __rmtree <path>` which deletes them.
/// Re-executes `delonix <args…>` as **root in a mapped user namespace** (the parent
/// writes the subuid map via `newuidmap` — the same mechanism as
/// [`remove_tree_mapped`], generalized). It is the way to do file
/// operations over trees with **subuid** owners (volumes written by
/// rootless containers): inside the userns the child is their effective owner.
///
/// Returns `None` if the mechanism does not apply (non-rootless, or without the
/// `newuidmap`/`newgidmap` helpers) — the caller should then do the operation directly.
/// `Some(true)` = the child finished successfully; `Some(false)` = it failed.
pub fn reexec_mapped(args: &[&str]) -> Option<bool> {
    if !have_subid_helpers() {
        return None;
    }
    reexec_userns(args)
}

/// Like [`reexec_mapped`], but also where there is no subordinate range: the
/// child is then root over this user's single uid (`write_userns_maps` falls
/// back to that map), which is all a rootless engine without `newuidmap` has
/// to give. `None` only outside rootless.
///
/// For a job that needs a mount namespace of its own rather than the subuids:
/// the build mounts each step's overlay in such a child (ADR-0122), and a
/// single-uid host can mount an overlay as well as a mapped one can.
pub fn reexec_userns(args: &[&str]) -> Option<bool> {
    if !is_rootless() {
        return None;
    }
    // Pre-computes EVERYTHING that allocates BEFORE the fork (post-fork only async-signal-safe ops).
    let exe = delonix_node::own_exe().ok()?;
    let prog = std::ffi::CString::new(exe.as_os_str().as_encoded_bytes()).ok()?;
    let cargs: Vec<std::ffi::CString> = args
        .iter()
        .map(|a| std::ffi::CString::new(*a))
        .collect::<std::result::Result<_, _>>()
        .ok()?;
    let mut argv: Vec<*const libc::c_char> = Vec::with_capacity(cargs.len() + 2);
    argv.push(prog.as_ptr());
    argv.extend(cargs.iter().map(|c| c.as_ptr()));
    argv.push(std::ptr::null());
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is an owned `[c_int; 2]`, exactly the buffer `pipe(2)` writes both fds
    // into.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Some(false);
    }
    let (r, w) = (fds[0], fds[1]);
    // SAFETY: fork; the child only does close/unshare/read/setuid/execv (async-signal-safe;
    // the CStrings/argv were built above, before the fork).
    match unsafe { libc::fork() } {
        // SAFETY: in the forked child. Only raw syscalls on fds this function created and on
        // the CStrings/argv built BEFORE the fork (close, dup2, unshare, read, setgid, setuid,
        // execv); `execv` or `_exit` ends the process, so no destructor runs twice.
        0 => unsafe {
            libc::close(w);
            if libc::unshare(libc::CLONE_NEWUSER) != 0 {
                libc::_exit(1);
            }
            let mut b = [0u8; 1];
            let _ = libc::read(r, b.as_mut_ptr() as *mut libc::c_void, 1);
            libc::close(r);
            // A failed setgid/setuid must ABORT the child: continuing would
            // `execv` the mapped helper with the WRONG credentials (not the
            // userns root we just mapped), silently running it unprivileged.
            if libc::setgid(0) != 0 {
                libc::_exit(1);
            }
            if libc::setuid(0) != 0 {
                libc::_exit(1);
            }
            libc::execv(prog.as_ptr(), argv.as_ptr());
            libc::_exit(127);
        },
        pid if pid > 0 => {
            // SAFETY: parent side: `r` is the read end created above; only the child reads it,
            // so our copy is closed once here and never used.
            unsafe { libc::close(r) };
            // small wait for the child to unshare before we map.
            std::thread::sleep(std::time::Duration::from_millis(20));
            let _ = write_userns_maps(pid, true);
            // SAFETY: `w` is the write end created above, written once from a live 1-byte
            // buffer and closed once; `st` is an owned int that `waitpid` fills for our own
            // child `pid`.
            let ok = unsafe {
                let go = [1u8; 1];
                let _ = libc::write(w, go.as_ptr() as *const libc::c_void, 1);
                libc::close(w);
                let mut st = 0;
                libc::waitpid(pid, &mut st, 0);
                libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0
            };
            Some(ok)
        }
        _ => {
            // SAFETY: `fork` failed, so both pipe ends are still only ours; each is closed
            // once.
            unsafe {
                libc::close(r);
                libc::close(w);
            }
            Some(false)
        }
    }
}

/// Like [`reexec_mapped`], but LEAVES THE CHILD RUNNING and hands it back.
///
/// `reexec_mapped` waits for the child, which is right for a job that finishes
/// (`__rmtree`, `__volsnap`). It is exactly wrong for a job whose whole purpose
/// is to STAY alive: `__ovlhold` mounts an overlay in its own namespace so the
/// parent can read it through `/proc/<pid>/root`, and the mount lives only as
/// long as that process does.
///
/// Returns once the child has written one line to stdout — its own proof that
/// the mount is up. Without that handshake the caller would race the mount and
/// read an empty directory, which is the silent-empty-answer this exists to
/// prevent. A child that dies or says nothing yields `None`, never a path.
///
/// Raw `fork` and NOT `Command` + `pre_exec`, and the reason cost a hang to
/// find: `Command::spawn` waits for the child to reach `exec` (it reads a
/// CLOEXEC pipe that only closes there) so it can report exec failures. This
/// handshake blocks the child BEFORE `exec`, waiting for maps the parent only
/// writes after `spawn` returns — so `spawn` and the child deadlock, each
/// waiting for the other. Measured: `container cp` on a stopped container hung
/// until killed. The sibling `reexec_mapped` uses raw `fork` for this exact
/// reason.
pub fn reexec_mapped_hold(args: &[&str]) -> Option<HeldChild> {
    use std::io::{BufRead, BufReader};
    use std::os::fd::FromRawFd;
    if !is_rootless() || !have_subid_helpers() {
        return None;
    }
    // Everything that allocates happens BEFORE the fork — after it, only
    // async-signal-safe calls.
    let exe = delonix_node::own_exe().ok()?;
    let prog = std::ffi::CString::new(exe.as_os_str().as_encoded_bytes()).ok()?;
    let cargs: Vec<std::ffi::CString> = args
        .iter()
        .map(|a| std::ffi::CString::new(*a))
        .collect::<std::result::Result<_, _>>()
        .ok()?;
    let mut argv: Vec<*const libc::c_char> = Vec::with_capacity(cargs.len() + 2);
    argv.push(prog.as_ptr());
    argv.extend(cargs.iter().map(|c| c.as_ptr()));
    argv.push(std::ptr::null());
    let mut sync = [0i32; 2];
    let mut out = [0i32; 2];
    // SAFETY: `sync` is an owned `[c_int; 2]`, exactly the buffer `pipe(2)` writes both fds
    // into.
    if unsafe { libc::pipe(sync.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `out` is an owned `[c_int; 2]`, exactly the buffer `pipe(2)` writes both fds
    // into.
    if unsafe { libc::pipe(out.as_mut_ptr()) } != 0 {
        // SAFETY: `pipe(out)` failed, so the two `sync` ends are still only ours; each is
        // closed once.
        unsafe {
            libc::close(sync[0]);
            libc::close(sync[1]);
        }
        return None;
    }
    // SAFETY: fork; the child only does close/dup2/unshare/read/setuid/execv —
    // all async-signal-safe, with the CStrings and argv built above.
    match unsafe { libc::fork() } {
        // SAFETY: in the forked child. Only raw syscalls on fds this function created and on
        // the CStrings/argv built BEFORE the fork (close, dup2, unshare, read, setgid, setuid,
        // execv); `execv` or `_exit` ends the process, so no destructor runs twice.
        0 => unsafe {
            libc::close(sync[1]);
            libc::close(out[0]);
            // The child's stdout is our handshake channel; stderr stays inherited
            // so a mount failure is still visible to whoever ran the command.
            libc::dup2(out[1], 1);
            libc::close(out[1]);
            if libc::unshare(libc::CLONE_NEWUSER) != 0 {
                libc::_exit(1);
            }
            let mut b = [0u8; 1];
            let _ = libc::read(sync[0], b.as_mut_ptr() as *mut libc::c_void, 1);
            libc::close(sync[0]);
            // A failed setgid/setuid must ABORT the child: continuing would
            // `execv` the mapped helper with the WRONG credentials (not the
            // userns root we just mapped), silently running it unprivileged.
            if libc::setgid(0) != 0 {
                libc::_exit(1);
            }
            if libc::setuid(0) != 0 {
                libc::_exit(1);
            }
            libc::execv(prog.as_ptr(), argv.as_ptr());
            libc::_exit(127);
        },
        pid if pid > 0 => {
            // SAFETY: parent side: the child holds its own copies of `sync[0]` and `out[1]`;
            // ours are closed once and never used again.
            unsafe {
                libc::close(sync[0]);
                libc::close(out[1]);
            }
            // Same 20ms grace as `reexec_mapped`: the child must have unshared
            // before `/proc/<pid>/uid_map` means anything.
            std::thread::sleep(std::time::Duration::from_millis(20));
            let _ = write_userns_maps(pid, true);
            // SAFETY: `sync[1]` is ours: written once from a live 1-byte buffer, then closed
            // once.
            unsafe {
                let go = [1u8; 1];
                let _ = libc::write(sync[1], go.as_ptr() as *const libc::c_void, 1);
                libc::close(sync[1]);
            }
            // SAFETY: `out[0]` is ours and not used anywhere else from here on.
            let f = unsafe { std::fs::File::from_raw_fd(out[0]) };
            let mut line = String::new();
            // A child that dies before mounting closes this pipe, so the read
            // ends instead of hanging, and the line is not `ready`.
            let ok = BufReader::new(f).read_line(&mut line).is_ok() && line.trim() == "ready";
            let held = HeldChild { pid };
            if !ok {
                return None; // `held` drops here: kills and reaps.
            }
            Some(held)
        }
        _ => {
            // SAFETY: `fork` failed, so all four pipe ends are still only ours; each is closed
            // once.
            unsafe {
                libc::close(sync[0]);
                libc::close(sync[1]);
                libc::close(out[0]);
                libc::close(out[1]);
            }
            None
        }
    }
}

/// A child from [`reexec_mapped_hold`], killed and reaped when dropped.
///
/// Reaping is not optional: this runs inside long-lived processes too
/// (`serve docker-api`), where an unreaped child is a zombie for the life of the
/// server — a bug that path has already paid for once.
pub struct HeldChild {
    pid: i32,
}

impl HeldChild {
    /// The holder's pid — the caller reads its namespace via `/proc/<pid>/root`.
    pub fn pid(&self) -> i32 {
        self.pid
    }
}

impl Drop for HeldChild {
    fn drop(&mut self) {
        // DO NOT REORDER these two calls. Swapping them, or letting anything
        // else reap first, turns this into the exact defect `delonix-cri` had
        // to fix with a pidfd — see `delonix_cri::child_handle` and ADR-0027.
        //
        // SAFETY: the pid cannot name a recycled process, and the ORDER is what
        // guarantees it: `HeldChild` is this child's only owner and never reaps
        // it before now, so until this `waitpid` the child is running or a
        // zombie — and a zombie pins its number against reuse. `waitpid` writes
        // only into `st`, a local we own.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
            let mut st = 0;
            libc::waitpid(self.pid, &mut st, 0);
        }
    }
}

/// The per-pod PID-namespace anchor for a `shareProcessNamespace` sandbox
/// (ADR-0092): a minimal "pause" that OWNS the shared PID namespace as PID 1, so
/// no container's first process is PID 1 — the k8s contract `critest` PodPID
/// asserts (`/proc/1/cmdline` must not be a container's). Invoked as a fresh,
/// single-threaded re-exec (`delonix-cri __pid-anchor`), so the `fork` here is
/// safe. The PARENT prints the anchor's HOST pid (for the CRI to record and have
/// members `setns(CLONE_NEWPID)` into `/proc/<pid>/ns/pid`) and returns its exit
/// code; the CHILD becomes PID 1 of the new namespace and never returns.
///
/// `unshare(CLONE_NEWPID)` needs CAP_SYS_ADMIN (root) or a user namespace — the
/// rootful node the kubelet/`critest` drive has it; a rootless caller without a
/// user namespace gets a clean non-zero exit, never a half-made anchor.
pub fn run_pid_namespace_anchor() -> i32 {
    use std::io::Write as _;
    if let Err(e) = unshare(CloneFlags::CLONE_NEWPID) {
        eprintln!(
            "delonix-cri: pid-anchor: unshare(CLONE_NEWPID) failed ({e}) — \
             needs root or a user namespace"
        );
        return 1;
    }
    // SAFETY: this process was just exec'd fresh for `__pid-anchor`, so it is
    // single-threaded and `fork` is async-signal-safe here.
    match unsafe { fork() } {
        Ok(ForkResult::Parent { child }) => {
            // Report the anchor's HOST pid, then exit — the child stays as the
            // daemon PID 1 of the new namespace, holding it alive for the pod.
            println!("{}", child.as_raw());
            let _ = std::io::stdout().flush();
            0
        }
        Ok(ForkResult::Child) => pid_anchor_reap_forever(),
        Err(e) => {
            eprintln!("delonix-cri: pid-anchor: fork failed ({e})");
            1
        }
    }
}

/// PID 1 of a shared pod PID namespace: detach, then reap every orphan the kernel
/// reparents here (a joined member's workload once its own parent is gone) and
/// otherwise block. SIGCHLD is blocked and consumed with `sigwait`, so there is no
/// handler and no busy loop. Never returns.
///
/// Teardown is a **SIGKILL** from the host (ancestor) namespace at
/// `RemovePodSandbox`, which also kills the whole PID namespace. It is NOT SIGTERM:
/// a namespace PID 1 with no handler has SIGTERM discarded by the kernel (the init
/// protection), so a graceful signal would be ignored — SIGKILL is the only reliable
/// one and is exactly what the CRI sends.
fn pid_anchor_reap_forever() -> ! {
    use nix::sys::signal::SigSet;
    use nix::sys::wait::WaitPidFlag;
    let _ = nix::unistd::setsid();
    // Detach stdio: the child inherited the spawner's stdout pipe, and until it
    // releases that fd the spawner's `Command::output()` (and a shell `$(...)`)
    // never sees EOF and HANGS waiting for the writer to close. Redirect 0/1/2 to
    // /dev/null so the only remaining writer is the parent, which exits right after
    // printing the pid. If `dup2` ever fails we `close` the inherited descriptor
    // instead, so the pipe still gets its EOF. SAFETY: plain fd ops on a just-forked
    // single-threaded child.
    unsafe {
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        for fd in 0..3 {
            if devnull < 0 || libc::dup2(devnull, fd) < 0 {
                libc::close(fd);
            }
        }
        if devnull > 2 {
            libc::close(devnull);
        }
    }
    let mut chld = SigSet::empty();
    chld.add(Signal::SIGCHLD);
    let _ = chld.thread_block();
    loop {
        // Reap all currently-reapable children; stop on StillAlive or ECHILD.
        loop {
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) | Err(_) => break,
                Ok(_) => continue,
            }
        }
        // Block until the next child dies — SIGCHLD is blocked, so this is a clean
        // `sigwait`, not a handler and not a poll. On the (not-expected) error path,
        // a short sleep keeps a persistent `Err` from becoming a busy loop.
        if chld.wait().is_err() {
            let _ = nix::unistd::sleep(1);
        }
    }
}

/// Without rootless/helpers → direct removal.
pub fn remove_tree_mapped(path: &std::path::Path) {
    if !is_rootless() || !have_subid_helpers() {
        let _ = std::fs::remove_dir_all(path);
        return;
    }
    // Pre-computes EVERYTHING that allocates BEFORE the fork (in the post-fork child, in a process that
    // may have threads, allocating can deadlock — only async-signal-safe ops there).
    let exe = delonix_node::own_exe()
        .unwrap_or_else(|_| std::path::PathBuf::from("/usr/local/bin/delonix"));
    let prog = match std::ffi::CString::new(exe.as_os_str().as_encoded_bytes()) {
        Ok(p) => p,
        Err(_) => {
            let _ = std::fs::remove_dir_all(path);
            return;
        }
    };
    let a1 = std::ffi::CString::new("__rmtree").unwrap();
    let a2 = match std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
        Ok(p) => p,
        Err(_) => {
            let _ = std::fs::remove_dir_all(path);
            return;
        }
    };
    let argv = [prog.as_ptr(), a1.as_ptr(), a2.as_ptr(), std::ptr::null()];
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is an owned `[c_int; 2]`, exactly the buffer `pipe(2)` writes both fds
    // into.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        let _ = std::fs::remove_dir_all(path);
        return;
    }
    let (r, w) = (fds[0], fds[1]);
    // SAFETY: fork; the child only does close/unshare/read/setuid/execv (async-signal-safe,
    // without allocation — the CStrings/argv were created above, before the fork).
    match unsafe { libc::fork() } {
        // SAFETY: in the forked child. Only raw syscalls on fds this function created and on
        // the CStrings/argv built BEFORE the fork (close, dup2, unshare, read, setgid, setuid,
        // execv); `execv` or `_exit` ends the process, so no destructor runs twice.
        0 => unsafe {
            libc::close(w);
            if libc::unshare(libc::CLONE_NEWUSER) != 0 {
                libc::_exit(1);
            }
            let mut b = [0u8; 1];
            let _ = libc::read(r, b.as_mut_ptr() as *mut libc::c_void, 1);
            libc::close(r);
            // A failed setgid/setuid must ABORT the child: continuing would
            // `execv` the mapped helper with the WRONG credentials (not the
            // userns root we just mapped), silently running it unprivileged.
            if libc::setgid(0) != 0 {
                libc::_exit(1);
            }
            if libc::setuid(0) != 0 {
                libc::_exit(1);
            }
            libc::execv(prog.as_ptr(), argv.as_ptr());
            libc::_exit(127);
        },
        pid if pid > 0 => {
            // SAFETY: parent side: `r` is the read end created above; only the child reads it,
            // so our copy is closed once here and never used.
            unsafe { libc::close(r) };
            // small wait for the child to unshare before we map.
            std::thread::sleep(std::time::Duration::from_millis(20));
            let _ = write_userns_maps(pid, true);
            // SAFETY: `w` is the write end created above, written once from a live 1-byte
            // buffer and closed once; `st` is an owned int that `waitpid` fills for our own
            // child `pid`.
            let ok = unsafe {
                let go = [1u8; 1];
                let _ = libc::write(w, go.as_ptr() as *const libc::c_void, 1);
                libc::close(w);
                let mut st = 0;
                libc::waitpid(pid, &mut st, 0);
                libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0
            };
            // The exit status was READ AND IGNORED, without fallback: if the child failed
            // (it was the case — it re-executed `delonix __rmtree`, a subcommand the
            // public binary did not have, and clap returned rc=2), the tree stayed
            // undeleted SILENTLY and no one knew. The sibling `reexec_mapped` already
            // verified; this one did not. Now it verifies, and still tries the direct
            // path — which resolves the common case (files of our own uid,
            // no subuid in the mix) even if the re-exec breaks again.
            if !ok {
                let _ = std::fs::remove_dir_all(path);
            }
        }
        _ => {
            // SAFETY: `fork` failed, so both pipe ends are still only ours; each is closed
            // once.
            unsafe {
                libc::close(r);
                libc::close(w);
            }
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// `true` if we run INSIDE a non-initial user namespace (mapped uid 0, not
/// the real host root) — e.g. the rootless ingress spawn, which runs in the holder's
/// userns. The initial userns has the identity map `0 0 4294967295`; any other
/// indicates a child-userns. Without cgroup delegation here too → best-effort limits.
pub fn in_userns() -> bool {
    std::fs::read_to_string("/proc/self/uid_map")
        .map(|s| s.split_whitespace().collect::<Vec<_>>() != ["0", "0", "4294967295"])
        .unwrap_or(false)
}

/// Requests the transition to an AppArmor profile on the next `execve`
/// (`aa_change_onexec`). Best-effort: if AppArmor is not available,
/// it proceeds without MAC confinement.
/// Requests the AppArmor transition for the next `execve`, and says whether the
/// KERNEL accepted it.
///
/// It used to discard both errors, so `--apparmor <name>` with a profile that is
/// not loaded produced a container that started happily and came out
/// **unconfined** — measured. A confinement flag that silently does nothing is
/// worse than no flag, because the operator believes the container is confined.
///
/// The check has to be HERE and not in the CLI: the list of loaded profiles
/// (`/sys/kernel/security/apparmor/profiles`) is not readable without privileges
/// — measured on this host, `Permission denied` for an ordinary user — so a CLI
/// preflight based on it would refuse every profile in rootless, including the
/// valid ones. The kernel is the authority, and this write is where it answers.
fn apply_apparmor(profile: &str) -> std::result::Result<(), String> {
    let cmd = format!("exec {profile}");
    // Recent kernels: /proc/self/attr/apparmor/exec; old ones: /proc/self/attr/exec.
    if std::fs::write("/proc/self/attr/apparmor/exec", &cmd).is_ok() {
        return Ok(());
    }
    if let Err(e) = std::fs::write("/proc/self/attr/exec", &cmd) {
        // Two different failures wearing the same errno, and telling them apart
        // is the difference between a useful message and a wild goose chase.
        // Measured inside a rootless container: `/proc/self/attr/apparmor/`
        // contains only `current` — there is no `exec` to write, so no
        // transition is possible at all, and "is the profile loaded?" would send
        // the operator looking in the wrong place.
        let no_path = !std::path::Path::new("/proc/self/attr/apparmor/exec").exists()
            && !std::path::Path::new("/proc/self/attr/exec").exists();
        return Err(if no_path {
            "this namespace does not expose an AppArmor transition file \
(/proc/self/attr/[apparmor/]exec) — AppArmor confinement is not available to an \
unprivileged container on this kernel"
                .to_string()
        } else {
            format!("the kernel rejected the profile ({e}) — is it loaded?")
        });
    }
    Ok(())
}

/// Is `profile` actually loaded into the kernel?
///
/// `--apparmor <name>` used to be accepted for ANY name: measured, a container
/// asked to run under a profile that does not exist started happily and came out
/// `unconfined`. That is worse than not having the flag — a confinement flag
/// that silently does nothing leaves the operator believing the container is
/// confined. Docker and Podman both refuse, and this repo already refuses the
/// sibling case (`--security-opt seccomp=<profile>`).
///
/// `unconfined` is always allowed: it is the documented way to ask for NO
/// profile, and it is not a name to look up.
pub fn apparmor_profile_loaded(profile: &str) -> bool {
    if profile == "unconfined" {
        return true;
    }
    let Ok(list) = std::fs::read_to_string("/sys/kernel/security/apparmor/profiles") else {
        return false; // AppArmor not enabled/readable — nothing can be confined
    };
    // Each line is `<name> (<mode>)`; the name can itself contain spaces in a
    // child profile (`foo//bar`), so split on the LAST ` (`.
    list.lines()
        .filter_map(|l| l.rsplit_once(" ("))
        .any(|(name, _)| name == profile)
}

/// `true` when AppArmor is enabled on this host at all.
pub fn apparmor_enabled() -> bool {
    std::path::Path::new("/sys/kernel/security/apparmor/profiles").exists()
}

/// `true` if SELinux is the active LSM (mounted at `/sys/fs/selinux`). On hosts
/// with AppArmor (Debian/Ubuntu) it is `false`; on RHEL/Fedora it is `true`.
fn selinux_active() -> bool {
    std::path::Path::new("/sys/fs/selinux/enforce").exists()
}

/// Requests the transition to a SELinux context on the next `execve` (`setexeccon`),
/// writing to `/proc/.../attr/exec`. Only acts if SELinux is the active LSM —
/// on AppArmor hosts that path belongs to AppArmor, so a requested context is a
/// no-op there (NOT an error): the major LSMs are exclusive.
///
/// On a SELinux host a FAILURE is returned (and fatal at the call site, like
/// AppArmor): starting with the engine's inherited/default context when a
/// specific one was asked for is a silent loss of MAC confinement (the MCS
/// category separation between containers), which runc also refuses.
fn apply_selinux(context: &str) -> std::result::Result<(), String> {
    if !selinux_active() {
        return Ok(());
    }
    std::fs::write("/proc/thread-self/attr/exec", context)
        .or_else(|_| std::fs::write("/proc/self/attr/exec", context))
        .map_err(|e| format!("setexeccon({context}): {e}"))
}

/// The login `HOME` for `uid`, read from the container's `/etc/passwd`
/// (post-`pivot_root`, so the path is the container's own). Returns the passwd
/// `home` field (6th column) of the FIRST line whose uid matches, or `None` when
/// the file is absent/unreadable or the uid has no entry — the caller then falls
/// back to `/`, exactly as runc/OCI do.
///
/// Why this exists: the init used to hardcode `HOME=/root` for EVERY user. A
/// non-root process (Kubernetes `runAsUser: 1000` against an image whose passwd
/// only knows root) then got `HOME=/root` — a 0700 root-owned directory it cannot
/// write to — and every client-go tool that resolves `~/.kube/config` died with
/// EACCES there. The Sonobuoy aggregator failed on exactly that path. runc instead
/// derives HOME from the user's passwd entry and defaults to `/`; this restores
/// that behaviour. Malformed lines (fewer than 6 fields, non-numeric uid) are
/// skipped, not fatal — a broken `/etc/passwd` just means the `/` fallback.
fn passwd_home(uid: u32) -> Option<String> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    parse_passwd_home(&text, uid)
}

/// The pure half of [`passwd_home`]: scans `/etc/passwd` text for `uid`. Split
/// out so it is testable without an `/etc/passwd` on disk.
fn parse_passwd_home(text: &str, uid: u32) -> Option<String> {
    for line in text.lines() {
        // name:passwd:uid:gid:gecos:home:shell
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 6 {
            continue;
        }
        if fields[2].trim().parse::<u32>().ok() != Some(uid) {
            continue;
        }
        let home = fields[5].trim();
        if !home.is_empty() {
            return Some(home.to_string());
        }
    }
    None
}

/// The body that runs inside the new namespaces (the container's PID 1).
/// Replaces the inherited environment with a clean, predictable one (like Docker):
/// default `PATH`/`HOME`/`HOSTNAME`/`TERM` + the `KEY=value` from the image/stack/CLI
/// (these override). Runs in the single-threaded child, before the `execvp`.
///
/// `HOME` comes from the container-user's `/etc/passwd` entry (see
/// [`passwd_home`]), falling back to `/` — never a hardcoded `/root` for a
/// non-root uid with no passwd entry. An explicit `HOME` in `env` (image/stack/
/// CLI) still overrides, because it is applied last.
fn apply_env(hostname: &str, env: &[String], uid: u32) {
    let keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
    for k in keys {
        std::env::remove_var(k);
    }
    std::env::set_var(
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    );
    std::env::set_var("HOME", passwd_home(uid).unwrap_or_else(|| "/".to_string()));
    std::env::set_var("HOSTNAME", hostname);
    std::env::set_var("TERM", "xterm");
    for kv in env {
        if let Some((k, v)) = kv.split_once('=') {
            let k = k.trim();
            if !k.is_empty() {
                std::env::set_var(k, v);
            }
        }
    }
}

/// Mounts the requested tmpfs (`--tmpfs /path[:opts]`). Runs after `pivot_root`
/// and before dropping caps; `nosuid,nodev` by default (hardening).
fn apply_tmpfs(specs: &[String]) {
    for spec in specs {
        // The options split into mount FLAGS and tmpfs DATA by the same parser the
        // preflight already ran: handing `noexec`/`nosuid`/`ro` to `mount(2)` as
        // data was `EINVAL` (#1079). A spec that does not parse here never passed
        // the preflight (a record from an older binary), so it aborts the same way.
        let m = match delonix_compute::tmpfs::parse_tmpfs(spec) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("delonix: {e}; aborting");
                // SAFETY: `_exit` is async-signal-safe and this is the container's
                // init inside a `clone`d child — same primitive as the aborts below.
                unsafe { libc::_exit(126) };
            }
        };
        let target = m.target.as_str();
        let mut flags = MsFlags::MS_NOSUID | MsFlags::MS_NODEV;
        if m.noexec {
            flags |= MsFlags::MS_NOEXEC;
        }
        if m.readonly {
            flags |= MsFlags::MS_RDONLY;
        }
        if m.nodiratime {
            flags |= MsFlags::MS_NODIRATIME;
        }
        match m.atime {
            Some(delonix_compute::tmpfs::Atime::NoAtime) => flags |= MsFlags::MS_NOATIME,
            Some(delonix_compute::tmpfs::Atime::RelAtime) => flags |= MsFlags::MS_RELATIME,
            Some(delonix_compute::tmpfs::Atime::StrictAtime) => flags |= MsFlags::MS_STRICTATIME,
            None => {}
        }
        let data = (!m.data.is_empty()).then_some(m.data.as_str());
        // **A `--tmpfs` that fails silently delivers the OPPOSITE of what was
        // asked for.**
        //
        // The two `let _ =` that used to be here swallowed the error and the
        // container carried on running — with the path being a plain directory on
        // the rootfs. Someone mounting a tmpfs almost always wants exactly one
        // thing: that it does NOT touch the disk (scratch, sensitive data, a
        // `/tmp` that evaporates). Degrading to disk without a word is the most
        // expensive failure this engine recognises, because the user is left
        // believing a guarantee that stopped existing.
        //
        // Fatal rather than a warning, for the same reason `seccomp` and
        // `--device` already abort right next door: at this point the user's
        // process has not executed yet, so aborting loses no work — and letting it
        // start loses the property it was created to have.
        if let Err(e) = std::fs::create_dir_all(target) {
            eprintln!("delonix: --tmpfs {target}: cannot create the mount point: {e}; aborting");
            // SAFETY: `_exit` is async-signal-safe and this is the container's
            // init inside a `clone`d child — no `atexit` handlers to run, and no
            // second flush of the inherited stdio. Same primitive the seccomp and
            // `--device` aborts above use.
            unsafe { libc::_exit(126) };
        }
        if let Err(e) = mount(Some("tmpfs"), target, Some("tmpfs"), flags, data) {
            eprintln!(
                "delonix: --tmpfs {target}: {e}; aborting (without it the path would be a \
                 normal directory on disk, which is the opposite of what was asked)"
            );
            // SAFETY: as above — async-signal-safe exit from the container's init.
            unsafe { libc::_exit(126) };
        }
    }
}

/// Mounts a **tmpfs** at `/run/secrets` and writes the key→value pairs (0600) there,
/// for `--secret-files`. Runs INSIDE the container's namespace (post-`pivot_root`,
/// still with caps): the values stay only in RAM (tmpfs) — they never touch the host fs
/// nor the container's, nor the environment. The mount is left read-only for the container.
///
/// Fails closed. Every step used to be `let _ = ...`: if the tmpfs mount failed
/// (a rejected flag on a given kernel, `/run/secrets` already occupied by
/// something else, a more restrictive cgroup/userns than expected), the loop
/// below kept writing anyway — straight onto the container's own persistent
/// overlay, which `container commit` can carry into a published image and a
/// filesystem backup/snapshot can carry off the host. That is the exact
/// outcome `--secret-files` exists to avoid relative to `--secret` (env vars).
/// A container that never starts because its secrets could not be confined
/// to RAM leaks nothing; one that silently wrote them to disk already has.
fn write_secret_files(pairs: &[(String, String)]) -> std::result::Result<(), String> {
    let dir = "/run/secrets";
    mount_secrets_tmpfs(dir)?;
    write_secret_values(dir, pairs)?;
    // Makes the tmpfs read-only for the container (the values are already
    // there) — also fail-closed: a tmpfs that stayed writable is still RAM,
    // not a disk leak, but silently keeping it mutable contradicts what the
    // caller was promised, and the remount is cheap enough that there is no
    // reason to let it fail quietly either.
    mount(
        None::<&str>,
        dir,
        None::<&str>,
        MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        None::<&str>,
    )
    .map_err(|e| format!("remount {dir} read-only: {e}"))
}

/// Mounts a **tmpfs** at `/run/config` and writes the key→value pairs (0644)
/// there, for `--config-files`. The cleartext sibling of [`write_secret_files`]:
/// same in-namespace tmpfs mechanism, but the files are world-readable (0644,
/// mode=0755 dir) because a config is non-secret. Fail-closed for the same
/// reason — a container that asked for its config as files must not start
/// silently without them.
fn write_config_files(pairs: &[(String, String)]) -> std::result::Result<(), String> {
    let dir = "/run/config";
    std::fs::create_dir_all(dir).map_err(|e| format!("create {dir}: {e}"))?;
    mount(
        Some("tmpfs"),
        dir,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=0755"),
    )
    .map_err(|e| format!("mount tmpfs on {dir}: {e}"))?;
    write_config_values(dir, pairs)?;
    mount(
        None::<&str>,
        dir,
        None::<&str>,
        MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        None::<&str>,
    )
    .map_err(|e| format!("remount {dir} read-only: {e}"))
}

/// Writes each pair as `{dir}/{key}` (0644). Pure I/O, no mount(2) — the testable
/// half of [`write_config_files`], the cleartext sibling of `write_secret_values`.
fn write_config_values(dir: &str, pairs: &[(String, String)]) -> std::result::Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    for (k, v) in pairs {
        if k.is_empty() || k.contains('/') {
            continue;
        }
        let p = std::path::Path::new(dir).join(k);
        std::fs::write(&p, v).map_err(|e| format!("write {}: {e}", p.display()))?;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644));
    }
    Ok(())
}

/// The two mount(2) calls of `write_secret_files`, isolated so the pure
/// value-writing half (`write_secret_values`) is testable without
/// `CAP_SYS_ADMIN` or a mount namespace.
fn mount_secrets_tmpfs(dir: &str) -> std::result::Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create {dir}: {e}"))?;
    mount(
        Some("tmpfs"),
        dir,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=0700"),
    )
    .map_err(|e| format!("mount tmpfs on {dir}: {e}"))
}

/// Writes each pair as `{dir}/{key}` (0600). Pure I/O, no mount(2) — the half
/// a unit test exercises directly, on a plain temp directory. It has no way
/// to tell whether `dir` is actually a tmpfs and does not try to; that
/// guarantee is `mount_secrets_tmpfs`'s contract, enforced before this runs.
fn write_secret_values(dir: &str, pairs: &[(String, String)]) -> std::result::Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    for (k, v) in pairs {
        // only safe file names (they are valid env keys, but defensive).
        if k.is_empty() || k.contains('/') {
            continue;
        }
        let p = format!("{dir}/{k}");
        std::fs::write(&p, v).map_err(|e| format!("write secret file {k}: {e}"))?;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod secret file {k}: {e}"))?;
    }
    Ok(())
}

/// Refuses a `--device` that [`bind_devices`] would leave out: the container ran
/// without it and the command answered 0 (#1759). A CDI name (`vendor/class=x`)
/// is not a path and is judged where it is resolved.
pub fn check_devices(devices: &[String]) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    for spec in devices {
        let host = spec.split(':').next().unwrap_or("");
        if !host.starts_with('/') {
            continue;
        }
        let why = if is_forbidden_device(host) {
            "raw memory and port access is never given to a container"
        } else {
            match std::fs::metadata(host).map(|m| m.file_type()) {
                Err(_) => "no such device on this host",
                Ok(t) if t.is_block_device() => {
                    "a block device is never given to a container (raw access to a disk)"
                }
                Ok(_) => continue,
            }
        };
        return Err(delonix_model::Error::Invalid(format!("--device {host}: {why}")).into());
    }
    Ok(())
}

/// Refuses a `--sysctl` that [`apply_sysctls`] would leave out whatever
/// namespaces the container gets: a knob of the host, or one with no value. PURE.
pub fn check_sysctls(specs: &[String], shares_net: bool, shares_ipc: bool) -> Result<()> {
    for kv in specs {
        let why = match kv.split_once('=') {
            None => "expected <name>=<value>".to_string(),
            Some((k, _)) if !sysctl_namespaced(k.trim(), true, true) => {
                "it belongs to the host, not to the container (allowed: net.*, kernel.shm*, \
                 kernel.msg*, kernel.sem, fs.mqueue.*)"
                    .to_string()
            }
            Some((k, _)) if !sysctl_namespaced(k.trim(), !shares_net, !shares_ipc) => {
                "the container shares that namespace with the host, so it would change the host's"
                    .to_string()
            }
            Some(_) => continue,
        };
        return Err(delonix_model::Error::Invalid(format!("--sysctl {kv}: {why}")).into());
    }
    Ok(())
}

/// Refuses a `--memory-swap` smaller than `--memory`: it is the total of both. PURE.
pub fn check_memory_swap(memory: Option<&str>, swap: Option<&str>) -> Result<()> {
    let Some(swap) = swap
        .map(str::trim)
        .filter(|s| !matches!(*s, "" | "0" | "-1" | "max"))
    else {
        return Ok(());
    };
    let invalid = |why: &str| {
        Err(delonix_model::Error::Invalid(format!("--memory-swap {swap}: {why}")).into())
    };
    let Some(total) = try_mem_bytes(swap) else {
        return invalid("not a size (`512M`, `2G`, or `-1` for no limit)");
    };
    match memory.and_then(try_mem_bytes) {
        Some(m) if total < m => invalid("it is memory plus swap, so it cannot be under --memory"),
        _ => Ok(()),
    }
}

/// Refuses more `--cpus` than the `host` has. A word (`elastic`, `max`) and what
/// is not a number are judged elsewhere. PURE.
pub fn check_cpus(cpus: Option<&str>, host: usize) -> Result<()> {
    match cpus.and_then(|c| c.trim().parse::<f64>().ok()) {
        Some(n) if n > host as f64 => {
            Err(delonix_model::Error::Invalid(format!("--cpus {n}: this host has {host}")).into())
        }
        _ => Ok(()),
    }
}

/// The CPUs this host has online, whatever this process may use of them.
pub fn online_cpus() -> usize {
    // SAFETY: `sysconf` takes a constant and touches no memory of ours.
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    usize::try_from(n).unwrap_or(1).max(1)
}

/// Writes the namespaced `sysctl`s (`--sysctl net.x=y`) into the container's
/// `/proc/sys/...` (after `/proc` is mounted). Only those the namespace permits.
///
/// BUG FOUND: `net.*` was always treated as safe, on the assumption that
/// network sysctls are always namespaced — true ONLY if this container has
/// its OWN network namespace (`CLONE_NEWNET`). A container sharing a netns
/// (`--net host`: the real host's; or rootless custom-network: the ingress
/// holder's, shared with every other container on that network) has
/// `/proc/sys/net/*` pointing at that SHARED namespace — Docker itself
/// refuses `--sysctl net.*` combined with host networking for exactly this
/// reason. `has_own_netns` is the same condition `spawn` uses to decide
/// whether to add `CLONE_NEWNET` in the first place.
///
/// SAME BUG, IPC SIBLING: the IPC sysctls (`kernel.sem`/`kernel.shm*`/
/// `kernel.msg*`/`fs.mqueue.*`) are namespaced ONLY when the container owns
/// its IPC namespace (`CLONE_NEWIPC`). Under `--host-ipc` (CRI `ipc: NODE`),
/// or as a pod member that joins the infra's IPC ns, `/proc/sys/kernel/sem`
/// (etc.) point at the SHARED namespace — the host's — so writing them is a
/// host-wide DoS surface. `has_own_ipcns` is the same condition `spawn` uses
/// to decide whether to add `CLONE_NEWIPC`.
fn apply_sysctls(specs: &[String], has_own_netns: bool, has_own_ipcns: bool) {
    for kv in specs {
        if let Some((k, v)) = kv.split_once('=') {
            let k = k.trim();
            // Allowlist of NAMESPACED sysctls (Docker model): only these are
            // safe in a container — the rest (`kernel.*`, `vm.*`, …) are
            // GLOBAL to the host and a container cannot touch them. Without this, and since
            // this runs before `/proc/sys` becomes RO and before dropping caps,
            // a container could write HOST kernel knobs.
            if !sysctl_namespaced(k, has_own_netns, has_own_ipcns) {
                eprintln!("delonix: --sysctl {k}: not namespaced; refused (affects the host)");
                continue;
            }
            let path = format!("/proc/sys/{}", k.replace('.', "/"));
            // The error used to be DISCARDED (`let _ = ...`). A sysctl the
            // caller asked for, silently not applied, is the failure mode this
            // repo names as its worst: the container runs, the record says the
            // knob is set, and the value inside is whatever it was. It hid a
            // real one — a pod's sysctls come back as the default whenever the
            // container does not own the namespace that knob belongs to.
            if let Err(e) = std::fs::write(&path, v.trim()) {
                eprintln!("delonix: --sysctl {k}={v}: {e}");
            }
        }
    }
}

/// `true` if the sysctl is namespaced (safe for a container to change). Same
/// set that Docker permits by default — `net.*` additionally requires the
/// container to actually own its network namespace, and the IPC sysctls its
/// own IPC namespace (see `apply_sysctls`).
fn sysctl_namespaced(k: &str, has_own_netns: bool, has_own_ipcns: bool) -> bool {
    if k.contains("..") || k.starts_with('/') {
        return false;
    }
    let is_ipc = k == "kernel.sem"
        || k.starts_with("kernel.shm")
        || k.starts_with("kernel.msg")
        || k.starts_with("fs.mqueue.");
    (is_ipc && has_own_ipcns) || (k.starts_with("net.") && has_own_netns)
}

/// The type of the 1st argument of `setrlimit`: enum (`__rlimit_resource_t`) in glibc,
/// `c_int` in musl. Conditional alias so the static musl build compiles.
#[cfg(target_env = "musl")]
type RlimitResource = libc::c_int;
#[cfg(not(target_env = "musl"))]
type RlimitResource = libc::__rlimit_resource_t;

/// The `--ulimit` names this engine applies, for a caller that validates
/// before it gets here (`compose`'s `ulimits:`). `nofile_hard` is accepted by
/// `rlimit_resource` as a historical alias and deliberately not advertised.
pub const ULIMIT_NAMES: &[&str] = &[
    "nofile", "nproc", "core", "fsize", "cpu", "memlock", "stack", "as",
];

/// Whether `--ulimit <name>=…` names a limit this engine applies.
pub fn ulimit_name_known(name: &str) -> bool {
    rlimit_resource(name).is_some()
}

/// Maps a `--ulimit` name to the `RLIMIT_*` resource.
fn rlimit_resource(name: &str) -> Option<RlimitResource> {
    Some(match name {
        "nofile" => libc::RLIMIT_NOFILE,
        "nproc" => libc::RLIMIT_NPROC,
        "core" => libc::RLIMIT_CORE,
        "fsize" => libc::RLIMIT_FSIZE,
        "cpu" => libc::RLIMIT_CPU,
        "memlock" => libc::RLIMIT_MEMLOCK,
        "stack" => libc::RLIMIT_STACK,
        "as" => libc::RLIMIT_AS,
        "nofile_hard" => libc::RLIMIT_NOFILE,
        _ => return None,
    })
}

/// One `--ulimit name=soft[:hard]`, parsed: the resource and the two values.
///
/// PURE, so every refusal is a data test. An `Err` names what is wrong in the
/// words the user typed.
fn parse_ulimit(spec: &str) -> std::result::Result<(RlimitResource, libc::rlimit), String> {
    let parse = |s: &str| -> Option<u64> {
        if s == "unlimited" || s == "-1" {
            Some(libc::RLIM_INFINITY)
        } else {
            s.parse().ok()
        }
    };
    let (name, vals) = spec
        .split_once('=')
        .ok_or_else(|| format!("--ulimit {spec}: expected name=soft[:hard]"))?;
    let res = rlimit_resource(name.trim()).ok_or_else(|| {
        format!(
            "--ulimit {spec}: '{}' is not a limit this engine applies ({})",
            name.trim(),
            ULIMIT_NAMES.join(", ")
        )
    })?;
    let (soft, hard) = vals.split_once(':').unwrap_or((vals, vals));
    match (parse(soft.trim()), parse(hard.trim())) {
        (Some(rc), Some(rm)) if rc <= rm => Ok((
            res,
            libc::rlimit {
                rlim_cur: rc,
                rlim_max: rm,
            },
        )),
        (Some(_), Some(_)) => Err(format!(
            "--ulimit {spec}: the soft limit is above the hard one"
        )),
        _ => Err(format!(
            "--ulimit {spec}: a limit is a number, `unlimited` or -1"
        )),
    }
}

/// Applies `--ulimit name=soft[:hard]` via `setrlimit` (before dropping caps, so it can
/// raise hard limits with `CAP_SYS_RESOURCE`).
///
/// **Fail-closed, and it used to be the opposite.** Every path here was a
/// `continue` or an ignored `setrlimit` return: an unknown name, a value that
/// did not parse, and — the case that matters in rootless — a hard limit
/// above what the invoking user may raise (a user namespace's
/// `CAP_SYS_RESOURCE` does not reach past the host's own hard limit) all left
/// the container running with the DEFAULT limit and nothing said. A
/// `nofile` a database was configured for, silently not there. Same
/// posture as `--tmpfs`/seccomp/`--device` next door: the user's process has
/// not run yet, so aborting loses no work and starting would lose the limit.
/// The error is printed by `setup_abort`.
fn apply_ulimits(specs: &[String]) -> std::result::Result<(), String> {
    for spec in specs {
        let (res, rl) = parse_ulimit(spec)?;
        // SAFETY: `res` is a valid RLIMIT_* and `rl` is initialized.
        if unsafe { libc::setrlimit(res, &rl) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "--ulimit {spec}: {err} (a hard limit above the one this user holds cannot be \
                 raised from a user namespace — lower it, or run as root)"
            ));
        }
    }
    Ok(())
}

/// The one place the container's init (and an `exec`'s child) reports a setup
/// step it cannot complete, and the exit status that says so (126, «could not
/// run», as the shells use). The user's process has not run yet, so aborting
/// loses no work.
fn setup_abort(msg: &str) -> isize {
    eprintln!("delonix: {msg}; aborting");
    126
}

/// Writes `/proc/self/oom_score_adj` for the init process — the CRI
/// `LinuxContainerResources.oom_score_adj` the kubelet sets per QoS class
/// (Guaranteed: -998, Burstable: a formula, BestEffort: 1000). ADR 0038's
/// own decision text is "honour or refuse, never ignore"; this field had
/// neither — it was read off the wire into `CriResources` and then never
/// referenced again, so a Guaranteed-QoS pod's OOM-kill priority never
/// matched what the kubelet (and `kubectl describe node`) believed was
/// true. Clamped to the kernel's accepted range; a value outside it from a
/// malformed manifest is corrected rather than handed to the `write` to
/// fail on. Best-effort, same style as `apply_ulimits` right above it:
/// lowering the value needs `CAP_SYS_RESOURCE`, still held here, before
/// `drop_capabilities` takes it away.
fn apply_oom_score_adj(adj: Option<i32>) {
    let Some(adj) = adj else { return };
    let _ = std::fs::write(
        "/proc/self/oom_score_adj",
        adj.clamp(-1000, 1000).to_string(),
    );
}

/// (privileged / Kind node) Gives the container a DEDICATED, EMPTY CGROUP ROOT.
///
/// On the rootless-with-network path the `ip netns exec` mounts a FRESH sysfs over
/// `/sys`, COVERING the delegated cgroup2; and the node would inherit as its cgroup-ns root
/// the very cgroup-scope where `kind` (and the delonix helpers) run — but the
/// node's kubelet aborts if that root has DIRECT processes
/// (`create-kubelet-cgroup-v2.sh` needs to write the top-level `cgroup.subtree_control`).
/// Solution: (1) uncover the real cgroup2 (umount the sysfs), (2) move us
/// to an EMPTY leaf `<base>/dlx-<id>`, (3) `unshare(CLONE_NEWCGROUP)` — the cgroup-ns
/// root becomes the leaf (only our init) and `kind`/`delonix`/helpers stay
/// ABOVE it. Best-effort: the final `unshare` ALWAYS runs (even without the leaf it gives the
/// cgroup-ns as before — no regression for non-node privileged).
/// systemd units that on a rootless Kind node **fail and exhaust the timeout** (they have no
/// access to kernel-fs/modules/udev), delaying boot ~2min and making Kind give up
/// on readiness detection. We mask them (symlink → `/dev/null`, the mechanism of
/// `systemctl mask`) in the rootfs's `/etc/systemd/system/`, BEFORE systemd starts.
/// None is needed by `containerd`/`kubelet` (the host modules are already
/// loaded and visible). Runs post-pivot, uid 0 in the userns. Best-effort.
fn mask_slow_node_units() {
    const UNITS: &[&str] = &[
        "dev-mqueue.mount",
        "sys-kernel-debug.mount",
        "sys-kernel-tracing.mount",
        "sys-kernel-config.mount",
        "kmod-static-nodes.service",
        "systemd-modules-load.service",
        "systemd-udev-trigger.service",
        "modprobe@configfs.service",
        "modprobe@dm_mod.service",
        "modprobe@fuse.service",
        "modprobe@loop.service",
    ];
    let dir = "/etc/systemd/system";
    let _ = std::fs::create_dir_all(dir);
    for u in UNITS {
        let link = format!("{dir}/{u}");
        let _ = std::fs::remove_file(&link); // idempotent (node restart)
        let _ = std::os::unix::fs::symlink("/dev/null", &link);
    }
}

/// Kind node: seeds ONE `iptables-nft` rule so the Kind entrypoint's `select_iptables`
/// chooses the **nft** backend. Without this, in a fresh netns
/// both `iptables-legacy-save` and `iptables-nft-save` return 0 lines and the
/// Kind script, on the tie (`num_legacy >= num_nft`), chooses `legacy` — which
/// is UNUSABLE here: the legacy backend reads `/proc/net/ip_tables_names`, a
/// `0440` file owned by the HOST root that, in our user namespace, appears with
/// an unmapped owner (nobody) and hence unreadable → EPERM, and the node boot aborts
/// right after "setting iptables to detected mode: legacy". The nft backend
/// does not touch that file and works (the netns is OURS, we have effective CAP_NET_ADMIN
/// in it). The rule is harmless (the INPUT policy is already ACCEPT); it only serves
/// to make `iptables-nft-save` report ≥1 line and the Kind tie fall to nft.
/// Best-effort, BEFORE the entrypoint's `execve` (the `select_iptables` runs at
/// entrypoint startup, before systemd) and still with CAP_NET_ADMIN.
fn seed_kind_nft() {
    for bin in ["/usr/sbin/iptables-nft", "/sbin/iptables-nft"] {
        if std::path::Path::new(bin).exists() {
            let _ = std::process::Command::new(bin)
                .args(["-A", "INPUT", "-j", "ACCEPT"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            return;
        }
    }
}

fn setup_node_cgroup_ns(cid: &str, limits: &[(&str, String)]) {
    // 1) Uncover the real cgroup2. On the rootless-with-network path the `ip netns exec` mounts
    //    a FRESH sysfs over `/sys` (WITHOUT cgroup2 → WITHOUT the
    //    `cgroup.controllers` file), covering the delegated cgroup2. It is detected by the ABSENCE
    //    of that file — a real cgroup2 ALWAYS has it, even without delegated
    //    controllers (reading "non-empty" gave a false-negative in that case).
    let real_cg2 = std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
    if !real_cg2 {
        // Hygiene: makes `/` (recursively) PRIVATE before the umount so the umount
        // does not escape this mount-ns. (The `ip netns exec` already set `/` to rslave, so the
        // umount does NOT propagate to the holder's mount-ns anyway — this is defense
        // in depth, not the cause of the readiness flakiness.) SAFETY: root in the
        // userns (full caps), only in this mount-ns.
        let _ = mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_REC | MsFlags::MS_PRIVATE,
            None::<&str>,
        );
        let _ = umount2("/sys", MntFlags::empty());
    }
    // 2) Move us to a SIBLING leaf of the `kind` cgroup, under the parent SCOPE, and delegate
    //    the scope's controllers to the leaf. `kind` (and the helpers) run in
    //    `<scope>/kind` — a PRECONDITION on whoever launches `kind`, which this engine
    //    does not enforce — freeing the `<scope>` root; this way the
    //    leaf `<scope>/dlx-<id>` gets cpu delegated (the node entrypoint requires it)
    //    AND as the cgroup-ns root it has 0 direct processes (the kubelet requires it).
    if let Some(base) = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("0::")
                    .map(|r| format!("/sys/fs/cgroup{}", r.trim()))
            })
        })
    {
        // The engine's own base, where every other container goes: empty, delegated,
        // and under the ceiling all of them share (#1770). Without one, the parent of
        // the current cgroup (the node inherits `<scope>/kind` from `kind`).
        let own = user_service_base(&base).filter(|b| std::fs::create_dir_all(b).is_ok());
        if let Some(b) = &own {
            apply_aggregate_ceiling(b);
        }
        if let Some(scope) = own.or_else(|| {
            std::path::Path::new(&base)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
        }) {
            // RACE-CLOSE (deterministic): delegating `subtree_control` with DIRECT
            // processes in the scope is rejected (no-internal-processes) → the `+cpu` did not
            // engage and the node did not become Ready (part of the ~50% flakiness, masked
            // by the retry). Wait (briefly) for the scope root to become EMPTY — the
            // launcher is expected to move `kind` to `<scope>/kind`; we close any window here.
            for _ in 0..30 {
                let empty = std::fs::read_to_string(format!("{scope}/cgroup.procs"))
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true); // unreadable → do not wait (best-effort)
                if empty {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            // Delegate the scope's controllers to the children. Best-effort: silent failure
            // on hosts without this delegated cgroup structure. `cpuset`/`io` only pass
            // if the host delegates them to the user session (drop-in `Delegate=cpu cpuset io
            // memory pids` in the `user@.service` — see AGENTS.md); without that, the kubelet
            // marks "missing required cgroups: cpuset" but the rest works.
            for ctrl in ["+cpuset", "+cpu", "+io", "+memory", "+pids"] {
                let _ = std::fs::write(format!("{scope}/cgroup.subtree_control"), ctrl);
            }
            let leaf = format!("{scope}/dlx-{cid}");
            // Same id → same leaf path, on purpose: a `container start` after a
            // `stop` (or `stack apply`/anything that re-spawns the SAME container
            // id) reuses it. `remove_container_cgroup` (below) is what is
            // SUPPOSED to leave this leaf gone-or-empty on the way out — but a
            // container created before that fix existed, or a `stop` that got
            // killed mid-cleanup, can still hand us a DIRTY leaf: the previous
            // boot's systemd already wrote its OWN `cgroup.subtree_control` here
            // (delegating to `init.scope`/`system.slice`/`kubelet.slice`/…) before
            // it died, and cgroup v2 refuses a MEMBER process in a cgroup that
            // has controllers delegated to children — "no internal processes",
            // the exact same rule the comment above already fights for `scope`.
            //
            // Measured live, reproduced deterministically: `create_dir_all`
            // succeeds (the leaf already exists), and the very next
            // `cgroup.procs` write fails silently with EBUSY — the cgroup-ns
            // root then anchors on the WRONG (outer, populated) cgroup instead,
            // and the guest's own kubelet never gets the delegated `cpu`
            // controller it demands. The node comes up, `run`/`start` both
            // report success, and only minutes later does `kubelet.service`
            // reveal it via `activating (auto-restart)` forever — nothing
            // between here and there had anything left to fail loudly on.
            //
            // Self-heal: on a first-attempt failure, tear the leaf down to
            // nothing and retry ONCE. A leaf that is genuinely fresh never
            // takes this branch (the plain write below just succeeds).
            if std::fs::create_dir_all(&leaf).is_ok()
                && std::fs::write(
                    format!("{leaf}/cgroup.procs"),
                    std::process::id().to_string(),
                )
                .is_err()
            {
                remove_cgroup_tree(&leaf);
                let _ = std::fs::create_dir_all(&leaf);
                let _ = std::fs::write(
                    format!("{leaf}/cgroup.procs"),
                    std::process::id().to_string(),
                );
            }
            // Best-effort like the rest: a file is missing when the host does not
            // delegate its controller, and the caller has already said so.
            for (file, value) in limits {
                let _ = std::fs::write(format!("{leaf}/{file}"), value);
            }
            // Record the leaf's real path for `remove_container_cgroup` to find
            // deterministically later — from a DIFFERENT process, possibly a
            // different session entirely, which cannot recompute `scope` the way
            // this function just did (that requires being INSIDE the leaf at the
            // moment of creation). Same convention as `slirp_container_sock`:
            // a small marker file in the temp dir, keyed by id, read once and
            // discarded. Best-effort — a write failure just means the OLD
            // 3-candidate guess in `remove_container_cgroup` is all that is left,
            // same as before this existed.
            let _ = std::fs::write(node_cgroup_leaf_marker(cid), &leaf);
        }
    }
    // 3) Anchor the cgroup-ns root at the CURRENT cgroup (the leaf, if the move worked).
    let _ = unshare(CloneFlags::CLONE_NEWCGROUP);
}

/// What the container's `init` needs to build the container from inside the
/// freshly cloned child.
///
/// This type exists because the call used to pass 37 positional arguments,
/// nine of them adjacent `bool`s that the compiler accepts in any order:
/// transposing `privileged` and `read_only` compiled, and silently disarmed a
/// security barrier. Named fields make that transposition an error at the
/// literal instead of a runtime surprise — which is the whole point, since the
/// child has already crossed the namespace boundary by the time it reads any
/// of this and can no longer be inspected from the parent.
///
/// Every field is a borrow or a `Copy` scalar: the whole spec is `Copy`, so it
/// travels into the `clone` closure without touching the child's allocator
/// (see the `main.rs` note on why the child must not allocate before `exec`).
#[derive(Clone, Copy)]
struct ContainerInitSpec<'a> {
    /// Prepared rootfs the child pivots into.
    rootfs: &'a str,
    /// Container id. Names the Kind node's dedicated cgroup leaf.
    cid: &'a str,
    /// The Kind node's limits, as `(cgroup file, value)`. Empty for the others,
    /// whose limits the parent writes (`setup_cgroup`).
    node_limits: &'a [(&'static str, String)],
    process: ProcessSpec<'a>,
    filesystem: FilesystemSpec<'a>,
    security: SecuritySpec<'a>,
    namespaces: NamespaceSpec,
    io: IoSpec,
}

/// What runs, as whom, and in what environment.
#[derive(Clone, Copy)]
struct ProcessSpec<'a> {
    /// Also the hostname set inside the container's UTS namespace.
    hostname: &'a str,
    /// Init command and its arguments, already `CString`-encoded for `execve`.
    argv: &'a [CString],
    env: &'a [String],
    /// Image `WorkingDir` (OCI); the child `chdir`s here before the exec.
    workdir: Option<&'a str>,
    /// `None` keeps the uid the namespace mapping produced.
    run_uid: Option<u32>,
    /// `None` keeps the gid the namespace mapping produced.
    run_gid: Option<u32>,
    group_add: &'a [u32],
    ulimits: &'a [String],
    sysctls: &'a [String],
    /// CRI `LinuxContainerResources.oom_score_adj`. `None` = leave whatever
    /// the kernel/cgroup already gave this process (today's behavior for
    /// everything that is not a CRI container with the field set).
    oom_score_adj: Option<i32>,
    /// Docker `--init`: wrap the command in a tiny reaping init as pid 1.
    init: bool,
    /// Podman `--umask`: file-mode creation mask set right before the `execve`.
    /// `None` leaves the inherited mask (the runtime default `0022`).
    umask: Option<u32>,
}

/// What the container sees on disk.
#[derive(Clone, Copy)]
struct FilesystemSpec<'a> {
    mounts: &'a [Mount],
    /// Remounts the rootfs read-only after the pivot.
    read_only: bool,
    tmpfs: &'a [String],
    devices: &'a [String],
    /// Decrypted `--secret-files` values, written into an in-namespace tmpfs.
    /// Held in the child's memory only — never touches the host filesystem.
    secret_files: &'a [(String, String)],
    /// `--config-files` values, written into an in-namespace tmpfs at
    /// `/run/config`. The cleartext sibling of `secret_files`.
    config_files: &'a [(String, String)],
}

/// The barriers raised around the container. Every field here can only weaken
/// or strengthen isolation, which is why they live together and are named.
#[derive(Clone, Copy)]
struct SecuritySpec<'a> {
    /// The five OCI capability sets the child installs (bounding/effective/
    /// permitted/inheritable/ambient). The docker/CRI path fills this with
    /// [`CapSets::from_keep`] (a single kept mask, ambient empty); an OCI bundle
    /// with explicit sets fills it verbatim so ambient caps are actually raised.
    caps: CapSets,
    apparmor: Option<&'a str>,
    selinux: Option<&'a str>,
    /// Skips seccomp entirely. The container runs with the host's syscall surface.
    seccomp_unconfined: bool,
    seccomp_profile_json: Option<&'a str>,
    seccomp_detect: bool,
    no_new_privs: bool,
    /// Grants the full capability set and skips the confinement below it.
    privileged: bool,
    masked_paths: &'a [String],
    readonly_paths: &'a [String],
    /// KRN-0004 (fatia 1): opt-in Landlock FS sandbox. Best-effort, applied on
    /// the NO_NEW_PRIVS path only, BEFORE seccomp. Defence in depth — never
    /// fatal (an old kernel just leaves it NotEnforced). Today it rides on
    /// `--read-only` (see the construction site); a dedicated opt-in is fatia 2.
    landlock: bool,
}

/// Which namespaces the child creates, joins or inherits.
#[derive(Clone, Copy)]
struct NamespaceSpec {
    /// Infra container to `setns` into for the pod's shared IPC + UTS.
    pod_infra_pid: Option<i32>,
    /// The child ends up with an EXCLUSIVE netns (not the host's under
    /// `--net host`, nor the holder's under the rootless ingress). Decides
    /// whether `net.*` sysctls are safe to apply.
    has_own_netns: bool,
    /// The child ends up with an EXCLUSIVE IPC namespace (`CLONE_NEWIPC`), not
    /// the host's under `--host-ipc` nor the infra's as a pod member. Decides
    /// whether the IPC sysctls (`kernel.sem`/`shm*`/`msg*`, `fs.mqueue.*`) are
    /// safe to apply.
    has_own_ipcns: bool,
    /// The child ends up with an EXCLUSIVE UTS namespace (`CLONE_NEWUTS`), not
    /// the host's under `--uts host`. Decides whether `sethostname` is safe (it
    /// would otherwise rename the host).
    has_own_utsns: bool,
    host_pid: bool,
    /// The child inherits the holder's user namespace instead of cloning one,
    /// so there is no uid_map handshake to wait for.
    inherit_userns: bool,
    /// Kind node (label `io.x-k8s.kind.*`): gets a dedicated cgroup namespace.
    /// A plain `--privileged` container keeps its cgroup hierarchy intact.
    node_cgroup: bool,
    /// Docker/Podman `--cgroupns=host`: keep the caller's cgroup namespace. The
    /// default is one of its own (see `enter_cgroup_namespace`). Ignored on the
    /// Kind node path, which runs its own in `setup_node_cgroup_ns`.
    cgroupns_host: bool,
}

/// The file descriptors tying the child back to the parent.
#[derive(Clone, Copy)]
struct IoSpec {
    detach: bool,
    /// Foreground run with `-i`: leave fd 0 as inherited. See
    /// [`RunSpec::stdin_open`].
    stdin_open: bool,
    /// Detached: the read end that becomes fd 0. See [`RunSpec::attach`].
    stdin_fd: Option<i32>,
    log_fd: Option<i32>,
    log_err_fd: Option<i32>,
    /// `(read, write)` of the userns handshake pipe: the child waits here for
    /// the parent to write uid_map/gid_map. `None` on the inherited-userns path.
    sync: Option<(i32, i32)>,
    /// `(read, write)` for handing the pty master back to the parent.
    console_sock: Option<(i32, i32)>,
    /// The child writes one byte here once it is past the point of no return.
    ready_w: Option<i32>,
    /// The child writes the reason here only when the `execvp` of its command
    /// FAILED; a successful `execvp` closes it (CLOEXEC) with nothing written.
    exec_w: Option<i32>,
    /// `(read, write)` of the CGROUP-PLACEMENT barrier, the non-userns twin of
    /// `sync`. The child BLOCKS on it right before `execvp`, and the parent
    /// releases it only after `setup_cgroup` has written the child into the
    /// resource-limited leaf — so the workload's FIRST page fault is charged to
    /// the container's cgroup, not the caller's. Without it, a child cloned
    /// without a user namespace races: it `execve`s and faults its memory in the
    /// window before the parent's `cgroup.procs` write, and that memory is never
    /// charged to the leaf (a cgroup v2 migration moves a task, never the pages
    /// it already faulted). Measured on the CRI OOM conformance spec: `dd bs=20M`
    /// under `-m 15Mi` kept running (20 MiB of anon pages, only ~3 MiB charged)
    /// instead of being OOM-killed. `None` on the userns path, where `sync`
    /// already carries the GO after `setup_cgroup`.
    cg_sync: Option<(i32, i32)>,
}

/// Minimal reaping init for Docker/Podman `--init`: forward termination signals
/// to the container's main process and reap EVERY orphan, returning the main
/// process's exit status (128+signal when it was killed). A tini in ~30 lines,
/// no extra binary. Runs as pid 1 inside the container after the fork in
/// [`container_init`]; the confinement (seccomp/caps/uid) was already applied
/// before the fork, so the reaper is as sandboxed as the workload.
fn reap_as_init(main_child: libc::pid_t) -> isize {
    use std::sync::atomic::{AtomicI32, Ordering};
    static MAIN: AtomicI32 = AtomicI32::new(0);
    extern "C" fn forward(sig: libc::c_int) {
        let m = MAIN.load(Ordering::Relaxed);
        if m > 0 {
            // SAFETY: async-signal-safe — `kill` is the only call, and it is on
            // the seccomp allowlist.
            unsafe {
                libc::kill(m, sig);
            }
        }
    }
    MAIN.store(main_child, Ordering::Relaxed);
    // A `stop` sends SIGTERM to pid 1 (us); forward it (and the other usual
    // termination signals) to the workload instead of dying and orphaning it.
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGQUIT, libc::SIGHUP] {
        // SAFETY: a zeroed `sigaction` with our handler; no preconditions.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = forward as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
    let mut main_code: isize = 0;
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: reap any child; `status` is a valid local.
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid == -1 {
            let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if e == libc::EINTR {
                continue; // interrupted by a forwarded signal — keep reaping
            }
            break; // ECHILD: nothing left
        }
        if pid == main_child {
            main_code = if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status) as isize
            } else if libc::WIFSIGNALED(status) {
                (128 + libc::WTERMSIG(status)) as isize
            } else {
                0
            };
            // Do NOT stop here: drain the main process's orphans until ECHILD so
            // none linger as zombies — the whole point of `--init`.
        }
    }
    main_code
}

/// Gives the container its own cgroup namespace, rooted at the leaf it is in, and
/// a view of it at `/sys/fs/cgroup`.
///
/// The directory was there and empty, so everything that sizes itself from
/// `memory.max`/`cpu.max` — a JVM, a Go or Node runtime — saw no limit at all and
/// took the host's (#1756). Read-only unless `--privileged`, as in Docker: the
/// limits are the engine's to write. Not mounted without the namespace, which
/// would show the host's whole tree.
///
/// Best-effort: a refusal leaves the container as it was before, with its limits
/// in force and no view of them.
fn enter_cgroup_namespace(privileged: bool, mounts: &[Mount]) {
    if unshare(CloneFlags::CLONE_NEWCGROUP).is_err() {
        return;
    }
    // The caller's own mount there (`-v /sys/fs/cgroup:/sys/fs/cgroup`) wins.
    if mounts.iter().any(|m| {
        let t = std::path::Path::new(&m.target);
        t == std::path::Path::new("/sys") || t.starts_with("/sys/fs/cgroup")
    }) {
        return;
    }
    let mut flags = MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC;
    if !privileged {
        flags |= MsFlags::MS_RDONLY;
    }
    // `/sys` is an empty directory of the image under `--net host`, where the
    // kernel refuses a new sysfs.
    let _ = std::fs::create_dir_all("/sys/fs/cgroup");
    let _ = mount(
        Some("cgroup2"),
        "/sys/fs/cgroup",
        Some("cgroup2"),
        flags,
        None::<&str>,
    );
}

fn container_init(spec: ContainerInitSpec<'_>) -> isize {
    let ContainerInitSpec {
        rootfs,
        cid,
        node_limits,
        process:
            ProcessSpec {
                hostname,
                argv,
                env,
                workdir,
                run_uid,
                run_gid,
                group_add,
                ulimits,
                sysctls,
                oom_score_adj,
                init,
                umask,
            },
        filesystem:
            FilesystemSpec {
                mounts,
                read_only,
                tmpfs,
                devices,
                secret_files,
                config_files,
            },
        security:
            SecuritySpec {
                caps,
                apparmor,
                selinux,
                seccomp_unconfined,
                seccomp_profile_json,
                seccomp_detect,
                no_new_privs,
                privileged,
                masked_paths,
                readonly_paths,
                landlock,
            },
        namespaces:
            NamespaceSpec {
                pod_infra_pid,
                has_own_netns,
                has_own_ipcns,
                has_own_utsns,
                host_pid,
                inherit_userns,
                node_cgroup,
                cgroupns_host,
            },
        io:
            IoSpec {
                detach,
                stdin_open,
                stdin_fd,
                log_fd,
                log_err_fd,
                sync,
                console_sock,
                ready_w,
                exec_w,
                cg_sync,
            },
    } = spec;
    // User namespace: wait for the PARENT to write uid_map/gid_map before continuing
    // (until then, we are `nobody` without caps). The received byte is the "you may proceed".
    // In the rootless ingress we inherit the holder's userns (already as uid 0) — no clone
    // nor sync, but the rootfs is treated as `userns` (we are root in the inherited userns).
    let userns = sync.is_some() || inherit_userns;
    if let Some((r, w)) = sync {
        // SAFETY: pipe fds inherited from the clone; close the write, read 1 byte from the read.
        unsafe {
            libc::close(w);
            let mut b = [0u8; 1];
            let _ = libc::read(r, b.as_mut_ptr() as *mut libc::c_void, 1);
            libc::close(r);
        }
    }
    // Child-side sub-profile of the parent's `mounts` phase — a no-op unless
    // DELONIX_PROFILE_SPAWN is set. `begin` clears the marks the clone copied from
    // the parent and stamps the GO; this is pure measurement (see `spawn_profile`).
    spawn_profile::begin();
    // Pod IPC/UTS sharing: join the infra container's IPC + UTS namespaces so the
    // pod's containers share System V/POSIX IPC and the UTS/hostname. The netns is
    // already joined (the `--pod` re-exec's `ip netns exec`). We run in the
    // holder's userns (via that re-exec), which OWNS these namespaces, so `setns`
    // has privilege — the reason the old `join_netns` setns failed rootless no
    // longer applies. IPC/UTS are "immediate" namespaces (setns moves us directly);
    // we suppressed CLONE_NEWIPC/NEWUTS in `spawn` so there is one to join into.
    if let Some(pid) = pod_infra_pid {
        for (sub, flag) in [
            ("ipc", CloneFlags::CLONE_NEWIPC),
            ("uts", CloneFlags::CLONE_NEWUTS),
        ] {
            let path = format!("/proc/{pid}/ns/{sub}");
            match open(
                path.as_str(),
                OFlag::O_RDONLY | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => {
                    // SAFETY: valid fd; setns joins the pod infra's ipc/uts ns.
                    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                    if setns(owned, flag).is_err() {
                        eprintln!("delonix: failed to join the pod {sub} namespace");
                        return 125;
                    }
                }
                Err(_) => {
                    eprintln!("delonix: pod {sub} namespace unavailable (infra pid {pid})");
                    return 125;
                }
            }
        }
    }
    if detach {
        if let Err(e) = detach_stdio(stdin_fd, log_fd, log_err_fd) {
            return setup_abort(&format!("failed to detach stdio: {e}"));
        }
    } else {
        // Foreground WITH a log pipe: capture stdout/stderr for `container
        // logs` while the shim echoes them to the operator. No-op when the
        // parent opened no pipe (console/tty runs, or no log path).
        if let Err(e) = attach_log_stdio(log_fd, log_err_fd) {
            return setup_abort(&format!("failed to attach log stdio: {e}"));
        }
        // BUG FIXED HERE: a foreground run without `-i` inherited the
        // operator's stdin, so `echo x | delonix run img cat` printed `x`
        // where docker and podman print nothing, and a container could read
        // input meant for the script that ran it. Without `-i`, fd 0 is
        // `/dev/null`. The `-t` path is left alone: there `setup_console`
        // already made the pty slave the process's stdin.
        if !stdin_open && console_sock.is_none() {
            if let Err(e) = null_stdin() {
                return setup_abort(&format!("failed to close stdin: {e}"));
            }
        }
    }
    // KIND node: BEFORE mounting the rootfs (which remounts `/sys`), gives the node a dedicated,
    // empty cgroup-ns root (uncovers the real cgroup2, moves us to a leaf,
    // `unshare(NEWCGROUP)`). This way the cgroup2 the rootfs will mount reflects the leaf
    // as root. Gated to the Kind node (label `io.x-k8s.kind.*`), NOT to every
    // `--privileged` — a normal privileged container should not have its cgroup
    // hierarchy meddled with. Best-effort.
    if node_cgroup {
        setup_node_cgroup_ns(cid, node_limits);
    }
    // `setup_rootfs` runs as the user ns creator (full caps, even being
    // `nobody`): the pivot_root and the files go to the host overlay (which accepts
    // the host uid). Without a user ns, it mounts `/dev` right away (bind of the host's real nodes).
    // With a user ns, `/dev` is mounted next, after the setuid — see below.
    // Read NOW, while the container's own directory and the volumes' host paths
    // are still visible — after `pivot_root` neither is. Applied further down
    // (see `apply_image_owners`).
    let OwnerWork {
        image: image_owners,
        on_rootfs: owners_on_rootfs,
        fresh: fresh_volumes,
    } = pending_owner_work(rootfs, run_uid.filter(|u| *u != 0), mounts);
    let seedable = seedable_volumes(mounts);
    if let Err(e) = setup_rootfs(
        rootfs,
        hostname,
        mounts,
        userns,
        devices,
        sysctls,
        host_pid,
        privileged,
        has_own_netns,
        has_own_ipcns,
        has_own_utsns,
    ) {
        eprintln!("delonix: failed to prepare the rootfs: {e}");
        return 126;
    }
    // The overlay mount, `pivot_root` and the /proc,/sys,/dev set are all inside
    // `setup_rootfs`: this is the suspected dominant slice of the `mounts` phase.
    spawn_profile::mark("setup_rootfs");
    if userns {
        // uid 0 INSIDE the user ns (= USERNS_UID_BASE on the host, mappable).
        // nonzero->0 copies permitted->effective (keeps caps).
        // SAFETY: we are the user ns creator -> we have CAP_SETUID/SETGID.
        // Fail-closed: if the switch ever failed, the rest of init would run as
        // the mapped base uid instead of 0 — every subsequent mount, chown and
        // the cap drop would be against the wrong credentials. `setgid` first
        // (after `setuid` the group can no longer change).
        let cred_ok = unsafe { libc::setgid(0) == 0 && libc::setuid(0) == 0 };
        if !cred_ok {
            return setup_abort("failed to assume uid/gid 0 inside the user namespace");
        }
        // /dev: tmpfs (now owned by uid 0) + bind of the host's real nodes from the
        // old root preserved by pivot_root. Then unmount it (no longer needed) —
        // `detach_old_root` severs the old tree's propagation first for an
        // `rshared` container, so the lazy unmount never reaches the host.
        setup_dev_userns("/.delonix_old", devices);
        let _ = detach_old_root("/.delonix_old", mounts.iter().any(Mount::is_rshared));
    }
    // Kind node: masks the systemd units that FAIL and delay boot in a rootless
    // container (kernel-fs mounts, module modprobe, udev/modules-load). Without
    // this, boot takes ~2min (each exhausts the timeout) and Kind gives up on readiness
    // detection ("Preparing nodes"). Here we are already post-pivot (`/` is the node's
    // rootfs), uid 0 in the userns and writable. Best-effort.
    if node_cgroup {
        mask_slow_node_units();
        // Bias the Kind `select_iptables` toward nft (the legacy backend is
        // unreadable in rootless — see `seed_kind_nft`). Still with CAP_NET_ADMIN,
        // in the node's netns, before the entrypoint's `execve`.
        seed_kind_nft();
    }
    // --privileged detached (Kind nodes): allocates a `/dev/console` (pty) for
    // PID 1 and captures it in the log. Must be AFTER the `/dev`/devpts is mounted (above)
    // and BEFORE dropping caps (the bind of `/dev/console` needs CAP_SYS_ADMIN).
    // The `detach_stdio` above already pointed the inherited stdio to /dev/null; this
    // re-points it to the pty. See `setup_console`.
    if let Some(cs) = console_sock {
        setup_console(cs);
    }
    apply_tmpfs(tmpfs); // --tmpfs (after the pivot, still with caps)
    if !secret_files.is_empty() {
        // --secret-files: in-namespace tmpfs (still with caps). Fails closed —
        // see `write_secret_files`'s doc comment for why a secret must never
        // fall through to the container's persistent rootfs.
        if let Err(e) = write_secret_files(secret_files) {
            return setup_abort(&format!("failed to confine secret files to tmpfs: {e}"));
        }
    }
    if !config_files.is_empty() {
        // --config-files: the cleartext sibling at `/run/config`. Not a
        // confidentiality barrier (a config is cleartext), but still fail-closed
        // so a container that asked for its config as files never starts silently
        // without it.
        if let Err(e) = write_config_files(config_files) {
            return setup_abort(&format!("failed to write config files to tmpfs: {e}"));
        }
    }
    // `--read-only`: remounts the rootfs (`/`) read-only. Volumes/dev/proc are
    // separate mounts and stay writable; the rest becomes immutable.
    //
    // Fail-closed, and it used to be `let _ =`. The flag is a security barrier
    // the caller asked for by name; a failed remount left the container running
    // with a WRITABLE rootfs and said nothing, so the only way to find out was
    // to write to it. Aborting here is safe and cheap: this is before the READY
    // byte below, so `spawn` reports `MountWait::InitExited` with the init's own
    // words and the container never counts as running.
    if read_only {
        if let Err(e) = mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY,
            None::<&str>,
        ) {
            return setup_abort(&format!(
                "--read-only was requested, but remounting the rootfs read-only failed: {e}"
            ));
        }
    }
    // --ulimit (before dropping CAP_SYS_RESOURCE). Fail-closed: see `apply_ulimits`.
    if let Err(e) = apply_ulimits(ulimits) {
        return setup_abort(&e);
    }
    apply_oom_score_adj(oom_score_adj); // CRI oom_score_adj, same reason/timing as --ulimit
                                        // Masked/read-only paths run HERE: after `pivot_root` (so the paths are the
                                        // container's own) and before `drop_capabilities` (they are mounts, and need
                                        // CAP_SYS_ADMIN in this mount namespace). Getting the order wrong either
                                        // masks the host's path or silently fails with EPERM.

    // The engine's own `/proc` defaults, moved here from `setup_rootfs` so the
    // refusal can name the path (see the note there).
    if let Err(e) = mask_proc_paths(privileged, host_pid) {
        return setup_abort(&e);
    }
    if let Err(e) = apply_masked_paths(masked_paths) {
        return setup_abort(&e);
    }
    if let Err(e) = apply_readonly_paths(readonly_paths, host_pid) {
        return setup_abort(&e);
    }
    // READY: the last mount is in. Everything that shapes this mount namespace —
    // pivot_root, the volumes, /dev, the tmpfs, the secret files, the read-only
    // remount, the masked/read-only paths — has happened, so from here on an
    // outsider that joins this namespace sees the container the caller asked
    // for. `spawn` blocks on the other end of this pipe until it reads this
    // byte, and THAT is what makes `run -d` mean "the container is up".
    //
    // The bug it closes, measured 2026-08-28 on this host, 3 of 12 runs: a
    // `container exec` issued right after `run -d` returned joined the mount
    // namespace BEFORE the `pivot_root` above, so `/` was still the HOST's.
    // It ran the HOST's `/bin/sh` and wrote the HOST's files —
    // `touch /tmp/<path-that-only-exists-on-the-host>` succeeded with exit 0.
    // Silent whenever the path exists on both sides, which is why it read as
    // flakiness for three days: a backup taken in that window archived an empty
    // volume and the failure surfaced two steps later, in the restore.
    //
    // Deliberately BEFORE the confinement work below (caps, seccomp,
    // `verify_confinement`, apparmor) and before `apply_image_owners`, which
    // walks the entries the image gives to someone other than root: none of
    // those change what a joiner sees, and making `run -d` wait on them would
    // trade one real defect for a visible slowdown.
    //
    // CLOEXEC (set by the `pipe2` in `spawn`): if this init dies before getting
    // here, or `execvp` runs without this write, the fd closes and the parent
    // reads EOF instead of blocking forever.
    // The confinement tail (setuid, /dev, tmpfs, secret/config files, read-only
    // remount, ulimits, masked/readonly paths) between `setup_rootfs` and here.
    spawn_profile::mark("confine_tail");
    if let Some(w) = ready_w {
        // SAFETY: our end of the pipe created in `spawn`; write 1 byte and close.
        unsafe {
            let b = [1u8; 1];
            let _ = libc::write(w, b.as_ptr() as *const libc::c_void, 1);
            libc::close(w);
        }
    }
    // CGROUP BEFORE THE WORKLOAD (non-userns twin of the userns GO at the top).
    // The child cloned WITHOUT a user namespace has, until here, run free: the
    // parent's `setup_cgroup`/`cgroup.procs` write races the `execvp` below. A
    // cgroup v2 migration moves a task, never the pages it already faulted, so a
    // workload that touches its memory in that window (`dd bs=20M` under `-m
    // 15Mi`) stays uncharged and is never OOM-killed — the CRI OOM conformance
    // spec failed on exactly this. We block here until the parent writes the GO
    // byte from `place_without_userns`, which it does only after `setup_cgroup`
    // placed us in the leaf. Not later: the cgroup namespace just below is rooted
    // at the cgroup we are in when it is made. The userns path never reaches here
    // with a pipe (its GO is `sync`, consumed at the top).
    if let Some((r, w)) = cg_sync {
        // SAFETY: pipe fds inherited from the clone; close the write, read the
        // 1-byte GO from the read, close the read. Same shape as the userns `sync`.
        unsafe {
            libc::close(w);
            let mut b = [0u8; 1];
            let _ = libc::read(r, b.as_mut_ptr() as *mut libc::c_void, 1);
            libc::close(r);
        }
    }
    // Skipped on the Kind node path, which ran its own in `setup_node_cgroup_ns`.
    // While we are still uid 0 with every capability: the switch and the drop
    // below take away what both steps need.
    if !cgroupns_host && !node_cgroup {
        enter_cgroup_namespace(privileged, mounts);
    }
    // After the READY byte so the flush never sits in the parent's `mounts`
    // window; `cid` ties this child line to its parent line in the JSONL.
    spawn_profile::child_flush(cid);
    // The container gets what the IMAGE gives, and nothing else (ADR-0062).
    //
    // This used to be `chown -R uid:gid /`: measured, it made a non-root user
    // the owner of 940 of 986 entries of its root filesystem — it could write
    // `/etc/passwd` and replace its own binary — and the walk crossed mount
    // points, so a bind-mounted HOST directory was re-owned to a subuid and its
    // owner could no longer write his own files.
    //
    // Outside the user-switch block below, because the ownership is the image's
    // and not the switch's — see `pending_owner_work` for the defect that
    // standing inside it caused. Here CAP_CHOWN is still held (the switch keeps
    // it, and `drop_capabilities` is further down) and `pivot_root` has already
    // happened, so every path resolves inside the container. Skipped when the
    // lower stack carries the owners as a layer (ADR-0125).
    if owners_on_rootfs {
        apply_image_owners(&image_owners);
    }
    own_seeded_volumes(&seedable, &image_owners);
    // image `USER` (≠ root): switch to the requested uid/gid HERE, while the
    // capabilities to do it are still held — and keep them across the switch
    // (`PR_SET_KEEPCAPS`), so the confinement below narrows them exactly as it
    // does for a root container. runc's order.
    //
    // It used to run last, just before the `execve`, AFTER `drop_capabilities`.
    // With `--cap-drop ALL` (every pod that follows the Kubernetes restricted
    // profile, the kubeadm CoreDNS among them) CAP_SETUID/CAP_SETGID were already
    // gone, and the container died with `setuid(65532) failed — the image USER
    // is not mapped` — a message about a subuid map, for a missing capability.
    // Measured 2026-09-15 on a kubeadm node: CoreDNS in CrashLoopBackOff with
    // exactly that, reproduced by hand with `--cap-drop ALL --user 65532`, and
    // the same run without `--cap-drop` started.
    //
    // What the process ends up with does not change: the `execve` of a non-root
    // uid recomputes its capabilities from the file (and, under NO_NEW_PRIVS,
    // never beyond what it already had), so it still reaches the program with
    // none of its own.
    let mut user_switched = false;
    if let Some(uid) = run_uid.filter(|u| *u != 0) {
        let gid = run_gid.unwrap_or(uid);
        own_fresh_volumes(&fresh_volumes, &image_owners, uid, gid);
        // The stdout/stderr are the log_shim's pipe, created as uid 0. "unprivileged"
        // images (nginx, etc.) link /var/log/.../*.log → /dev/stdout
        // (= /proc/self/fd/1) and REOPEN it already as the USER — which would fail without
        // the pipe belonging to it. fchown of the 3 fds gives them that access.
        // SAFETY: fchown over valid open fds (0/1/2); errors ignored.
        unsafe {
            libc::fchown(0, uid, gid);
            libc::fchown(1, uid, gid);
            libc::fchown(2, uid, gid);
        }
        let mut groups: Vec<u32> = vec![gid];
        groups.extend_from_slice(group_add);
        groups.dedup();
        if let Err(e) = switch_user_keeping_caps(uid, gid, &groups, true) {
            eprintln!("delonix: {e}");
            return 126;
        }
        user_switched = true;
    }
    // Supplementary groups with NO uid switch — reset UNCONDITIONALLY, even with
    // an empty `group_add`, or the init keeps the groups inherited from the host
    // `delonix` process (unmapped in the userns, a row of 65534 that leaks the
    // host's identity). It ran just before the `execve`, AFTER `drop_capabilities`,
    // so with `--cap-drop ALL` CAP_SETGID was gone and every such container logged
    // `setgroups([]) failed` (#1084). Here, before the drop, it still holds it.
    if !user_switched {
        let mut groups: Vec<u32> = group_add.to_vec();
        groups.dedup();
        // SAFETY: we are root in the user ns → setgroups succeeds for mapped gids.
        // A zero-length list with a dangling-but-valid ptr clears groups.
        // Under a single-uid map `write_userns_maps` has written `deny` to
        // `/proc/<pid>/setgroups`, as the kernel requires before an unprivileged
        // `gid_map`, so this call fails every time and there is nothing to warn
        // about. A rootless user without a subordinate range saw the warning on
        // every container start.
        if unsafe { libc::setgroups(groups.len(), groups.as_ptr()) } != 0
            && !setgroups_denied(
                &std::fs::read_to_string("/proc/self/setgroups").unwrap_or_default(),
            )
        {
            eprintln!(
                "delonix: setgroups({groups:?}) failed — are the gids inside the mapped range?"
            );
        }
    }
    if no_new_privs {
        set_no_new_privs(); // no execve gains privileges (anti-escalation)
                            // KRN-0004: Landlock FS sandbox — BEFORE seccomp, so `landlock_*` need
                            // not be in the seccomp allowlist, and on the NNP path only (unprivileged
                            // Landlock requires NO_NEW_PRIVS, just set above). Best-effort: never
                            // aborts the container — an old kernel leaves it NotEnforced.
        if landlock {
            apply_landlock(mounts, tmpfs);
        }
        drop_capabilities(&caps); // drop caps (after the mounts, before the exec)
        apply_seccomp(
            seccomp_unconfined,
            seccomp_detect,
            false,
            seccomp_profile_json,
        ); // allowlist (default-deny)
    } else {
        // NNP off: the filter has to go in while CAP_SYS_ADMIN is still held
        // (see `install_filter_privileged`), so the two steps swap. Confined to
        // THIS branch on purpose — the default path above stays byte-for-byte as
        // it was, and `verify_confinement` below checks the result of either.
        apply_seccomp(
            seccomp_unconfined,
            seccomp_detect,
            true,
            seccomp_profile_json,
        );
        drop_capabilities(&caps);
    }
    // FAIL-CLOSED: confirms the confinement REALLY took effect before the execve.
    // Runs BEFORE the USER's `setuid` (further below) and BEFORE `apply_env` (so it reads the
    // ENGINE's opt-out, not the container's). See `verify_confinement`.
    if !insecure_besteffort() {
        if let Err(e) = verify_confinement(!seccomp_unconfined, caps.bounding, no_new_privs) {
            eprintln!("delonix: confinement NOT verified ({e}); aborting the container");
            return 126;
        }
    }
    if let Some(p) = apparmor {
        // MAC confinement (AppArmor) — transitions on the execve. Fatal: running
        // unconfined when confinement was asked for is the failure this refuses
        // to hand over silently. 126 is the same code the confinement check
        // above uses for "could not be made safe".
        if let Err(e) = apply_apparmor(p) {
            eprintln!(
                "delonix: --apparmor {p}: {e}. The container would run UNCONFINED, so it is not \
                 being started."
            );
            return 126;
        }
    }
    if let Some(c) = selinux {
        // MAC confinement (SELinux) — fatal on SELinux hosts, exactly like
        // AppArmor above: running with the wrong/inherited context when one was
        // requested is a silent loss of isolation. A no-op on non-SELinux hosts.
        if let Err(e) = apply_selinux(c) {
            eprintln!(
                "delonix: --security-opt label={c}: {e}. The container would run with the wrong \
                 SELinux context, so it is not being started."
            );
            return 126;
        }
    }
    // image CWD (OCI `WorkingDir`) — AFTER the pivot, BEFORE the exec. Without this,
    // entrypoints that operate on the CWD (redis/postgres `chown -R .`) run from `/`
    // and touch `/sys` (RO). If the dir does not exist, create it (Docker WORKDIR semantics).
    if let Some(w) = workdir.filter(|w| !w.is_empty() && *w != "/") {
        let _ = std::fs::create_dir_all(w);
        if chdir(w).is_err() {
            eprintln!("delonix: warning — failed to enter WORKDIR {w}");
        }
    }
    // `HOME` resolves from the container-user's passwd entry (`/` when absent),
    // so a non-root `USER`/`runAsUser` without an entry no longer inherits a
    // hardcoded `/root`. The uid 0 default matches a root container.
    apply_env(hostname, env, run_uid.unwrap_or(0)); // clean environment + image/stack/CLI ENV
                                                    // Podman `--umask`: set the file-mode creation mask the command inherits.
                                                    // Last thing before the exec so nothing above (mounts, tmpfs) is affected by
                                                    // it. SAFETY: `umask` cannot fail and has no error return.
    if let Some(m) = umask {
        // SAFETY: libc umask always succeeds, returning the previous mask.
        unsafe {
            libc::umask(m as libc::mode_t);
        }
    }
    // Docker/Podman `--init`: become a tiny reaping init. Everything above (the
    // namespace entry, privilege drop, seccomp, cgroup) has already run, so BOTH
    // sides inherit the same confinement — the simplest correct model (the child
    // needs no second drop). The PARENT stays pid 1, forwards termination signals
    // to the command and reaps every orphan; the CHILD execs the command. A
    // failed `fork` falls through to exec directly (no reaper) rather than
    // refusing to start. Seccomp already allows `clone`/`wait4`/`kill`/
    // `rt_sigaction` (a container must be able to fork), so this needs no profile
    // change.
    if init {
        // SAFETY: a plain fork in pid 1 after all setup; no allocator work runs
        // in the child before `execvp` below.
        match unsafe { libc::fork() } {
            -1 => { /* fork failed — run the command directly, without a reaper */ }
            0 => { /* child: fall through to the exec below */ }
            main_child => return reap_as_init(main_child),
        }
    }
    let err = execvp(&argv[0], argv).unwrap_err();
    let reason = report_exec_failure(&argv[0], err);
    let code = exec_failure_code(err);
    if let Some(w) = exec_w {
        // SAFETY: our end of the pipe created in `spawn`; the reason goes to the
        // parent, which is waiting for it on a detached start. SIGPIPE ignored
        // first: a parent that stopped waiting has closed its end, and dying of
        // the signal would replace the 126/127 every caller reads.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            let _ = libc::write(w, reason.as_ptr() as *const libc::c_void, reason.len());
            libc::close(w);
        }
    }
    code as isize
}

/// Makes each path unreadable inside the container.
///
/// runc's technique, and the reason it is two techniques: a FILE is covered by
/// bind-mounting `/dev/null` over it (reads give EOF, exec gives EACCES), a
/// DIRECTORY by mounting an empty read-only tmpfs (listing gives nothing). There
/// is no single mount that does both, and using the tmpfs on a file fails with
/// ENOTDIR.
///
/// Best-effort per path, and loudly: a path that cannot be masked is a hole in a
/// confinement the caller asked for, so it says so rather than failing the whole
/// container — the same shape as the other `apply_*` in this file.
/// The paths runc masks by default, and for the same reasons. `mask_proc_paths`
/// already covers `/proc/sysrq-trigger` (host panic/reboot) and `/proc/kcore`
/// (kernel RAM) because those are the ones that grant host CONTROL; these are
/// the rest of runc's list, which leak host INFORMATION:
/// `/proc/timer_list` and `/proc/sched_debug` print kernel pointers (material
/// for defeating KASLR), `/proc/interrupts` has been used as a timing
/// side-channel against keystrokes, `/proc/keys` exposes the host keyring, and
/// `/sys/firmware` carries platform tables. Read-only in a rootless user
/// namespace, but reading is the whole attack here.
///
/// A caller that passes its own list (the CRI, which relays the kubelet's) is
/// authoritative and this default does not apply — a privileged pod empties the
/// list deliberately.
///
/// `/proc/sysrq-trigger` is HERE, and not in [`DEFAULT_READONLY_PATHS`] where
/// runc keeps it, because here is what this engine does to it:
/// `mask_proc_paths` binds `/dev/null` over it in every container, and
/// `apply_readonly_paths` skips a masked path on purpose (masked wins). Listed
/// as read-only, `inspect` said one thing while the container got another
/// (e2e 2026-12-08, `semantics-masked-vs-readonly`). Masking it a second time
/// is harmless: `/proc/kcore` has always been in both.
pub const DEFAULT_MASKED_PATHS: &[&str] = &[
    "/proc/acpi",
    "/proc/asound",
    "/proc/interrupts",
    "/proc/keys",
    "/proc/kcore",
    "/proc/latency_stats",
    "/proc/sched_debug",
    "/proc/scsi",
    "/proc/sysrq-trigger",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/sys/devices/virtual/powercap",
    "/sys/firmware",
];

/// The paths runc keeps read-only by default. For a non-privileged container
/// `/proc/sys` is also remounted read-only by `mask_proc_paths`; these are the remaining `/proc`
/// subtrees where a write is a host-level effect (`/proc/irq` steers interrupt
/// affinity, `/proc/bus` reaches PCI config space). runc's
/// `/proc/sysrq-trigger` is masked instead (see [`DEFAULT_MASKED_PATHS`]).
pub const DEFAULT_READONLY_PATHS: &[&str] = &["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys"];

fn apply_masked_paths(paths: &[String]) -> std::result::Result<(), String> {
    for p in paths {
        let Ok(md) = std::fs::metadata(p) else {
            // Not present = nothing to mask. `/proc/kcore` on a kernel without it
            // is the ordinary case, not an error.
            continue;
        };
        let r = if md.is_dir() {
            mount(
                Some("tmpfs"),
                p.as_str(),
                Some("tmpfs"),
                MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
                Some("size=0k"),
            )
        } else {
            mount(
                Some("/dev/null"),
                p.as_str(),
                None::<&str>,
                MsFlags::MS_BIND,
                None::<&str>,
            )
        };
        // Fail-closed: the path EXISTS and the caller named it on the command
        // line, so a failure here means they believe something is masked that is
        // not. Reported by `setup_abort` at the call site, before the READY byte.
        if let Err(e) = r {
            return Err(format!("could not mask '{p}' (requested explicitly): {e}"));
        }
    }
    Ok(())
}

/// Whether `p` is already covered by a bind of `/dev/null` — i.e. masked.
///
/// Compared by device number against `/dev/null` itself rather than the literal
/// `1:3`, so this keeps telling the truth on a kernel that numbers it otherwise.
fn is_masked_with_dev_null(p: &str) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let (Ok(md), Ok(null)) = (std::fs::metadata(p), std::fs::metadata("/dev/null")) else {
        return false;
    };
    md.rdev() == null.rdev() && md.file_type().is_char_device()
}

/// Remounts each path read-only inside the container.
///
/// Two steps, and both are required: a bind of the path onto ITSELF to get a
/// mount to modify, then a `MS_REMOUNT|MS_RDONLY|MS_BIND` on it. Passing
/// `MS_RDONLY` on the first bind is silently ignored by the kernel — the classic
/// mistake, and it produces a path that reports success and stays writable.
fn apply_readonly_paths(paths: &[String], host_pid: bool) -> std::result::Result<(), String> {
    for p in paths {
        if std::fs::metadata(p).is_err() {
            continue;
        }
        // MASKED WINS, and this skip is load-bearing. A path covered by a
        // `/dev/null` bind (`mask_proc_paths` for the engine's own defaults,
        // `apply_masked_paths` for the caller's) is already stronger than
        // read-only: writes go to the void. Remounting THAT read-only is both
        // pointless and refused by the kernel with EPERM — and since both lists
        // became fail-closed, the refusal would take the whole container down.
        // Measured: `/proc/sysrq-trigger` was in the default list of BOTH, so
        // without this skip every container was refused; a caller's own
        // `--readonly-path` (or the kubelet's list, through the CRI) can still
        // name it.
        if is_masked_with_dev_null(p) {
            continue;
        }
        // Fail-closed, both steps. The second one especially: a failed remount
        // leaves the bind from the first step in place, so the path looks
        // mounted and stays WRITABLE — the caller asked for read-only by name
        // and would get the opposite, silently.
        let ro = mount(
            Some(p.as_str()),
            p.as_str(),
            None::<&str>,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None::<&str>,
        )
        .and_then(|_| {
            mount(
                Some(p.as_str()),
                p.as_str(),
                None::<&str>,
                MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY | MsFlags::MS_REC,
                None::<&str>,
            )
        });
        if let Err(e) = ro {
            // Under `--host-pid`, `/proc` is a recursive bind of the host's
            // `/proc` (the kernel refuses a fresh procfs in the host's pidns),
            // so these `/proc/*` subtrees carry the host's locked submounts and
            // cannot be remounted read-only in a rootless user namespace
            // (EINVAL/EPERM). Same reasoning as `mask_proc_paths`: the user
            // namespace already refuses the host-level writes these guard, so
            // DEGRADE to a warning rather than abort a container Docker/Podman
            // would run. Any OTHER path (or without `--host-pid`) stays
            // FAIL-CLOSED — a named path left writable is the silent opposite of
            // what was asked.
            if ro_failure_is_tolerable(host_pid, p) {
                eprintln!(
                    "delonix: '{p}' left writable under --host-pid — the shared host /proc \
                     cannot be remounted read-only rootless ({e}); the user namespace still \
                     refuses the host-level writes it guards"
                );
            } else {
                return Err(format!(
                    "could not make '{p}' read-only (requested explicitly): {e}"
                ));
            }
        }
    }
    Ok(())
}

/// `chown -R <uid>:<gid>` of `root` using **`lchown`** (never follows symlinks — a
/// malicious symlink inside the tree, e.g. `usr/x -> /etc/shadow`, cannot make us
/// change the ownership of a file outside the tree). Skips `proc`/`sys`/`dev` at the
/// top (they are mounts, not part of the exported rootfs). Best-effort: individual
/// errors are ignored (special files), what matters is the app's tree.
///
/// Public because it is shared with `delonix-bin` (rootless FLAT rootfs) —
/// **never reimplement this with `std::fs::chown`/`std::os::unix::fs::chown`**, which
/// follows symlinks.
pub fn lchown_tree(root: &std::path::Path, uid: u32, gid: u32) {
    fn lchown_path(p: &std::path::Path, uid: u32, gid: u32) {
        if let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) {
            // SAFETY: lchown over a valid path; does not follow the symlink.
            unsafe {
                libc::lchown(c.as_ptr(), uid, gid);
            }
        }
    }
    fn rec(dir: &std::path::Path, uid: u32, gid: u32, depth: u32) {
        if depth > 64 {
            return;
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for ent in entries.flatten() {
            let p = ent.path();
            let ft = ent.file_type().ok();
            lchown_path(&p, uid, gid);
            if ft.map(|t| t.is_dir()).unwrap_or(false) {
                rec(&p, uid, gid, depth + 1);
            }
        }
    }
    for top in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = top.file_name();
        if matches!(name.to_str(), Some("proc") | Some("sys") | Some("dev")) {
            continue;
        }
        let p = top.path();
        lchown_path(&p, uid, gid);
        if top.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            rec(&p, uid, gid, 0);
        }
    }
}

/// The ownership work a container's init owes its rootfs, read while the
/// container's directory and the volumes' host paths are still visible: the
/// image's own owners, and the empty named volumes to hand to its user.
///
/// The two halves are gated differently on purpose, and getting that wrong was
/// a real defect.
///
/// The image's owners go to EVERY container, whatever uid its first process
/// has. They used to be read only for a non-root `run_uid`, and that gate was
/// the whole of a bug reported as "`build` loses ownership when it commits a
/// layer". Measured on a commit over `nginx-unprivileged`: the committed
/// layer's tar and its `.owners` sidecar both carried `101 0 etc/nginx` and
/// `0 42 etc/shadow` correctly, and a container of that image still read `0 0`
/// for both — because the Dockerfile's `USER root` closed this gate. The same
/// image forced to `--user 101` showed 101 and 42, and a PULLED
/// `nginx-unprivileged` forced to `--user 0` lost them identically. `build` was
/// never the variable; the uid of the first process was.
///
/// A root first process needs them as much as a non-root one. The usual shape
/// of nginx, postgres and every `gosu`/`su-exec` entrypoint is a root master
/// that drops to its own user, and `/var/cache/nginx` owned by root is exactly
/// what breaks then — with the failure landing inside the image's entrypoint,
/// far from here. `/etc/shadow`'s `gid=42` backs the setgid `unix_chkpwd`.
/// Docker and Podman have no equivalent gate: they unpack each layer with its
/// tar ownership, so an image's owners are its container's whoever runs. This
/// index exists to emulate that (ADR-0062), and withholding it from root
/// containers made the emulation diverge from what it emulates.
///
/// The fresh volumes stay gated: "an empty named volume belongs to the
/// container's user" has no meaning when that user is root, which already owns
/// the unpacked tree (see [`own_fresh_volumes`]).
fn pending_owner_work(rootfs: &str, non_root: Option<u32>, mounts: &[Mount]) -> OwnerWork {
    let image = pending_image_owners(rootfs);
    let fresh = match non_root {
        Some(_) => empty_named_volumes(mounts),
        None => Vec::new(),
    };
    // ADR-0125: the lower stack already carries these owners as a layer, so
    // giving them back here would only copy each entry up again.
    let layered = std::path::Path::new(rootfs)
        .parent()
        .is_some_and(|b| b.join(delonix_compute::owners::LAYERED_FILE).exists());
    OwnerWork {
        image,
        on_rootfs: !layered,
        fresh,
    }
}

/// What [`pending_owner_work`] found for a container's init to do.
struct OwnerWork {
    /// The image's non-root owners, when they have not been read before.
    image: Vec<delonix_compute::owners::Owner>,
    /// Whether the init gives [`Self::image`] back on the root filesystem.
    /// `false` when the stack carries them as a layer (ADR-0125); the index
    /// still decides who gets an empty named volume.
    on_rootfs: bool,
    /// The targets of the empty named volumes to hand to a non-root user.
    fresh: Vec<String>,
}

/// The image's non-root owners for this container, when they have not been
/// applied yet — and marks them as applied.
///
/// Reads `overlay-owners` beside the container's `merged/` (written by the image
/// store's `prepare_overlay`/`mount_rootfs`). Once per container on purpose: the
/// write layer keeps what was applied, and a second pass on a later start would
/// undo an ownership change the container made itself. A container with no such
/// file (a flat rootfs, or one created before the index existed) gets nothing.
fn pending_image_owners(rootfs: &str) -> Vec<delonix_compute::owners::Owner> {
    let Some(base) = std::path::Path::new(rootfs).parent() else {
        return Vec::new();
    };
    let applied = base.join("overlay-owners.applied");
    if applied.exists() {
        return Vec::new();
    }
    let Ok(bytes) = std::fs::read(base.join(delonix_compute::owners::OWNERS_FILE)) else {
        return Vec::new();
    };
    let _ = std::fs::File::create(&applied);
    delonix_compute::owners::decode(&bytes)
}

/// The targets of the NAMED volumes that are still empty.
///
/// A named volume is recognised by its shape on disk — `<volumes>/<name>/_data`
/// with the store's `meta.json` beside it, or a storage pool's `<name>/_data`
/// with the pool's owner stamp beside it — so a bind mount of a host path is
/// never one, whatever it is called. Empty is what makes it safe to give to the
/// container's user: there is no file in it whose ownership could be changed.
fn empty_named_volumes(mounts: &[Mount]) -> Vec<String> {
    mounts
        .iter()
        .filter(|m| !m.readonly && is_empty_named_volume(std::path::Path::new(&m.source)))
        .map(|m| m.target.clone())
        .collect()
}

/// Gives each volume that is still empty what the image has at its mount point
/// (see [`volume_seed`]). Before the binds: a mount hides what it is mounted on.
///
/// A copy that fails stops the start. The alternative is what this replaces: a
/// container that runs over an empty directory where its files should be.
fn seed_empty_volumes(rootfs: &str, mounts: &[&Mount]) -> nix::Result<()> {
    for m in mounts {
        let data = std::path::Path::new(&m.source);
        if !mount_target_safe(&m.target) || !is_empty_named_volume(data) {
            continue;
        }
        let Some(image_dir) = safe_bind_target(rootfs, &m.target).filter(|p| p.is_dir()) else {
            continue;
        };
        let tag = std::process::id().to_string();
        if let Err(e) = volume_seed::seed(&image_dir, data, &tag) {
            eprintln!(
                "delonix: could not copy the image's {} into its empty volume: {e}",
                m.target
            );
            return Err(nix::errno::Errno::from_i32(
                e.raw_os_error().unwrap_or(libc::EIO),
            ));
        }
    }
    Ok(())
}

/// The targets of the volumes [`seed_empty_volumes`] may fill, read before it does.
fn seedable_volumes(mounts: &[Mount]) -> Vec<String> {
    mounts
        .iter()
        .filter(|m| is_empty_named_volume(std::path::Path::new(&m.source)))
        .map(|m| m.target.clone())
        .collect()
}

/// The image's owners INSIDE the volumes that were filled from it. The copy took
/// the owners the root filesystem had on disk, which are the image's only when the
/// lower stack carries them as a layer (ADR-0125). The mount point itself is
/// [`own_fresh_volumes`]'s.
fn own_seeded_volumes(targets: &[String], owners: &[delonix_compute::owners::Owner]) {
    for o in seeded_owners(targets, owners) {
        lchown_one(&std::path::Path::new("/").join(&o.path), o.uid, o.gid);
    }
}

/// The `owners` strictly below one of `targets`. PURE.
fn seeded_owners<'a>(
    targets: &[String],
    owners: &'a [delonix_compute::owners::Owner],
) -> Vec<&'a delonix_compute::owners::Owner> {
    owners
        .iter()
        .filter(|o| {
            targets.iter().any(|t| {
                let t = std::path::Path::new(t.trim_start_matches('/'));
                o.path != t && o.path.starts_with(t)
            })
        })
        .collect()
}

fn is_empty_named_volume(source: &std::path::Path) -> bool {
    // A volume in a storage pool has the same shape with the pool's owner
    // stamp beside it instead of the store's record (ADR-0067).
    let named = source.file_name().is_some_and(|n| n == "_data")
        && source.parent().is_some_and(|p| {
            p.join("meta.json").is_file() || p.join(".delonix-volume.json").is_file()
        });
    named
        && std::fs::read_dir(source)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false)
}

/// Gives back the entries the image gave to a user other than root.
///
/// Runs after `pivot_root`, so every path resolves inside the container's root:
/// a symlink the image planted cannot lead out of it. An entry that resolves
/// onto ANOTHER filesystem — a volume or a bind mount covering that path — is
/// skipped: what is mounted there is not the image's, and on a bind mount it is
/// the host's. `lchown` never follows the last component. Best-effort per entry
/// (a path a higher layer deleted is simply not there).
fn apply_image_owners(owners: &[delonix_compute::owners::Owner]) {
    use std::os::unix::fs::MetadataExt;
    let Ok(root_dev) = std::fs::symlink_metadata("/").map(|m| m.dev()) else {
        return;
    };
    for o in owners {
        let path = std::path::Path::new("/").join(&o.path);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.dev() != root_dev {
            continue;
        }
        lchown_one(&path, o.uid, o.gid);
        // The kernel clears setuid/setgid on a chown. An image's setgid binary
        // (`unix_chkpwd`, group `shadow`) must keep the bit the image gave it,
        // so the mode goes back. Not for a symlink: it has no mode of its own,
        // and `chmod` would follow it.
        let special = meta.mode() & 0o6000 != 0;
        if special && !meta.file_type().is_symlink() {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &path,
                std::fs::Permissions::from_mode(meta.mode() & 0o7777),
            );
        }
    }
}

/// An empty named volume belongs to whoever the image gives its mount point to
/// and, when the image names nobody, to the container's user.
///
/// Docker's rule for the first half; the second is this engine's: a volume
/// created for this container, with nothing in it, at a path the image does not
/// own, has no other owner to infer, and leaving it to root would make the
/// user's own volume unwritable. Never a volume that already holds data, never a
/// bind mount (`empty_named_volumes` lists neither).
fn own_fresh_volumes(
    targets: &[String],
    owners: &[delonix_compute::owners::Owner],
    uid: u32,
    gid: u32,
) {
    for target in targets {
        let (u, g) = fresh_volume_owner(target, owners, uid, gid);
        lchown_one(std::path::Path::new(target), u, g);
    }
}

/// Who an empty named volume mounted at `target` belongs to: the image's owner
/// of that path, or the container's user when the image names none. PURE.
fn fresh_volume_owner(
    target: &str,
    owners: &[delonix_compute::owners::Owner],
    uid: u32,
    gid: u32,
) -> (u32, u32) {
    let rel = std::path::Path::new(target.trim_start_matches('/'));
    owners
        .iter()
        .find(|o| o.path == rel)
        .map_or((uid, gid), |o| (o.uid, o.gid))
}

/// `lchown` of one path; never follows a symlink. Errors are ignored.
fn lchown_one(path: &std::path::Path, uid: u32, gid: u32) {
    if let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
        // SAFETY: `c` is a valid NUL-terminated path owned by this frame.
        unsafe {
            libc::lchown(c.as_ptr(), uid, gid);
        }
    }
}

/// PID limit per container (anti fork-bomb). Defined once, in the compute context,
/// and re-exported here so a caller of this crate names the engine's number instead
/// of copying it.
pub use delonix_compute::DEFAULT_PIDS_MAX;

/// Encodes an eBPF instruction (8 bytes) into a `u64` (little-endian).
fn bpf_insn(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> u64 {
    (code as u64)
        | (((dst & 0xf) as u64) << 8)
        | (((src & 0xf) as u64) << 12)
        | ((off as u16 as u64) << 16)
        | ((imm as u32 as u64) << 32)
}

/// Loads a `CGROUP_DEVICE` eBPF program that **denies block devices**
/// (disks) and permits char ones, and attaches it to the container's cgroup. It is the
/// cgroup v2 *device cgroup* (device control via eBPF, like runc).
/// Best-effort: if the kernel does not support it, the other layers (caps/seccomp/userns/
/// AppArmor) already deny device access.
fn attach_device_filter(cgroup: &str) -> bool {
    const BPF_PROG_LOAD: i64 = 5;
    const BPF_PROG_ATTACH: i64 = 8;
    const BPF_PROG_TYPE_CGROUP_DEVICE: u32 = 15;
    const BPF_CGROUP_DEVICE: u32 = 6;

    // Program: r2 = ctx->access_type; type = r2 & 0xffff;
    //           if type == 1 (BLK) -> r0=0 (deny); otherwise r0=1 (allow).
    let insns: [u64; 7] = [
        bpf_insn(0x61, 2, 1, 0, 0),      // LDX_W r2 = *(u32*)(r1+0)
        bpf_insn(0x54, 2, 0, 0, 0xffff), // AND32 r2 &= 0xffff
        bpf_insn(0x15, 2, 0, 2, 1),      // JEQ r2,1 -> +2 (BLK = negar)
        bpf_insn(0xb7, 0, 0, 0, 1),      // MOV r0 = 1 (permitir)
        bpf_insn(0x95, 0, 0, 0, 0),      // EXIT
        bpf_insn(0xb7, 0, 0, 0, 0),      // MOV r0 = 0 (negar)
        bpf_insn(0x95, 0, 0, 0, 0),      // EXIT
    ];
    let license = b"GPL\0";
    let mut log = [0u8; 4096];

    // bpf_attr for PROG_LOAD (zeroed buffer; fields at the kernel offsets).
    let mut attr = [0u8; 128];
    attr[0..4].copy_from_slice(&BPF_PROG_TYPE_CGROUP_DEVICE.to_ne_bytes());
    attr[4..8].copy_from_slice(&(insns.len() as u32).to_ne_bytes());
    attr[8..16].copy_from_slice(&(insns.as_ptr() as u64).to_ne_bytes());
    attr[16..24].copy_from_slice(&(license.as_ptr() as u64).to_ne_bytes());
    attr[24..28].copy_from_slice(&1u32.to_ne_bytes()); // log_level
    attr[28..32].copy_from_slice(&(log.len() as u32).to_ne_bytes());
    attr[32..40].copy_from_slice(&(log.as_mut_ptr() as u64).to_ne_bytes());

    // SAFETY: bpf(PROG_LOAD) call with a valid, zeroed bpf_attr.
    let prog_fd = unsafe { libc::syscall(libc::SYS_bpf, BPF_PROG_LOAD, attr.as_ptr(), attr.len()) };
    if prog_fd < 0 {
        return false;
    }

    let cg = match std::ffi::CString::new(cgroup) {
        Ok(c) => c,
        Err(_) => return false,
    };
    // SAFETY: opens the cgroup directory as an fd for the attach.
    let cg_fd = unsafe { libc::open(cg.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    if cg_fd < 0 {
        // SAFETY: `prog_fd` came from the successful `BPF_PROG_LOAD` above and is closed once
        // on this early return.
        unsafe { libc::close(prog_fd as i32) };
        return false;
    }

    let mut at = [0u8; 128];
    at[0..4].copy_from_slice(&(cg_fd as u32).to_ne_bytes()); // target_fd (cgroup)
    at[4..8].copy_from_slice(&(prog_fd as u32).to_ne_bytes()); // attach_bpf_fd
    at[8..12].copy_from_slice(&BPF_CGROUP_DEVICE.to_ne_bytes()); // attach_type
                                                                 // SAFETY: bpf(PROG_ATTACH) attaches the program to the cgroup.
    let r = unsafe { libc::syscall(libc::SYS_bpf, BPF_PROG_ATTACH, at.as_ptr(), at.len()) };
    // SAFETY: both fds were opened above in this function and are closed exactly once; the
    // kernel keeps its own reference to the attached program.
    unsafe {
        libc::close(prog_fd as i32);
        libc::close(cg_fd);
    }
    r == 0
}

/// Converts `cpus` (e.g. "0.5", "2") into the cgroup v2 `cpu.max` syntax
/// (`<quota> <period>`); `period` = 100000 µs. Minimum 0.01 of a core.
pub fn cpu_max_for(cpus: &str) -> String {
    cpu_max_value(cpus)
}

/// The string to write into a cgroup's `cpu.max` for `cpus` cores, or `None`
/// when `cpus` is not a number of cores this engine understands.
///
/// Measured 2026-09-07, before this returned `Option`: `--cpus abc` and
/// `--cpus 500m` (the Kubernetes millicore spelling) both landed on
/// `unwrap_or(1.0)` and produced `100000 100000` — one whole CPU, rc=0, no
/// warning. For `500m` that is DOUBLE what was asked for, which is worse than
/// refusing: the operator reads the flag as honoured.
///
/// Millicores are NOT accepted here. `0.5` and `500m` would mean the same thing,
/// but this flag is `docker run --cpus`, whose value is a decimal number of
/// cores, and inventing a second spelling on the imperative side would leave the
/// two grammars to drift. A `kind: Pod` that wants millicores is a separate
/// decision, with its own place to make it.
fn try_cpu_max_value(cpus: &str) -> Option<String> {
    let c: f64 = cpus.trim().parse().ok()?;
    if !c.is_finite() || c < 0.0 {
        return None;
    }
    // `0` keeps the floor it always had (0.01 of a core). Note for whoever picks
    // this up: the record uses `cpus: "0"` to mean NO limit — `workload_view`
    // skips the row for exactly that value — and this turns it into the
    // TIGHTEST limit the engine can express. Deciding what `0` means is a
    // separate change; this one only refuses what it cannot read.
    let quota = ((c * 100_000.0).round() as i64).max(1000);
    Some(format!("{quota} 100000"))
}

/// [`try_cpu_max_value`] for the paths that already validated, falling back to
/// one core. Every caller that APPLIES a limit uses the fallible form.
fn cpu_max_value(cpus: &str) -> String {
    try_cpu_max_value(cpus).unwrap_or_else(|| "100000 100000".to_string())
}

/// Writes a limit into the cgroup; failing is an ERROR (limits are MANDATORY — a
/// container should never run without a resource ceiling).
fn write_limit(cgroup: &str, file: &str, value: &str) -> Result<()> {
    std::fs::write(format!("{cgroup}/{file}"), value).map_err(|e| Error::Syscall {
        context: "cgroup limit",
        message: limit_failure_message(cgroup, file, value, &e),
    })
}

/// The operator-facing reason a [`write_limit`] failed.
///
/// WHY A MISSING FILE REPORTS «PERMISSION DENIED». `std::fs::write` opens with
/// `O_CREAT`, and `cgroupfs` (kernfs) implements no `->create` for regular
/// files, so the VFS answers `-EACCES` before the cgroup code is ever reached.
/// The errno therefore says «permission» about a file that was never there.
///
/// Observed on an Ubuntu aarch64 VM (2026-09-18), `run --memory 128M --cpus 1`:
///
/// ```text
/// error[DX-9000] system call `cgroup limit` failed:
///     cpu.max=100000 100000: Permission denied (os error 13)
/// ```
///
/// `setup_cgroup` writes `memory.max` BEFORE `cpu.max`, and `memory.max`
/// succeeded. Same directory, same uid, one write accepted and the next
/// refused: the access was never the problem. The `cpu` controller was not
/// delegated, so the leaf had no `cpu.max` to write, and the operator spent the
/// afternoon looking for a permission fault that does not exist.
///
/// So: when the file is missing, name the controller and give the command that
/// repairs the host. When it exists, keep the errno — there it IS the answer,
/// and inventing a delegation story would hide the real one.
fn limit_failure_message(cgroup: &str, file: &str, value: &str, e: &std::io::Error) -> String {
    if std::path::Path::new(&format!("{cgroup}/{file}")).exists() {
        return format!("{file}={value}: {e}");
    }
    let ctrl = file.split('.').next().unwrap_or(file);
    let parent = std::path::Path::new(cgroup)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| cgroup.to_string());
    format!(
        "{file}={value}: the `{ctrl}` controller is not delegated to {cgroup} — there is no \
         {file} there. Enable it with: echo +{ctrl} > {parent}/cgroup.subtree_control"
    )
}

/// Creates a dedicated cgroup and applies MANDATORY memory, CPU and PID limits,
/// then moves `pid` there. Unlike Docker (which by default limits
/// nothing), Delonix refuses to run a container without resource ceilings.
/// Percentage of the host reserved for Delonix in total (the rest is host headroom).
fn host_reserve_pct() -> u64 {
    std::env::var("DELONIX_RESERVE_PCT")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|p| (10..=95).contains(p))
        .unwrap_or(85)
}

/// Total host memory (bytes), from `/proc/meminfo`.
pub fn host_mem_bytes() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|n| n.parse::<u64>().ok())
        })
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

/// Percentage of Delonix's OWN budget that ONE workload may take when it was
/// started without declared limits — the house rule that no unlimited
/// container, VM or cluster node exceeds a QUARTER of what the engine has.
///
/// A fraction of the SLICE (`host_reserve_pct()`% of the host), not of the
/// host: the slice IS the engine's budget, so four unlimited workloads fill it
/// exactly and the arithmetic composes. Clamped to `1..=100` so a typo in the
/// environment cannot silently disable the ceiling — the failure mode this
/// whole function exists to remove.
fn default_workload_pct() -> u64 {
    workload_pct_from(std::env::var("DELONIX_DEFAULT_PCT").ok().as_deref())
}

/// The rule behind [`default_workload_pct`], apart from the environment read so
/// it can be tested without `set_var`: tests run on parallel threads, and
/// mutating the environment while another thread reads it is undefined
/// behaviour in glibc, whatever a comment above the call says.
fn workload_pct_from(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.parse().ok())
        .filter(|p| (1..=100).contains(p))
        .unwrap_or(25)
}

/// Historical default CPU share, in cores. Kept as the UPPER bound of
/// `default_cpus` rather than deleted — see there for why.
const LEGACY_DEFAULT_CPUS: f64 = 1.0;

pub use delonix_compute::run_opts::ELASTIC_CPUS;

/// Floor for the derived CPU default, in cores. On a 1-vCPU node a quarter of
/// 85% is 0.21 cores, tight enough that an image's own entrypoint can time out
/// before it serves anything; below this the ceiling stops being protection and
/// becomes a fault of its own.
const MIN_DEFAULT_CPUS: f64 = 0.25;

/// The memory ceiling for a workload that declared none, in a form
/// `parse_mem_bytes` accepts.
///
/// BUG FIXED HERE: `-m` used to default to `"max"` — cgroup-v2 for NO CEILING,
/// copied from Docker — so one leaking container could take the engine's entire
/// budget, and `warn_if_unprotected_memory` merely PRINTED a warning about it.
/// The engine's own docs claimed the opposite (`write_limit`: "limits are
/// MANDATORY — a container should never run without a resource ceiling"), which
/// made this a gap between declared doctrine and behaviour, not just a default.
///
/// Returns `"max"` ONLY when the host's memory is unreadable: sizing a ceiling
/// from a number we do not have would be inventing protection rather than
/// providing it, and the caller's warning path still fires.
pub fn default_memory_max() -> String {
    let mem = host_mem_bytes();
    if mem == 0 {
        return "max".into();
    }
    let budget = mem / 100 * host_reserve_pct();
    let share_mib = budget / 100 * default_workload_pct() / (1024 * 1024);
    // 64 MiB floor: under it even a shell's page cache trips the OOM killer, so
    // a smaller ceiling would report as a workload bug instead of a bad default.
    format!("{}M", share_mib.max(64))
}

/// The CPU ceiling for a workload that declared none, in cores.
///
/// The MINIMUM of the historical `1.0` and the quarter-share, because this rule
/// must only ever TIGHTEN. On a 32-thread host a quarter-share is 6.8 cores —
/// widening the default from 1.0 to that would be a regression wearing the
/// costume of a safety feature. On a 2-vCPU node the quarter-share is 0.42 and
/// it is the historical `1.0` (half the box) that was always too loose. The
/// absolute default was never wrong in one direction; it was wrong in BOTH,
/// depending on the machine, which is what a fraction fixes.
///
/// A node whose owner prefers throughput over that rule says so with
/// `DELONIX_DEFAULT_CPUS=elastic`; then an undeclared workload gets
/// [`elastic_cpus`]. It is the owner's switch, never something this derives.
pub fn default_cpus() -> String {
    default_cpus_from(std::env::var("DELONIX_DEFAULT_CPUS").ok().as_deref())
}

/// PURE but for the host's size. Only the exact word `elastic` changes the
/// answer: a typo keeps the house rule instead of silently lifting a ceiling.
fn default_cpus_from(policy: Option<&str>) -> String {
    if policy == Some(ELASTIC_CPUS) {
        return elastic_cpus();
    }
    let budget_centicores = host_ncpu() * host_reserve_pct();
    let share = (budget_centicores * default_workload_pct() / 100) as f64 / 100.0;
    // `clamp` panics if max < min; both bounds are the constants above, so the
    // order is fixed at compile time and cannot invert at runtime.
    format!("{:.2}", share.clamp(MIN_DEFAULT_CPUS, LEGACY_DEFAULT_CPUS))
}

/// The ceiling `--cpus elastic` asks for, in cores: the engine's whole slice.
///
/// It lets a workload use every core the others leave idle. What makes it yield
/// is not this number but `cpu.weight`: when the slice is contended the kernel
/// divides it by weight, so an elastic workload falls back to its share without
/// anybody moving a ceiling, and takes the cores back when they are free. The
/// slice's own `cpu.max` keeps the host's headroom.
///
/// CPU only. A core is given back at the next scheduling decision; memory in use
/// is not, so there is no elastic `memory.max`.
///
/// The record stores the resulting NUMBER, like the derived default does, so
/// every reader of `cpus` keeps working.
pub fn elastic_cpus() -> String {
    build_cpus()
}

/// The ceiling a request of `asked` ends up with on this node: the derived
/// default when nothing was asked, the slice for `elastic`, the value verbatim
/// otherwise (validated where it is applied).
pub fn resolve_cpus(asked: Option<&str>) -> String {
    match asked {
        None => default_cpus(),
        Some(ELASTIC_CPUS) => elastic_cpus(),
        Some(v) => v.to_string(),
    }
}

/// The memory ceiling of a cluster node that declares none: the engine's whole
/// slice, as with `elastic` for the CPU. The quarter a workload gets does not fit a
/// control-plane, and the nodes together stay under the ceiling of their parent.
pub fn node_memory_max() -> String {
    match host_mem_bytes() {
        0 => "max".into(),
        mem => format!("{}M", mem / 100 * host_reserve_pct() / (1024 * 1024)),
    }
}

/// The CPU ceiling for a BUILD's work container, in cores: the engine's whole
/// slice (`DELONIX_RESERVE_PCT`% of the host), not a workload's quarter of it.
///
/// A build is not a workload. It runs one compiler at a time, for the person
/// waiting on it, and it ends. [`default_cpus`] caps an undeclared workload at
/// `min(1.0, ¼ of the slice)`. Applied to the build container, that cap gave
/// every `RUN` ONE core on a 22-thread host. Inside the container `nproc` still
/// answers 22, because the cgroup is not mounted there, so `cargo` started 22
/// jobs on one core. Measured on the `rust` template (2026-12-10): the final
/// `cargo build --release` took 126 s against 25 s for the same crate on the
/// host. Docker and Podman put no CPU limit on a build at all.
///
/// The slice keeps the host's own headroom, which is what the ceilings exist
/// for, so the build is still bounded, just not by a rule written for
/// long-running services. The build's memory ceiling is already `max` for the
/// same reason.
pub fn build_cpus() -> String {
    format!("{:.2}", (host_ncpu() * host_reserve_pct()) as f64 / 100.0)
}

pub fn host_ncpu() -> u64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1)
}

/// Aggregate disk I/O ceiling of the slice in bytes/s (`DELONIX_IO_MAX_BPS`,
/// def. **500 MB/s**). 0 disables the limit. Serves as a safety ceiling against
/// a container saturating the disk and killing the host, not as fine QoS.
fn host_io_max_bps() -> u64 {
    std::env::var("DELONIX_IO_MAX_BPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(500_000_000)
}

/// `MAJ:MIN` of the device for the slice's AGGREGATE `io.max` ceiling.
///
/// Known gap, left as it was: this probes the ROOT store's paths even in
/// rootless mode and ignores `DELONIX_ROOT`, so the aggregate ceiling can name
/// a disk the containers never write to. The per-container `--device-*` limits
/// no longer come from here — they resolve [`io_device_of`] against the
/// container's own rootfs.
fn slice_io_device() -> Option<String> {
    ["/var/lib/delonix", "/var/lib", "/"]
        .into_iter()
        .find_map(|p| io_device_of(std::path::Path::new(p)))
}

/// `MAJ:MIN` of the WHOLE disk behind `path` — the form cgroup-v2 `io.max`
/// takes — or `None` when there is no such disk to name.
///
/// `io.max` caps I/O to ONE named block device. A line naming any other disk is
/// accepted by the kernel and caps nothing the container does: measured
/// 2026-09-27 as root, a store on `nvme1n1p1` got `io.max 259:2 wbps=5242880`
/// (`nvme0n1`, the disk of `/var/lib/delonix`) and `dd` wrote at 1.9 GB/s under
/// `--device-write-bps 5mb`, exit 0. So the device is resolved from the path the
/// writes actually land on, and a path with no nameable disk answers `None` —
/// which callers must treat as «this limit cannot exist», never as «skip it».
///
/// `None` when the filesystem reports an anonymous device (major 0: btrfs,
/// overlayfs, tmpfs — none of them is one disk `io.max` can name), when `path`
/// cannot be stat'ed, or when it sits on a partition whose parent disk cannot be
/// read from sysfs (`io.max` on a partition fails with ENODEV).
pub fn io_device_of(path: &std::path::Path) -> Option<String> {
    let st = nix::sys::stat::stat(path).ok()?;
    let (maj, min) = (libc::major(st.st_dev), libc::minor(st.st_dev));
    let sysfs = format!("/sys/dev/block/{maj}:{min}");
    whole_disk_device(
        maj,
        min,
        std::path::Path::new(&format!("{sysfs}/partition")).exists(),
        || std::fs::read_to_string(format!("{sysfs}/../dev")).ok(),
    )
}

/// The decision inside [`io_device_of`], without `stat` or sysfs.
fn whole_disk_device(
    maj: libc::c_uint,
    min: libc::c_uint,
    is_partition: bool,
    parent_dev: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if maj == 0 {
        return None;
    }
    if is_partition {
        // The partition's own `MAJ:MIN` is not a fallback: the kernel refuses
        // it with ENODEV, and that refusal was being discarded.
        return parent_dev()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
    }
    Some(format!("{maj}:{min}"))
}

/// Host 1-minute load average (`/proc/loadavg`).
fn host_load1() -> Option<f64> {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|f| f.parse().ok()))
}

/// Converts `64M`/`64Mi`/`1G`/`512K`/bytes into bytes, or `None` when `s` is not
/// a size this engine understands.
///
/// **Accepts both spellings on purpose.** `M` is what the kernel's own
/// `memparse` takes (and what `docker -m` uses); `Mi` is what Kubernetes writes
/// and what a `kind: Pod` manifest invites. Every multiplier here is 1024-based,
/// so the two mean exactly the same thing — accepting one and dropping the other
/// was a trap, not a distinction.
///
/// **Returns `Option` on purpose too.** The previous version returned `u64` and
/// mapped garbage to `u64::MAX`, on the reasoning that admission control would
/// refuse it. Measured 2026-09-07: `admission_check` has no caller on the
/// container path, so nothing refused anything — and the value was never the
/// problem anyway, because the write path handed the operator's raw string to
/// the kernel. A parser that cannot say "I don't know" forces its callers to
/// guess, which is how `--cpus abc` became one whole CPU. The sibling
/// `delonix_volume::parse_size_bytes` has returned `Option` all along.
pub fn try_mem_bytes(s: &str) -> Option<u64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    // Two-character IEC suffixes first: `mi` also ends in `i`, so testing the
    // single-character forms first would strip the `i` and leave `64m`.
    let (digits, mult) = if let Some(d) = lower.strip_suffix("ki") {
        (d, 1024u64)
    } else if let Some(d) = lower.strip_suffix("mi") {
        (d, 1024 * 1024)
    } else if let Some(d) = lower.strip_suffix("gi") {
        (d, 1024 * 1024 * 1024)
    } else if let Some(d) = lower.strip_suffix("ti") {
        (d, 1024u64 * 1024 * 1024 * 1024)
    } else if let Some(d) = lower.strip_suffix('k') {
        (d, 1024)
    } else if let Some(d) = lower.strip_suffix('m') {
        (d, 1024 * 1024)
    } else if let Some(d) = lower.strip_suffix('g') {
        (d, 1024 * 1024 * 1024)
    } else if let Some(d) = lower.strip_suffix('t') {
        (d, 1024u64 * 1024 * 1024 * 1024)
    } else {
        (lower.as_str(), 1)
    };
    // Overflow REFUSES rather than saturating: `99999999999t` is not a ceiling
    // anybody meant, and `u64::MAX` in `memory.max` is indistinguishable from no
    // ceiling at all. Same call the volume store already makes.
    // No inner `trim()`: `64 M` is a typo, and reading it is guessing. The
    // kernel's own parser refuses it too.
    digits.parse::<u64>().ok()?.checked_mul(mult)
}

/// The exact string to write into a cgroup's `memory.max`, or `None` when `s` is
/// not a size this engine understands. `max` (no ceiling) passes through — it is
/// what [`default_memory_max`] returns on a host whose total is unreadable.
///
/// **Normalising to plain bytes is the whole point.** The kernel's parser takes
/// `64M` but not `64Mi`, and the rootless-delegated path used to hand it the
/// operator's string verbatim with the error discarded (`let _ = fs::write`):
/// an unaccepted spelling failed the write and the container ran with NO
/// ceiling while the record, `inspect` and `describe` all said it had one.
/// Writing a decimal takes the kernel's parser out of the question entirely.
pub fn mem_limit_write_value(s: &str) -> Option<String> {
    let t = s.trim();
    if t.eq_ignore_ascii_case("max") {
        return Some("max".to_string());
    }
    try_mem_bytes(t).map(|b| b.to_string())
}

/// Converts `64M`/`64Mi`/`1G`/bytes into bytes, saturating to `u64::MAX` on
/// anything it cannot read.
///
/// Kept ONLY for display and for comparisons where "unreadable" must not read as
/// "zero". Anything that APPLIES a limit uses [`try_mem_bytes`] and refuses.
pub fn mem_bytes(s: &str) -> u64 {
    try_mem_bytes(s).unwrap_or(u64::MAX)
}

fn parse_mem_bytes(s: &str) -> u64 {
    mem_bytes(s)
}

/// Will the cgroup limits (cpu/memory/pids) actually apply to a
/// new container on this host/session?
///
/// Mirrors EXACTLY the condition `spawn` tests — `mkdir` under the
/// `delonix.slice` — without starting any container: if we can create a
/// cgroup there (and clean it up right away), there is delegation; if not, it is
/// rootless-without-delegation and the limits will be best-effort.
///
/// Exists so the caller can warn ONCE BEFORE starting N nodes (e.g.
/// `cluster create`), instead of letting each node re-exec repeat the same warning.
pub fn cgroup_limits_apply() -> bool {
    if is_rootless() {
        // **Uncover the cgroup2 first, as `setup_cgroup` does.** The 2nd pass of
        // `--net <custom>`/`--pod` runs under `ip netns exec`, whose fresh sysfs
        // leaves `/sys/fs/cgroup` EMPTY. Asked from there, this probe answered «no
        // delegation» on a session that has it, and the `-m`/`--cpus` preflight
        // refused the container (exit 69) — while the very same request, run with
        // the escape hatch, got `memory.max`/`cpu.max` applied by `spawn`, which
        // uncovers before it looks. Measured 2026-09-30: every container with a
        // limit on a custom network was refused, the `odoo` template's stack among
        // them. No-op wherever the cgroup2 is already visible.
        reveal_cgroup2_if_masked();
        // BUG FIXED HERE: this only ever tested `delonix.slice`, the ROOT-mode
        // base. In rootless — the normal mode — `setup_cgroup_delegated` uses the
        // CURRENT cgroup instead, so the probe was answering about a path the
        // engine would never touch (`/sys/fs/cgroup/delonix.slice` does not even
        // exist on a rootless host). Same static-vs-dynamic base mistake that
        // `update_limits` made with `container.cgroup()` instead of
        // `live_cgroup()`.
        return current_cgroup_v2()
            .is_some_and(|cur| delegated_base_usable(std::path::Path::new(&cur)));
    }
    // ROOT: two questions, as the rootless leg above has always asked.
    //
    // BUG FIXED HERE: this asked only the FIRST — «can I create a cgroup under
    // the slice?» — and answered «there is delegation» for a slice that
    // delegates nothing. Creating the leaf is necessary and NOT sufficient: the
    // leaf has `memory.max`/`cpu.max`/`pids.max` only when the slice hands the
    // controller down, and `setup_cgroup` treats all three writes as hard
    // errors. Callers use this to warn ONCE before starting N nodes, so a wrong
    // «yes» here is not one failure — it is N identical ones, later, each one
    // reporting a permission fault that does not exist.
    //
    // `ensure_delonix_slice()` runs BETWEEN the two questions. That is not a
    // side effect smuggled into a probe: `root_slice_writable` below already
    // creates the slice on purpose, `admission_check` already opens with this
    // same call, and the function is idempotent. Asking before it ran would
    // report «no delegation» on every fresh node — the exact false negative
    // `root_slice_writable` documents below.
    if !root_slice_writable(std::path::Path::new(delonix_compute::DELONIX_SLICE)) {
        return false;
    }
    ensure_delonix_slice();
    slice_missing_controllers(delonix_compute::DELONIX_SLICE).is_empty()
}

/// Root mode: can the engine create a container cgroup under `slice`?
///
/// **Creates the slice when it is missing**, exactly as the first container's
/// `setup_cgroup` would. The probe used to be a plain `create_dir` of
/// `<slice>/.delonix-probe-<pid>`, which fails with `ENOENT` on a node where no
/// container has run yet — the slice is born with the first one. So a FRESH
/// root node, with every controller delegated, was judged «no delegation», and
/// every `-m`/`--cpus`/`--cpu-weight` refused. Measured on a real kubeadm node
/// (2026-09-15, k8s 1.36.4): 477 `StartContainer` failures for the static pods
/// (they carry CPU requests, which the CRI now passes as `--cpu-weight`), and a
/// deadlock — the slice never appeared because nothing could start. It cleared
/// the instant one unlimited container created the slice by hand.
fn root_slice_writable(slice: &std::path::Path) -> bool {
    let probe = slice.join(format!(".delonix-probe-{}", std::process::id()));
    match std::fs::create_dir_all(&probe) {
        Ok(()) => {
            let _ = std::fs::remove_dir(&probe);
            true
        }
        // Already existing (race) counts as "I can write there".
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_dir(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Can `base` serve as a DELEGATED cgroup base — i.e. can the engine create a
/// leaf under it and actually put limits on that leaf?
///
/// Two questions, and it took measuring all three candidates to find which pair
/// discriminates:
///
///   * **creating a child** — necessary, but NOT sufficient: an undelegated
///     session scope allows it too;
///   * **`cgroup.subtree_control` writable by us** — this is the one that
///     separates a real `Delegate=yes` scope (systemd chowns these files to the
///     user) from a plain SSH `session-N.scope`, whose files stay `root:root`.
///     Measured on this host: the delegated scope's file is `walter:walter`, the
///     live `session-2.scope`'s is `root` — exactly the case where all five
///     limits were found to be silently inert.
///
/// Deliberately does NOT try to actually enable `+memory`, even though that is
/// the ultimate proof: the kernel's no-internal-processes rule refuses that write
/// while our own process still sits in the cgroup, so it reports a FALSE negative
/// for a base that is genuinely delegated. The engine gets around that by moving
/// itself into a `dlx-mgr` child first (`try_delegated_base`'s `move_self`), which
/// is far too invasive for a read-only diagnostic to do.
fn delegated_base_usable(base: &std::path::Path) -> bool {
    let probe = base.join(format!(".delonix-probe-{}", std::process::id()));
    let created = match std::fs::create_dir(&probe) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => true,
        Err(_) => false,
    };
    let _ = std::fs::remove_dir(&probe);
    created
        && std::fs::OpenOptions::new()
            .write(true)
            .open(base.join("cgroup.subtree_control"))
            .is_ok()
}

/// Ensures the `delonix.slice` with AGGREGATE limits (a fraction of the host) and the
/// controllers active for children. It is what prevents the SUM of all
/// containers from killing the host: the slice has total `memory.max`/`cpu.max`/`pids.max`,
/// and the kernel OOM-kills INSIDE the slice (a container), never the host. Idempotent.
/// Where the aggregate ceiling lives on THIS host, given whether we are
/// rootless and what the current cgroup is.
///
/// Pure so the decision can be tested on a machine that is neither.
///
/// `DELONIX_SLICE` is `/sys/fs/cgroup/delonix.slice`, a ROOT path — and rootless
/// is the default mode of this engine, so until now the aggregate budget simply
/// did not exist where most installations run. Two consequences, both measured:
/// one workload with no `--memory` could take the whole host, and the thermal
/// governor lowered `cpu.max` on a cgroup that was not there.
///
/// In rootless the answer already existed and was being ignored: the delegated
/// base the engine creates leaves under (`<user@uid.service>/dlx-containers`) IS
/// the common parent of every workload. Putting the ceiling on it needs no new
/// privilege and no new path — it is the same directory the leaves already live
/// in.
fn slice_path_from(rootless: bool, current_cgroup: Option<&str>) -> Option<String> {
    if !rootless {
        return Some(delonix_compute::DELONIX_SLICE.to_string());
    }
    user_service_base(current_cgroup?)
}

/// The aggregate ceiling's cgroup on this host, or `None` when there is no
/// delegation boundary to hang it on (an SSH session scope, say).
pub fn slice_path() -> Option<String> {
    slice_path_from(is_rootless(), current_cgroup_v2().as_deref())
}

pub fn ensure_delonix_slice() {
    let Some(slice) = slice_path() else {
        return; // no delegation boundary → nothing to hang a ceiling on
    };
    let slice = slice.as_str();
    if std::fs::create_dir_all(slice).is_err() {
        return; // no permission → best-effort
    }
    let pct = host_reserve_pct();
    let mem = host_mem_bytes();
    if mem > 0 {
        let _ = std::fs::write(format!("{slice}/memory.max"), (mem / 100 * pct).to_string());
        let _ = std::fs::write(format!("{slice}/memory.swap.max"), "0");
    }
    let ncpu = host_ncpu();
    let quota = ncpu * 100_000 / 100 * pct; // pct% of `ncpu` cores
    let _ = std::fs::write(format!("{slice}/cpu.max"), format!("{quota} 100000"));
    let _ = std::fs::write(format!("{slice}/pids.max"), (ncpu * 4096).to_string());
    // Aggregate DISK I/O ceiling: without this, a single container writing at
    // full tilt saturates the disk and kills the host (journald/store/swap) even with CPU and
    // memory limited. `io.max` (cgroup-v2) limits rbps/wbps on the device that
    // backs the store. Best-effort: may be above the device's real limit —
    // serves as a safety ceiling, not fine QoS. Tunable via env.
    if let Some(dev) = slice_io_device() {
        let cap_bps = host_io_max_bps();
        if cap_bps > 0 {
            let _ = std::fs::write(
                format!("{slice}/io.max"),
                format!("{dev} rbps={cap_bps} wbps={cap_bps}"),
            );
        }
    }
    enable_slice_controllers(slice);
}

/// The controllers `setup_cgroup` needs before it writes its MANDATORY
/// ceilings. The leaf has `memory.max`, `cpu.max` and `pids.max` only when the
/// slice hands the matching controller down.
///
/// Three, and not five. `cpuset` and `io` stay out on purpose: a leaf writes
/// `cpuset.cpus`/`cpu.weight`/`io.weight` only when the operator asked for
/// them, and `io.max` is an AGGREGATE ceiling on the slice itself, never a leaf
/// limit. A pre-flight that demanded those two would answer «no delegation» on
/// hosts where every container this engine actually starts would have run.
const LEAF_CONTROLLERS: [&str; 3] = ["memory", "cpu", "pids"];

/// Which of [`LEAF_CONTROLLERS`] `slice` does NOT hand down to its children.
///
/// Reads `cgroup.subtree_control`, and NOT `cgroup.controllers`. The difference
/// between those two files IS this bug: `controllers` is what the slice COULD
/// enable, `subtree_control` is what the children really receive, and
/// `setup_cgroup` fails on exactly the gap. A probe that read `controllers`
/// would answer «all delegated» on the very host this function exists to catch.
///
/// A file that is absent or unreadable yields every controller as missing. A
/// slice that is not there delegates nothing, and «no» is the honest answer.
fn slice_missing_controllers(slice: &str) -> Vec<&'static str> {
    let enabled =
        std::fs::read_to_string(format!("{slice}/cgroup.subtree_control")).unwrap_or_default();
    let present = controllers_to_enable(&enabled, &LEAF_CONTROLLERS);
    LEAF_CONTROLLERS
        .into_iter()
        .filter(|want| !present.iter().any(|have| have.as_str() == *want))
        .collect()
}

/// Hands the controllers down to the slice's children, and repairs the level
/// ABOVE when the slice never received one.
///
/// BUG FIXED HERE: every write here was `let _ =`. A slice that could not hand
/// `cpu` down therefore said nothing; `setup_cgroup` went on to write `cpu.max`
/// on a leaf that had no such file, and the operator read «Permission denied».
/// [`limit_failure_message`] carries the full chain and the measurement.
///
/// **This can write to the PARENT's `cgroup.subtree_control`, which in root
/// mode is `/sys/fs/cgroup` itself — a host-wide change.** Deliberate, and
/// bounded three ways:
///
///   * it runs ONLY after the slice's own write failed, which means the
///     controller was never delegated to us in the first place;
///   * it asks only for what the parent's `cgroup.controllers` really offers —
///     `+<name>` for a controller this kernel does not have returns `EINVAL`
///     and teaches nothing;
///   * it ENABLES a controller for the parent's children. It sets no limit,
///     moves no process, and takes nothing away from anything already running.
///
/// The engine already owns this level: `ensure_delonix_slice` puts an 85%
/// `memory.max` on a top-level slice, which is the larger claim by far.
///
/// cgroup-v2 exempts the root cgroup from the no-internal-processes rule, so
/// the write is legal there even with the host's own processes sitting in it.
/// Rootless solves the same problem the other way, by moving itself into a
/// `dlx-mgr` child first (`try_delegated_base`); a slice at `/sys/fs/cgroup`
/// never needs that. In rootless this parent write simply fails and costs
/// nothing: above the delegation boundary the files stay `root:root`.
fn enable_slice_controllers(slice: &str) {
    let enable = |dir: &str, ctrl: &str| {
        std::fs::write(format!("{dir}/cgroup.subtree_control"), format!("+{ctrl}")).is_ok()
    };
    let parent = std::path::Path::new(slice)
        .parent()
        .map(|p| p.to_string_lossy().into_owned());
    // ONE by one, as `setup_kube_cgroup` does: a controller the host does not
    // have must not stop the others from being enabled.
    // `cpuset` too: without it the leaf has no `cpuset.cpus`, `--cpuset` was
    // silently a no-op as root, and `leaf_controllers` now makes `container run`
    // refuse the flag instead — so the slice has to hand it down for root to
    // honour a flag it always claimed to.
    for ctrl in ["memory", "cpu", "pids", "io", "cpuset", "hugetlb"] {
        if enable(slice, ctrl) {
            continue;
        }
        let Some(parent) = parent.as_deref() else {
            continue; // `/sys/fs/cgroup` itself has no parent to ask
        };
        let offered =
            std::fs::read_to_string(format!("{parent}/cgroup.controllers")).unwrap_or_default();
        if controllers_to_enable(&offered, &[ctrl]).is_empty() {
            continue; // this kernel does not offer it at this level at all
        }
        if enable(parent, ctrl) {
            let _ = enable(slice, ctrl); // now that we have it, hand it down
        }
    }
}

/// ADMISSION control (robustness, #1/#4): gracefully refuses a new
/// container when Delonix's aggregate budget is exhausted or the host is
/// under excessive load — instead of letting the host drown. (The slice is already the
/// hard ceiling; this is the soft, informative refusal.)
pub fn admission_check(memory_max: &str) -> Result<()> {
    ensure_delonix_slice();
    // No boundary at all (an SSH session scope) means no budget to check —
    // which is different from "rootless", the case this used to give up on.
    let Some(slice) = slice_path() else {
        return Ok(());
    };
    let read = |f: &str| -> Option<u64> {
        std::fs::read_to_string(format!("{slice}/{f}"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
    };
    if let (Some(cap), Some(cur)) = (read("memory.max"), read("memory.current")) {
        let want = parse_mem_bytes(memory_max);
        if cur.saturating_add(want) > cap {
            return Err(Error::Syscall {
                context: "admission",
                message: format!(
                    "host protection: Delonix memory budget exhausted \
                     ({} MiB used of {} MiB; this container requests {}). \
                     Stop containers or raise DELONIX_RESERVE_PCT.",
                    cur / 1048576,
                    cap / 1048576,
                    memory_max
                ),
            });
        }
    }
    if let Some(load1) = host_load1() {
        let limit = host_ncpu() as f64 * 4.0;
        if load1 > limit {
            return Err(Error::Syscall {
                context: "admission",
                message: format!(
                    "host protection: load average too high ({load1:.1} > {limit:.0}) — try again later"
                ),
            });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Resource accounting — what this host CAN enforce, and what it is doing now
// ---------------------------------------------------------------------------
//
// The engine already writes `cpu.max`, `cpu.weight`, `cpuset.cpus`, `io.weight`,
// `io.max`, `memory.max`, `memory.swap.max` and `pids.max`. Whether any of them
// LANDS depends on which controllers this host delegated, and that answer was
// not reachable from the CLI: `system info` printed `cgroup2 delegated: yes`
// without saying WHICH, so `--cpuset-cpus` on a host with only `cpu memory pids`
// was accepted, ignored, and reported as fine. These functions exist so a
// command can name the ignored flags instead.

/// One `/proc/pressure/<res>` (PSI) reading, in PERCENT of time stalled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Psi {
    pub avg10: f64,
    pub avg60: f64,
    pub avg300: f64,
}

/// Parses the `some` line of a PSI file. `some` (any task stalled) rather than
/// `full` (EVERY task stalled): `full` is always 0 for cpu, and on a workstation
/// the interesting signal is contention, not total starvation.
pub fn parse_psi_some(text: &str) -> Option<Psi> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    let field = |k: &str| -> Option<f64> {
        line.split_whitespace()
            .find_map(|f| f.strip_prefix(k))?
            .parse()
            .ok()
    };
    Some(Psi {
        avg10: field("avg10=")?,
        avg60: field("avg60=")?,
        avg300: field("avg300=")?,
    })
}

/// Reads `/proc/pressure/<resource>` (`cpu`, `memory`, `io`). `None` when the
/// kernel was built without `CONFIG_PSI` — not an error, just no signal.
pub fn psi(resource: &str) -> Option<Psi> {
    parse_psi_some(&std::fs::read_to_string(format!("/proc/pressure/{resource}")).ok()?)
}

/// Splits a `cgroup.controllers`/`cgroup.subtree_control` file into names.
pub fn parse_controller_list(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

/// The cgroup directory the engine will put container leaves under, and the
/// controllers that will be available there.
///
/// Reading the CURRENT cgroup would be wrong, and visibly so on any desktop
/// session: measured here, the current cgroup (an `app-*.scope`) offers
/// `memory pids` while the delegation boundary two levels up
/// (`user@1000.service`) offers `cpu memory pids`. The engine escapes to that
/// boundary before creating anything (`user_service_base`), so the honest
/// answer comes from there — reporting the scope's view would invent a missing
/// `cpu` that the engine never actually hits.
///
/// The base itself may not exist yet (nothing has run), so the controllers come
/// from the boundary's `subtree_control` in that case: that is precisely the set
/// the base WILL inherit.
pub fn enforceable_controllers() -> (Option<String>, Vec<String>) {
    let base = if is_rootless() {
        current_cgroup_v2().and_then(|cur| user_service_base(&cur))
    } else {
        Some(delonix_compute::DELONIX_SLICE.to_string())
    };
    let Some(base) = base else {
        return (None, Vec::new());
    };
    let list = inherited_controllers(&base);
    (Some(base), list)
}

/// The controllers a leaf created under `base` would receive: the base's own
/// `cgroup.controllers`, or — when the base does not exist yet — what its parent
/// hands down in `cgroup.subtree_control`, which is precisely the set it WILL
/// inherit. Unreadable answers «none».
fn inherited_controllers(base: &str) -> Vec<String> {
    let read = |p: String| std::fs::read_to_string(p).ok();
    read(format!("{base}/cgroup.controllers"))
        .or_else(|| {
            // Not created yet — ask the parent what it hands down.
            let parent = std::path::Path::new(base)
                .parent()?
                .to_string_lossy()
                .into_owned();
            read(format!("{parent}/cgroup.subtree_control"))
        })
        .map(|t| parse_controller_list(&t))
        .unwrap_or_default()
}

/// The cgroup controllers a container leaf created NOW would really have, so a
/// caller can refuse a limit whose controller is missing BEFORE anything starts.
///
/// [`cgroup_limits_apply`] answers «is there delegation at all?», which is what
/// `memory`/`cpu`/`pids` need. It says nothing about `cpuset`/`io`, and that gap
/// is where `--device-write-bps 5mb` measured 1.6 GB/s with rc=0 (2026-09-27,
/// `user@1000.service` delegating `cpu memory pids`). This asks the question per
/// controller.
///
/// Rootless: the UNION of the two bases `setup_cgroup_delegated` tries — the
/// current cgroup when it is delegable, and `<user@uid.service>/dlx-containers`.
/// A union and not the first candidate alone because which one wins is decided
/// at spawn time by the no-internal-processes rule, which a probe cannot
/// replay; a desktop `app-*.scope` offers `memory pids` while the base the engine
/// escapes to offers more. Reading one of them would refuse limits the other
/// honours. The rare case where the winning base lacks a controller the loser
/// had is what [`warn_unapplied_limits`] still reports after the fact.
///
/// Root: what `delonix.slice` hands down after [`ensure_delonix_slice`] — the
/// same call [`cgroup_limits_apply`] and `admission_check` already make.
pub fn leaf_controllers() -> Vec<String> {
    if !is_rootless() {
        ensure_delonix_slice();
        return std::fs::read_to_string(format!(
            "{}/cgroup.subtree_control",
            delonix_compute::DELONIX_SLICE
        ))
        .map(|t| parse_controller_list(&t))
        .unwrap_or_default();
    }
    // Same blind spot as `cgroup_limits_apply`: under `ip netns exec` the
    // cgroup2 is covered, and every controller would read as absent.
    reveal_cgroup2_if_masked();
    let Some(cur) = current_cgroup_v2() else {
        return Vec::new();
    };
    let mut have = Vec::new();
    if delegated_base_usable(std::path::Path::new(&cur)) {
        have.extend(inherited_controllers(&cur));
    }
    if let Some(base) = user_service_base(&cur) {
        have.extend(inherited_controllers(&base));
    }
    have.sort();
    have.dedup();
    have
}

/// The cgroup of `uid`'s systemd user manager — the delegation boundary a
/// rootless engine run by that user escapes to (see `user_service_base`).
pub fn user_manager_cgroup(uid: u32) -> String {
    format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service")
}

/// [`leaf_controllers`] asked on behalf of ANOTHER user: what a container leaf
/// under `uid`'s `<user@uid.service>/dlx-containers` would get.
///
/// Exists for `sudo delonix system setup`, where the process is root and
/// [`leaf_controllers`] answers about `delonix.slice` — a base the user who
/// typed `sudo` never runs containers in. Only the escape base is read: the
/// other candidate (a delegated current cgroup) depends on how that user starts
/// the engine, which a root process cannot see. Empty when the manager is not
/// running (no session, no linger).
pub fn user_leaf_controllers(uid: u32) -> Vec<String> {
    inherited_controllers(&format!("{}/dlx-containers", user_manager_cgroup(uid)))
}

/// Below this share of stalled time, ranking the resources is reading noise.
pub const PRESSURE_FLOOR_PCT: f64 = 5.0;

/// Which resource is the bottleneck RIGHT NOW, or `None` when nothing is under
/// meaningful pressure.
///
/// Pure so the rule can be tested without stalling a real machine. The floor
/// matters more than the ranking: on an idle host the three numbers are all
/// near zero and whichever wins by 0.01 is meaningless — naming it "the
/// bottleneck" would be a lie with a number next to it.
pub fn bottleneck<'a>(readings: &[(&'a str, Option<Psi>)]) -> Option<&'a str> {
    readings
        .iter()
        .filter_map(|(r, p)| p.map(|p| (*r, p.avg10)))
        .filter(|(_, v)| *v >= PRESSURE_FLOOR_PCT)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(r, _)| r)
}

/// The user-facing flags each cgroup controller makes real. Without the
/// controller they are parsed, accepted, and silently ignored.
pub fn flags_of_controller(controller: &str) -> &'static [&'static str] {
    // Every name here MUST exist on `container run`. `--cpuset-mems` and
    // `--io-max` remain Docker's spellings this engine does NOT ship (it has
    // `--cpuset` and the `--device-*-bps/iops` family instead). `--pids-limit`,
    // `--memory-reservation` and `--memory-swap` DID land (CLI-parity review),
    // so they appear here now. `named_flags_all_exist` walks the clap tree and
    // refuses any name that is not really there.
    match controller {
        "cpu" => &["--cpus", "--cpu-weight"],
        "cpuset" => &["--cpuset"],
        "io" => &[
            "--io-weight",
            "--device-read-bps",
            "--device-write-bps",
            "--device-read-iops",
            "--device-write-iops",
        ],
        "memory" => &["--memory", "--memory-reservation", "--memory-swap"],
        "pids" => &["--pids-limit"],
        _ => &[],
    }
}

/// The controllers this engine has flags for, in the order a report should show
/// them: the ones people set most often first.
pub const RESOURCE_CONTROLLERS: &[&str] = &["cpu", "memory", "pids", "cpuset", "io"];

/// Maximum temperature (°C) among the host's thermal sensors (CPU and the like).
/// Basis of the thermal governor (#2): when Delonix heats up the machine, we lower
/// the slice's CPU ceiling to reduce the heat source.
pub fn max_cpu_temp_c() -> Option<u64> {
    let mut max: Option<u64> = None;
    if let Ok(rd) = std::fs::read_dir("/sys/class/thermal") {
        for e in rd.flatten() {
            if let Ok(s) = std::fs::read_to_string(e.path().join("temp")) {
                if let Ok(milli) = s.trim().parse::<i64>() {
                    if milli > 0 {
                        let c = (milli / 1000) as u64;
                        max = Some(max.map_or(c, |m| m.max(c)));
                    }
                }
            }
        }
    }
    max
}

/// The TOTAL CPU quota of delonix.slice (100% of the budget), in µs/period.
pub fn slice_full_cpu_quota() -> u64 {
    host_ncpu() * 100_000 / 100 * host_reserve_pct()
}

/// Sets the slice's `cpu.max` to `pct`% of the total budget — the thermal
/// governor lowers it to cool down and restores it when the temperature drops.
pub fn set_slice_cpu_pct(pct: u64) {
    ensure_delonix_slice();
    // Safety floor: never write quota 0 (`cpu.max "0 100000"` would freeze
    // ALL of the slice's containers). Guarantees at least ~1% of a core.
    let quota = (slice_full_cpu_quota() * pct.min(100) / 100).max(1_000);
    if let Some(slice) = slice_path() {
        let _ = std::fs::write(format!("{slice}/cpu.max"), format!("{quota} 100000"));
    }
}

/// Best-effort: tries to set the controllable fans to max (if writable
/// `pwmN` exist). On many laptops the PWM is managed by firmware and is not
/// writable — so the real cooling is the slice *throttle*.
pub fn boost_fans() -> bool {
    let mut bumped = false;
    if let Ok(rd) = std::fs::read_dir("/sys/class/hwmon") {
        for e in rd.flatten() {
            for n in 1..=5 {
                let pwm = e.path().join(format!("pwm{n}"));
                if pwm.exists() {
                    let _ = std::fs::write(e.path().join(format!("pwm{n}_enable")), "1");
                    if std::fs::write(&pwm, "255").is_ok() {
                        bumped = true;
                    }
                }
            }
        }
    }
    bumped
}

/// State of Delonix's aggregate budget (for `system info`).
pub fn slice_budget() -> (u64, u64, u64, f64, u64) {
    ensure_delonix_slice();
    let slice = slice_path().unwrap_or_default();
    let read = |f: &str| -> u64 {
        std::fs::read_to_string(format!("{slice}/{f}"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    };
    (
        read("memory.max"),
        read("memory.current"),
        read("pids.current"),
        host_load1().unwrap_or(0.0),
        host_ncpu(),
    )
}

/// Whole-slice CPU usage, RAW `cpu.stat` `usage_usec` counter (microseconds)
/// — same caveats as `slice_budget`'s memory reading (a root-mode static
/// path; see this repo's cgroup-delegation notes for where that can
/// undercount in rootless). Not a percentage — the caller keeps the
/// previous sample and divides the delta by elapsed wall time, same as
/// [`ContainerUsage::cpu_usage_usec`].
pub fn slice_cpu_usage_usec() -> Option<u64> {
    ensure_delonix_slice();
    let slice = slice_path()?;
    std::fs::read_to_string(format!("{slice}/cpu.stat"))
        .ok()
        .and_then(|s| parse_cpu_stat_usage_usec(&s))
}

/// Current cgroup v2 of the process (from `/proc/self/cgroup`, the `0::` line).
pub fn current_cgroup_v2() -> Option<String> {
    let s = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = s.lines().find_map(|l| l.strip_prefix("0::"))?.trim();
    Some(format!("/sys/fs/cgroup{rel}"))
}

/// Uncovers the real cgroup2 when `/sys` has been COVERED by a fresh sysfs (the
/// `ip netns exec` of the rootless-with-network path does that) — without the
/// `cgroup.controllers` visible NO cgroup operation works and the
/// container stayed in the session's INHERITED cgroup (0 metrics in the Console,
/// limits not applied). Same technique as `setup_node_cgroup_ns` (Kind
/// nodes), now available to the GENERAL path: makes `/` private (the umount does not
/// propagate; the `ip netns exec` already set `/` to rslave — defense in depth) and
/// unmounts the netns's `/sys`, revealing the cgroup2 underneath. It only acts on the
/// CALLER's mount-ns; readers of `/sys/class/net` (network metrics) always create
/// their own fresh mount-ns, so they are not affected. Best-effort.
pub fn reveal_cgroup2_if_masked() {
    if std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        return; // real cgroup2 already visible
    }
    let _ = mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    );
    let _ = umount2("/sys", MntFlags::empty());
}

/// Delonix's OWN cgroup base under the systemd --user delegated tree:
/// given the current cgroup (absolute, `/sys/fs/cgroup/...`), find the ancestor
/// `user@<uid>.service` (the delegation boundary — the files belong to the
/// user and systemd already activates `cpu memory pids` in its `subtree_control`)
/// and return `<ancestor>/dlx-containers`. The session's CURRENT cgroup
/// (e.g. `app-*.scope`) is POPULATED — the no-internal-processes rule refuses
/// `subtree_control` there; this escape gives us an EMPTY, delegable base.
///
/// `pub` so `system prune` can reclaim the rootless `dlx-<id>` leaves that
/// accumulate under this base when an engine dies before cleanup — the same
/// base this function hands `setup_cgroup_delegated`, kept as one source of truth.
pub fn user_service_base(cur_abs: &str) -> Option<String> {
    let mut end = 0usize;
    for seg in cur_abs.split('/') {
        end += seg.len() + 1; // +1 for the '/'
        if seg.starts_with("user@") && seg.ends_with(".service") {
            // `end-1` = end of the segment (not counting the following '/').
            return Some(format!("{}/dlx-containers", &cur_abs[..end - 1]));
        }
    }
    // **Deliberately gives up here, and the reason is a kernel rule.**
    //
    // The scan above only finds the delegation boundary when the CALLER already
    // sits inside `user@<uid>.service`. A desktop/IDE session does (its app
    // scope is nested under it). **An SSH session does not**: systemd puts it in
    // `/user.slice/user-<uid>.slice/session-N.scope`, a SIBLING of
    // `user@<uid>.service`. So on the normal way anyone reaches a real server,
    // neither candidate works — the session scope is populated (sshd + shell) so
    // it cannot delegate, and the boundary is elsewhere.
    //
    // Deriving the boundary from the uid instead was tried, and MEASURED not to
    // work: cgroup v2 only lets an unprivileged process migrate a pid between
    // cgroups if it can write the COMMON ANCESTOR's `cgroup.procs`. Between a
    // session scope and `user@<uid>.service` that ancestor is
    // `user-<uid>.slice`, which belongs to root. Reproduced in a clean VM:
    //
    //     mkdir  user@1000.service/probe        → ok
    //     echo $$ > user@1000.service/probe/cgroup.procs → EACCES
    //
    // (The comment on the caller used to claim this move was allowed. It is not.)
    //
    // So over plain SSH a rootless engine CANNOT apply cgroup limits, and no
    // amount of code changes that. What does work — measured in the same VM, all
    // limits applied including the aggregate ceiling — is for the caller to own a
    // delegated cgroup from the start:
    //
    //     systemd-run --user --scope -p Delegate=yes -- delonix container run ...
    //
    // `setup_cgroup`'s warning says exactly that, and `warn_if_unprotected_memory`
    // repeats it for the memory case. Returning `None` here is what makes that
    // warning fire instead of silently building a cgroup nobody can enter.
    None
}

/// ROOTLESS cgroup delegation for a **privileged** container (Kind nodes, which
/// verify that the `cpu` controller is delegated). Uses the process's own DELEGATED
/// cgroup (under `user@<uid>.service`, writable) as the base, moves the
/// delonix and the container to leaves (cgroup v2 no-internal-processes rule) and
/// enables `+cpu +memory +pids` in the base's `subtree_control` — passing the
/// controllers to the container's cgroup. Best-effort: returns `false` if the base
/// is not delegated/clean (e.g. shared scope without `cpu`), the caller falling back to
/// current behavior (no regression). Requires the engine in a delegated cgroup
/// (`systemd-run --user --scope -p Delegate=yes` or a user service).
fn setup_cgroup_delegated(c: &Container, pid: i32, io_dev: Option<&str>) -> Option<String> {
    let cur = current_cgroup_v2()?;
    // Candidate 1: the CURRENT cgroup as base (works when delonix runs in a
    // `Delegate=yes` DEDICATED scope, e.g. `systemd-run --user --scope`). Moves
    // our process to a `dlx-mgr` to free the base.
    if try_delegated_base(&cur, c, pid, true, io_dev) {
        return Some(cur);
    }
    // Candidate 2 (escape): the session's cgroup is POPULATED (the
    // no-internal-processes rule refuses `subtree_control`) — use an OWN base
    // `<user@uid.service>/dlx-containers` (empty, delegable; systemd already activates
    // `cpu memory pids` in the `user@` subtree). The common-ancestor rule
    // allows moving the pid from the session scope there (user's files).
    if let Some(base) = user_service_base(&cur) {
        if std::fs::create_dir_all(&base).is_ok() {
            // The aggregate ceiling goes HERE and only here: this base is ours
            // (we just created it), unlike candidate 1 which is whatever cgroup
            // the caller happened to be in. Applied BEFORE the container enters,
            // so it holds from the first allocation — same reasoning as the
            // per-leaf limits. See `apply_aggregate_ceiling`.
            apply_aggregate_ceiling(&base);
            if try_delegated_base(&base, c, pid, false, io_dev) {
                return Some(base);
            }
        }
    }
    None
}

/// Tries to use `base` as a delegated base: moves the container to `<base>/dlx-<id>`,
/// activates the controllers in the base's `subtree_control` and applies the limits on the
/// leaf. `move_self`: move our own process to `<base>/dlx-mgr` (needed
/// when the base is the CURRENT cgroup — otherwise our processes block the
/// subtree_control; unnecessary on the escape-base, which starts empty).
fn try_delegated_base(
    base: &str,
    c: &Container,
    pid: i32,
    move_self: bool,
    io_dev: Option<&str>,
) -> bool {
    if std::fs::metadata(format!("{base}/cgroup.subtree_control")).is_err() {
        return false; // base not writable/delegated
    }
    // Optional intermediate level (`--cgroup-parent`): `<base>/<group>/dlx-<id>`.
    // An unsafe name is DROPPED, not sanitised: silently rewriting a caller's group
    // name would put its containers in a different group than the one it thinks it
    // limited — worse than having no group at all.
    let group = c
        .cgroup_parent
        .as_ref()
        .and_then(|g| delonix_compute::safe_cgroup_segment(&g.name).map(|n| n.to_string()));
    let parent = match &group {
        Some(g) => format!("{base}/{g}"),
        None => base.to_string(),
    };
    let leaf = format!("{parent}/dlx-{}", c.id);
    if std::fs::create_dir_all(&leaf).is_err() {
        return false;
    }
    // From here on every early return has to clean the leaf up — see `abandon_leaf`.
    if move_self {
        // free the base of DIRECT processes (no-internal-processes) before
        // trying the subtree_control.
        let mgr = format!("{base}/dlx-mgr");
        if std::fs::create_dir_all(&mgr).is_ok() {
            let _ = std::fs::write(
                format!("{mgr}/cgroup.procs"),
                std::process::id().to_string(),
            );
        }
    }
    // 1) Delegate the base's controllers to the children BEFORE moving the container
    //    to the leaf: the accounting (memory.current/cpu.stat) only catches allocations
    //    made WITH the controller active — moving first left the init's pages
    //    uncounted (metrics at 0 despite the right leaf). One by one; fails if
    //    the base has direct processes (shared scope) → fallback.
    let mut any = false;
    for ctrl in ["+cpuset", "+cpu", "+io", "+memory", "+pids", "+hugetlb"] {
        if std::fs::write(format!("{base}/cgroup.subtree_control"), ctrl).is_ok() {
            any = true;
        }
    }
    if !any {
        abandon_leaf(&leaf);
        return false; // no delegation (no-internal-processes or no permission)
    }
    // 1b) The GROUP level, when there is one. Its ceiling goes on BEFORE the leaf is
    //     populated, exactly like the leaf's own: a limit applied after the first
    //     allocation is a limit that was not there when it mattered.
    if let (Some(_), Some(gp)) = (&group, c.cgroup_parent.as_ref()) {
        apply_group_ceiling(&parent, gp);
        for ctrl in ["+cpuset", "+cpu", "+io", "+memory", "+pids", "+hugetlb"] {
            let _ = std::fs::write(format!("{parent}/cgroup.subtree_control"), ctrl);
        }
    }
    // 2) Limits on the leaf (controllers already active) — BEFORE the process enters,
    //    so the ceiling holds from the first allocation.
    // BUG FIXED HERE (measured 2026-09-07): this wrote the operator's RAW string
    // and discarded the error. The kernel's parser takes `64M` but not `64Mi`,
    // so `-m 64Mi` failed the write in silence and the container ran with NO
    // ceiling — while the record, `inspect` and `describe` all said 64 MiB.
    // Two halves to the fix, and both are needed: normalise to plain bytes so
    // the kernel's parser is out of the question, and use `write_limit`, whose
    // own doc-comment says failing here is an ERROR. The ROOT path (line ~4590)
    // has used `write_limit` all along; it was the rootless-delegated path — the
    // NORMAL one — that did not. Same shape as the `container.cgroup()` vs
    // `live_cgroup()` bug this file already carries a note about.
    // The value reaching here was already validated by `setup_cgroup`, which is
    // the one entry every caller passes through (CLI, CRI, manifest, docker-api).
    // Normalising again is not belt-and-braces: it is what keeps the kernel's own
    // parser out of the question, and a failed write now FAILS the delegation
    // instead of being discarded.
    let Some(mem_value) = mem_limit_write_value(&c.memory_max) else {
        return false;
    };
    if std::fs::write(format!("{leaf}/memory.max"), &mem_value).is_err() {
        abandon_leaf(&leaf);
        return false;
    }
    // Soft reclaim floor (`--memory-reservation`): best-effort, it is a hint to
    // the reclaim path, never a hard cap, so a write failure is not fatal.
    if let Some(low) = c.memory_low.as_deref().and_then(mem_limit_write_value) {
        let _ = std::fs::write(format!("{leaf}/memory.low"), low);
    }
    // BUG FIXED HERE (1/2): `memory.max` alone does NOT bound a container's
    // memory pressure on a host that has swap — the container simply swaps at
    // the limit instead of being reclaimed/killed, so the ceiling the operator
    // asked for is silently a ceiling on RESIDENT memory only. The root path
    // (`ensure_delonix_slice`) has always written `memory.swap.max = 0`; the
    // rootless-delegated leaf — the NORMAL path — never did. Measured live:
    // `memory.swap.max = max` on a container started with `-m 256M`.
    let _ = std::fs::write(
        format!("{leaf}/memory.swap.max"),
        swap_max_write_value(&c.memory_max, c.memory_swap.as_deref()),
    );
    // BUG FIXED HERE (2/2): with `memory.oom.group = 0` (the kernel default) an
    // OOM kills ONE process inside the cgroup, not the container. For a
    // container the cgroup IS the unit of failure: killing its pid 1's child
    // and leaving the rest alive produces a half-dead container that still
    // reports Running. `1` makes the kill atomic over the whole cgroup, which
    // is what runc/systemd do for exactly this reason.
    let _ = std::fs::write(format!("{leaf}/memory.oom.group"), "1");
    let _ = std::fs::write(
        format!("{leaf}/pids.max"),
        pids_max_write_value(c.pids_max.as_deref()),
    );
    let Some(cpu_value) = try_cpu_max_value(&c.cpus) else {
        return false;
    };
    if std::fs::write(format!("{leaf}/cpu.max"), &cpu_value).is_err() {
        abandon_leaf(&leaf);
        return false;
    }
    // BUG FOUND (docs/COMPARACAO-DOCKER-PODMAN.md 2b): `+cpuset`/`+io` were
    // already being activated in `subtree_control` above (the delegated base
    // grants the controller), but nothing ever WROTE `cpuset.cpus`/`cpu.weight`/
    // `io.weight` on the leaf — the one real gap left in the rootless-delegated
    // path (the normal one; Podman applies these here too). Mirrors the
    // non-delegated path's same three best-effort writes below.
    if let Some(w) = &c.cpu_weight {
        let _ = std::fs::write(format!("{leaf}/cpu.weight"), w);
    }
    if let Some(set) = &c.cpuset {
        let _ = std::fs::write(format!("{leaf}/cpuset.cpus"), set);
    }
    write_cri_only_resources(&leaf, c);
    if let Some(w) = &c.io_weight {
        let _ = std::fs::write(format!("{leaf}/io.weight"), w);
    }
    // ABSOLUTE I/O ceiling (`--device-read-bps` & friends). `io.weight` is only
    // proportional: alone on the box, one container still saturates the disk and
    // starves the host's own journald/store/swap. This is the hard cap Docker
    // and Podman both expose and this engine did not.
    //
    // Silently a no-op in the usual rootless setup, and that is a KERNEL/systemd
    // boundary rather than a gap here: measured on this host, `user@.service`
    // delegates `cpu memory pids` and NOT `io`, so no unprivileged engine —
    // Podman included — can write `io.max`. The CLI says so at parse time
    // instead of accepting a flag it cannot honour.
    write_io_max(&leaf, c, io_dev);
    warn_unapplied_limits(&leaf, c);
    // 3) Only now does the container enter the leaf.
    if std::fs::write(format!("{leaf}/cgroup.procs"), pid.to_string()).is_err() {
        // Do not leave the empty leaf behind — see `abandon_leaf`.
        abandon_leaf(&leaf);
        return false;
    }
    true
}

/// Best-effort writes for the CRI-only resource fields of ADR 0038 item 3
/// (`cpuset_mems`, `hugepage_limits`, `unified`) — no `container run` flag sets
/// any of these, so there is nobody for a CLI-side preflight to warn. The CRI
/// itself refuses the request before `StartContainer` reports success when the
/// leaf's cgroup is missing the controller
/// (`delonix_cri::refuse_unenforceable_resources`); a write failing here means
/// that probe and the kernel disagreed, not that nobody checked.
fn write_cri_only_resources(leaf: &str, c: &Container) {
    if let Some(mems) = &c.cpuset_mems {
        let _ = std::fs::write(format!("{leaf}/cpuset.mems"), mems);
    }
    for (size, limit) in &c.hugepage_limits {
        let _ = std::fs::write(
            format!("{leaf}/hugetlb.{size}.limit_in_bytes"),
            limit.to_string(),
        );
    }
    for (key, value) in &c.unified {
        let _ = std::fs::write(format!("{leaf}/{key}"), value);
    }
}

/// The four flags that set `io.max`, as the warnings name them.
const IO_MAX_FLAGS: &str =
    "--device-read-bps/--device-write-bps/--device-read-iops/--device-write-iops";

/// The `io.max` line for a container's `--device-*` limits, or why there is none.
#[derive(Debug, PartialEq, Eq)]
enum IoMaxLine {
    /// No `--device-*` flag was given.
    NotAsked,
    /// `MAJ:MIN <limits>`, ready for the cgroup's `io.max`.
    Line(String),
    /// Asked for, and no disk to name: the limit cannot exist.
    NoDevice,
}

/// The decision [`write_io_max`] acts on, pure so the `NoDevice` case is tested
/// without a cgroup2 tree or a btrfs mount.
fn io_max_line(limits: Option<&str>, dev: Option<&str>) -> IoMaxLine {
    match (limits, dev) {
        (None, _) => IoMaxLine::NotAsked,
        (Some(limits), Some(dev)) => IoMaxLine::Line(format!("{dev} {limits}")),
        (Some(_), None) => IoMaxLine::NoDevice,
    }
}

/// Writes the container's `--device-*` limits to `<dir>/io.max`, on `io_dev`
/// (from [`io_device_of`] on the container's rootfs).
///
/// `container run` refuses these flags before the spawn when no device
/// resolves (exit 69). This is the backstop for the ways past that refusal:
/// `DELONIX_ALLOW_UNENFORCED_LIMITS`, and a rootfs on a different filesystem
/// than the store the refusal probed. It used to skip the write in silence on a
/// `None` device, and `warn_unapplied_limits` — which looks for the `io.max`
/// FILE, present whenever `io` is delegated — said nothing either.
fn write_io_max(dir: &str, c: &Container, io_dev: Option<&str>) {
    match io_max_line(c.io_max.as_deref(), io_dev) {
        IoMaxLine::NotAsked => {}
        // A write that does not take (no `io` controller here) is reported by
        // `warn_unapplied_limits`, which looks for the file afterwards.
        IoMaxLine::Line(line) => {
            let _ = std::fs::write(format!("{dir}/io.max"), line);
        }
        IoMaxLine::NoDevice => warn_limit_not_in_place(
            IO_MAX_FLAGS,
            "no block device could be resolved for this container's rootfs (btrfs, overlayfs \
             and tmpfs have none that io.max can name)",
            "",
        ),
    }
}

/// Says which requested limits did NOT land, after the fact.
///
/// The three writes above are best-effort by necessity: a controller the parent
/// cgroup does not delegate simply has no file to write, and no unprivileged
/// engine — Podman included — can conjure one. Measured on this host:
/// `--device-read-bps 1mb` returned 0, said nothing, and left `io.max` not
/// merely unset but ABSENT — a bandwidth cap somebody put there to protect a
/// node, that does not exist.
///
/// The REFUSAL lives before the spawn (`container run` asks [`leaf_controllers`]
/// and exits 69 unless `DELONIX_ALLOW_UNENFORCED_LIMITS` is set). This is the
/// backstop for the two ways past it: that escape hatch, and a probe that
/// predicted a controller the winning base turned out not to have. It is checked
/// by looking for the FILE after writing, not by predicting from
/// `cgroup.controllers` — the controller can be listed and the write still not
/// take, which is the trap this repo already documented once for delegation.
///
/// It no longer suggests `systemd-run --user --scope -p Delegate=yes`: measured
/// 2026-09-27, that scope still wrote at 1.2 GB/s under `--device-write-bps
/// 5mb`, because a scope can only receive controllers `user@.service` itself
/// has. The remedy that reaches `io`/`cpuset` is the drop-in on `user@.service`.
fn warn_unapplied_limits(leaf: &str, c: &Container) {
    let mut missing: Vec<&str> = Vec::new();
    if c.cpuset.is_some() && !std::path::Path::new(&format!("{leaf}/cpuset.cpus")).exists() {
        missing.push("--cpuset");
    }
    if c.io_weight.is_some() && !std::path::Path::new(&format!("{leaf}/io.weight")).exists() {
        missing.push("--io-weight");
    }
    if c.io_max.is_some() && !std::path::Path::new(&format!("{leaf}/io.max")).exists() {
        missing.push(IO_MAX_FLAGS);
    }
    if missing.is_empty() {
        return;
    }
    warn_limit_not_in_place(
        &missing.join(", "),
        "this cgroup does not delegate the controller they need",
        " A `systemd-run --user --scope` does not fix it when user@.service lacks the \
         controller; `delonix system setup` shows the drop-in that does.",
    );
}

/// The one wording for «a limit the operator asked for is not in place», so the
/// two causes (a controller not delegated, a disk `io.max` cannot name) read the
/// same way and the engine has one print for it, not two.
fn warn_limit_not_in_place(flags: &str, why: &str, remedy: &str) {
    eprintln!(
        "delonix: warning: {flags} had no effect — {why}, so the limit is NOT in place.{remedy}"
    );
}

/// Removes a leaf this function created but could not use.
///
/// BUG FIXED HERE: `try_delegated_base` creates `<base>/dlx-<id>` BEFORE it
/// knows whether the base is actually delegable, and every `return false` after
/// that left the empty cgroup behind forever. Measured live on this host: six
/// orphan `dlx-*` directories under a systemd scope where delegation had failed,
/// one per container ever attempted there.
///
/// They are not free. An empty cgroup still costs kernel memory and, more to the
/// point, it makes `cgroup.procs`-based tooling and any future reconciler see
/// containers that do not exist. `rmdir` on a cgroup directory is how cgroup v2
/// deletes it, and it only succeeds when the cgroup is empty — which is exactly
/// the case here, so a failure means someone else got in and we must NOT force it.
fn abandon_leaf(leaf: &str) {
    let _ = std::fs::remove_dir(leaf);
}

/// Writes the GROUP's aggregate ceiling (see [`delonix_compute::CgroupParent`]).
///
/// `memory.swap.max = 0` travels WITH the memory ceiling, and that pairing is the whole
/// point: measured on a host with 2 GiB of swap, a group capped at 64 MiB let a single
/// process allocate 200 MiB and finish — the pages just went to swap. Only with swap
/// closed did the kernel do what the operator asked (`memory.events` showed the ceiling
/// being hit 1466 times and then `oom_kill 1`). A memory quota that swap walks around
/// is not a quota. Same reasoning, same fix, as the container leaf.
///
/// Best-effort on THIS path (rootless, delegated): a group ceiling that cannot be
/// written does not stop the container from starting — which is why the caller
/// cannot TRUST the ceiling without reading it back (`memory.max` on the group).
/// The root path ([`ensure_root_group`]) writes the same files and fails instead.
///
/// The values are the normalised ones from [`group_ceiling_files`], never the
/// caller's raw strings: `setup_cgroup` already refused a container whose ceiling
/// does not parse, so the `Err` arm here is unreachable in practice.
fn apply_group_ceiling(parent: &str, gp: &delonix_compute::CgroupParent) {
    let Ok(files) = group_ceiling_files(gp, &swap_max_value()) else {
        return;
    };
    for f in files {
        let _ = std::fs::write(format!("{parent}/{}", f.file), f.value);
    }
}

/// The files a container GROUP's level gets, normalised, or why the group is
/// refused. PURE — the decision both privilege modes share, testable without a
/// cgroupfs.
///
/// Refused: a name that is not one safe segment ([`delonix_compute::safe_cgroup_segment`],
/// the same rule the rootless path always applied), a memory ceiling that is not a
/// size, a CPU ceiling that is not a number of cores, a process ceiling that is not
/// a whole number or `max`. The memory value is written as plain bytes for the same
/// reason the container leaf does it: the kernel takes `64M` and not `64Mi`, and a
/// raw string it refuses is a ceiling that silently is not there.
///
/// `memory.swap.max` travels with the memory ceiling (`swap` is the value the leaf
/// uses, [`swap_max_value`]) and is the only optional write: swap accounting can be
/// off on a host. A memory quota that swap walks around is not a quota — measured
/// on a 64 MiB group, a process allocated 200 MiB until swap was closed.
fn group_ceiling_files(
    gp: &delonix_compute::CgroupParent,
    swap: &str,
) -> std::result::Result<Vec<delonix_compute::cgroup_leaf::LimitFile>, String> {
    use delonix_compute::cgroup_leaf::LimitFile;
    if delonix_compute::safe_cgroup_segment(&gp.name).is_none() {
        return Err(format!(
            "cgroup group {:?}: not one safe path segment — use [a-z0-9._-], at most 64 bytes, \
             not `.`/`..`, not starting with `-`",
            gp.name
        ));
    }
    let name = gp.name.trim();
    let mut out = Vec::new();
    if let Some(m) = &gp.memory_max {
        let Some(bytes) = mem_limit_write_value(m) else {
            return Err(format!(
                "cgroup group {name}: memory {m:?} is not a size — use bytes or a suffix (1G, 512Mi)"
            ));
        };
        out.push(LimitFile {
            file: "memory.max",
            value: bytes,
            required: true,
        });
        out.push(LimitFile {
            file: "memory.swap.max",
            value: swap.to_string(),
            required: false,
        });
    }
    if let Some(cpus) = &gp.cpus {
        let Some(v) = try_cpu_max_value(cpus) else {
            return Err(format!(
                "cgroup group {name}: cpus {cpus:?} is not a number of cores — use a decimal (0.5, 2)"
            ));
        };
        out.push(LimitFile {
            file: "cpu.max",
            value: v,
            required: true,
        });
    }
    if let Some(p) = &gp.pids_max {
        let p = p.trim();
        if p != "max" && !matches!(p.parse::<u64>(), Ok(n) if n > 0) {
            return Err(format!(
                "cgroup group {name}: pids {p:?} is not a positive whole number or `max`"
            ));
        }
        out.push(LimitFile {
            file: "pids.max",
            value: p.to_string(),
            required: true,
        });
    }
    Ok(out)
}

/// ROOT mode: creates the container group `<slice>/<group>` with its aggregate
/// ceiling and hands the controllers down to it, and returns its path. Every step
/// that the group's purpose depends on is an ERROR ([`Error::CgroupParentUnavailable`]):
///
/// * the group directory itself;
/// * each ceiling the caller asked for — written BEFORE any container joins, so it
///   holds from the first allocation, exactly like the leaf's own;
/// * `memory`, `cpu` and `pids` in the group's `cgroup.subtree_control`, without
///   which the container leaf below it has no `memory.max`/`cpu.max`/`pids.max`.
///
/// Idempotent: a second container of the same group rewrites the same ceiling into
/// the directory the first one created (the last writer wins if two callers give
/// the same group different ceilings). The group is never populated directly, so the
/// no-internal-processes rule never refuses its `subtree_control`.
///
/// Before this, root mode ignored the group entirely: every container went to
/// `delonix.slice/delonix-<id>` and a caller capping a whole group of containers had
/// no cap as root, with nothing saying so.
fn ensure_root_group(slice: &str, gp: &delonix_compute::CgroupParent) -> Result<String> {
    let files = group_ceiling_files(gp, "0").map_err(Error::InvalidCgroupParent)?;
    let name = gp.name.trim();
    let group = format!("{slice}/{name}");
    let unavailable =
        |what: String| Error::CgroupParentUnavailable(format!("cgroup group {name}: {what}"));
    std::fs::create_dir_all(&group)
        .map_err(|e| unavailable(format!("could not create {group}: {e}")))?;
    for f in files {
        let path = format!("{group}/{}", f.file);
        match std::fs::write(&path, &f.value) {
            Ok(()) => {}
            Err(_) if !f.required => {}
            Err(e) => {
                return Err(unavailable(limit_failure_message(
                    &group, f.file, &f.value, &e,
                )));
            }
        }
    }
    for ctrl in ["memory", "cpu", "pids"] {
        if let Err(e) = std::fs::write(
            format!("{group}/cgroup.subtree_control"),
            format!("+{ctrl}"),
        ) {
            return Err(unavailable(format!(
                "could not hand the `{ctrl}` controller down to {group} ({e}) — the containers \
                 under it would have no {ctrl} ceiling. Check that {slice} delegates it \
                 (`cat {slice}/cgroup.subtree_control`)"
            )));
        }
    }
    // The optional controllers, one by one: a `--cpuset`/`--io-weight`/`--device-*`
    // on a container of the group needs them, and the leaf-level refusal already
    // covers the case where one is missing.
    for ctrl in ["cpuset", "io", "hugetlb"] {
        let _ = std::fs::write(
            format!("{group}/cgroup.subtree_control"),
            format!("+{ctrl}"),
        );
    }
    Ok(group)
}

// ---------------------------------------------------------------------------
// Process leaves: a cgroup leaf for a process tree that is not a container
// ---------------------------------------------------------------------------

pub use delonix_compute::cgroup_leaf::{LeafEvents, LeafLimits, ProcessLeaf};

/// Where a process leaf can be created on THIS host, or `None` when nowhere.
///
/// * **Root** (and not inside a user namespace): `delonix.slice`, after
///   [`ensure_delonix_slice`] — the same parent, with the same aggregate ceiling, as
///   every root container. A process the engine launches counts against the
///   engine's budget like the containers do.
/// * **Rootless**: the escape base `<user@uid.service>/dlx-containers` (see
///   `user_service_base`), created and given the aggregate ceiling exactly as the
///   container path does, with the controllers handed down one by one. Only that
///   candidate, and not the caller's current cgroup: using the current cgroup means
///   moving the engine itself out of it first (`try_delegated_base`'s `move_self`),
///   which is the container path's business, not a library call's.
///
/// `None` for an SSH session scope (no delegation boundary above it), and for a
/// process inside a user namespace with no cgroup of its own.
fn process_leaf_base() -> Option<String> {
    if !is_rootless() && !in_userns() {
        ensure_delonix_slice();
        return Some(delonix_compute::DELONIX_SLICE.to_string());
    }
    reveal_cgroup2_if_masked();
    let base = user_service_base(&current_cgroup_v2()?)?;
    std::fs::create_dir_all(&base).ok()?;
    apply_aggregate_ceiling(&base);
    for ctrl in ["+cpu", "+memory", "+pids", "+io", "+cpuset"] {
        let _ = std::fs::write(format!("{base}/cgroup.subtree_control"), ctrl);
    }
    Some(base)
}

/// Creates (or reuses) the cgroup leaf `name` for a process tree that is not a
/// container, with `limits` written BEFORE anything enters it.
///
/// * `Ok(Some(leaf))` — the leaf exists and every required ceiling landed
///   ([`delonix_compute::cgroup_leaf::limit_files`] says which are required).
/// * `Ok(None)` — no leaf can exist for this process on this host (see
///   `process_leaf_base`). The caller decides what that means; a caller with
///   ceilings to enforce refuses.
/// * `Err` — `name` is refused ([`delonix_compute::cgroup_leaf::valid_leaf_name`]),
///   the leaf could not be created, or a required ceiling did not land. A leaf whose
///   ceiling did not land is removed, never handed back half-limited.
///
/// The leaf is `<base>/dlx-<name>`. Entering it is the caller's: the reliable way
/// is the launcher's child entering it before it execs
/// ([`ProcessLeaf::procs_path`]), so the process never allocates outside it.
pub fn create_process_leaf(name: &str, limits: &LeafLimits) -> Result<Option<ProcessLeaf>> {
    use delonix_compute::cgroup_leaf::{leaf_dir_name, limit_files, valid_leaf_name};
    if !valid_leaf_name(name) {
        return Err(Error::Engine(delonix_model::Error::Invalid(format!(
            "process leaf {name:?}: not one safe path segment ([A-Za-z0-9._-], at most 128 bytes)"
        ))));
    }
    let Some(base) = process_leaf_base() else {
        return Ok(None);
    };
    let leaf = format!("{base}/{}", leaf_dir_name(name));
    std::fs::create_dir_all(&leaf).map_err(|e| Error::Syscall {
        context: "process leaf",
        message: format!("could not create {leaf}: {e}"),
    })?;
    for f in limit_files(limits) {
        match std::fs::write(format!("{leaf}/{}", f.file), &f.value) {
            Ok(()) => {}
            Err(_) if !f.required => {}
            Err(e) => {
                abandon_leaf(&leaf);
                return Err(Error::Syscall {
                    context: "process leaf",
                    message: limit_failure_message(&leaf, f.file, &f.value, &e),
                });
            }
        }
    }
    Ok(Some(ProcessLeaf::at(leaf)))
}

/// [`create_process_leaf`] behind the compute context's
/// [`delonix_compute::ports::ProcessLeaves`] port, for the composition root to
/// register (`delonix_compute::vm_registry::set_process_leaves`). A provider crate
/// may not depend on this adapter; it reaches the leaf through the port.
pub struct HostProcessLeaves;

impl delonix_compute::ports::ProcessLeaves for HostProcessLeaves {
    fn create(
        &self,
        name: &str,
        limits: &LeafLimits,
    ) -> delonix_model::Result<Option<ProcessLeaf>> {
        create_process_leaf(name, limits).map_err(Into::into)
    }
}

/// Value for a container leaf's `memory.swap.max`.
///
/// `0` by default — the same value `ensure_delonix_slice` has always written on
/// the root slice, so the two privilege models finally agree. Swap turns a
/// memory limit into a soft one: the workload keeps running, degraded, instead
/// of failing where the operator said it should.
///
/// `DELONIX_SWAP_MAX` overrides it (`max` restores the old behaviour) for the
/// workloads that genuinely want the runway.
fn swap_max_value() -> String {
    std::env::var("DELONIX_SWAP_MAX").unwrap_or_else(|_| "0".to_string())
}

/// The value to write to `memory.swap.max` (Docker `--memory-swap`). Docker's
/// flag is the memory+swap TOTAL; cgroup v2 `memory.swap.max` is swap ALONE, so
/// the allowance is `total − memory`. `-1`/`max` ⇒ unlimited swap; `None` keeps
/// the engine default ([`swap_max_value`], normally `0` = no swap beyond
/// memory). A value the parser cannot make sense of falls back to that default
/// rather than guessing.
fn swap_max_write_value(memory_max: &str, memory_swap: Option<&str>) -> String {
    match memory_swap.map(str::trim) {
        None => swap_max_value(),
        Some("-1") | Some("max") => "max".to_string(),
        Some(total) => match (
            mem_limit_write_value(total).as_deref(),
            mem_limit_write_value(memory_max).as_deref(),
        ) {
            // No memory ceiling (or unlimited total) ⇒ a swap ceiling is moot.
            (Some("max"), _) | (_, Some("max")) => "max".to_string(),
            (Some(t), Some(m)) => match (t.parse::<u64>(), m.parse::<u64>()) {
                (Ok(t), Ok(m)) => t.saturating_sub(m).to_string(),
                _ => swap_max_value(),
            },
            _ => swap_max_value(),
        },
    }
}

/// The value to write to `pids.max` (Docker `--pids-limit`). `None` keeps the
/// engine's anti-fork-bomb default; Docker's `-1`/`0` means unlimited, which is
/// cgroup-v2 `max`; any other value is passed through as the process count.
fn pids_max_write_value(limit: Option<&str>) -> String {
    match limit.map(str::trim) {
        None => DEFAULT_PIDS_MAX.to_string(),
        Some("-1") | Some("0") | Some("max") => "max".to_string(),
        Some(n) => n.to_string(),
    }
}

/// `true` when a container ends up with **no memory ceiling at any level** —
/// neither its own nor an inherited one.
///
/// This is the residue of the `-m` default, and the reason that default was NOT
/// changed. `-m` defaulting to `max` matches Docker and is what users expect;
/// silently imposing a per-container cap would surprise every existing
/// workload. What made it dangerous was never the default itself — it was that
/// in rootless there was no aggregate ceiling underneath it either (see
/// [`apply_aggregate_ceiling`]), so "no limit" meant genuinely no limit.
///
/// With the aggregate ceiling in place the common path is safe, and the honest
/// close for the default is to make the REMAINING unprotected configurations
/// visible instead of silently pretending they are fine. Those are: a
/// `Delegate=yes` scope we did not create (we deliberately do not cap a cgroup
/// the caller owns — it would throttle their shell/editor), and the
/// best-effort path with no delegation at all.
///
/// Pure so the decision is testable without a cgroupfs; the caller supplies the
/// parent's `memory.max` (`None` = could not read it, which is itself no
/// protection).
fn unprotected_memory(memory_max: &str, aggregate_ceiling: Option<&str>) -> bool {
    let unlimited = |v: &str| {
        let v = v.trim();
        v.is_empty() || v.eq_ignore_ascii_case("max")
    };
    unlimited(memory_max) && aggregate_ceiling.map(unlimited).unwrap_or(true)
}

/// Warns ONCE per process when a container has no memory ceiling anywhere.
///
/// Once, not per container: starting twenty containers in a `stack apply`
/// should not print twenty identical blocks. `DELONIX_NO_CGROUP_WARN` silences
/// it, the same switch the sibling cgroup warning already honours.
fn warn_if_unprotected_memory(c: &Container, leaf_parent: Option<&str>) {
    if std::env::var_os("DELONIX_NO_CGROUP_WARN").is_some() {
        return;
    }
    let aggregate =
        leaf_parent.and_then(|p| std::fs::read_to_string(format!("{p}/memory.max")).ok());
    if !unprotected_memory(&c.memory_max, aggregate.as_deref()) {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        eprintln!(
            "delonix: warning — this container has NO memory ceiling, at any level.\n\
             \x20 `-m` normally defaults to a quarter of the engine's budget, but the host's\n\
             \x20 memory could not be read, so no ceiling could be derived — and no aggregate\n\
             \x20 one applies here either, so a leak in the workload can take the whole host down.\n\
             \x20 Fix it with either:\n\
             \x20   delonix container run -m 512M …            # cap this container\n\
             \x20   systemd-run --user --scope -p Delegate=yes …  # let Delonix own a cgroup it can cap"
        );
    });
}

/// Applies the AGGREGATE ceiling to a base cgroup that Delonix owns.
///
/// BUG FIXED HERE — the gap that made every per-container limit insufficient.
/// `ensure_delonix_slice()` (memory/cpu/pids/io ceiling sized from the host)
/// is only ever reached AFTER the delegated path returns, and it writes to
/// `/sys/fs/cgroup/delonix.slice`, which is root-only. So in **rootless — the
/// engine's flagship mode — there was no aggregate ceiling at all**. Measured
/// live: `dlx-containers`, the parent of every rootless container on this host,
/// had `memory.max=max`, `pids.max=max`, `cpu.max=max`.
///
/// Per-container limits do not substitute for this. N containers each capped at
/// M still sum to N×M, and `-m` defaults to `max`, so in practice N containers
/// with no cap at all shared an unbounded parent. A single leak took the host —
/// which is precisely what `setup_cgroup`'s own comment says the delegation was
/// introduced to prevent.
///
/// **Only ever called on a base Delonix CREATED** (`<user@uid.service>/dlx-containers`),
/// never on a cgroup we merely inherited: capping the caller's own scope would
/// silently throttle the user's editor, shell, or whatever else shares it.
/// Best-effort per write — a controller the host does not delegate simply is
/// not there, and that must not fail the container.
fn apply_aggregate_ceiling(base: &str) {
    let pct = host_reserve_pct();
    let mem = host_mem_bytes();
    if mem > 0 {
        let _ = std::fs::write(format!("{base}/memory.max"), (mem / 100 * pct).to_string());
        let _ = std::fs::write(format!("{base}/memory.swap.max"), swap_max_value());
    }
    let ncpu = host_ncpu();
    let _ = std::fs::write(
        format!("{base}/cpu.max"),
        format!("{} 100000", ncpu * 100_000 / 100 * pct),
    );
    let _ = std::fs::write(format!("{base}/pids.max"), (ncpu * 4096).to_string());
    // BUG FIXED HERE — the aggregate ceiling had THREE of the four dimensions.
    //
    // `ensure_delonix_slice()` (the ROOT path) writes memory/cpu/pids **and**
    // `io.max`; this one, the ROOTLESS path — the engine's flagship mode —
    // wrote only the first three. The disk was left with no aggregate ceiling, and the
    // reasoning that justifies the other three applies to it just the same: N containers
    // with no `--device-write-bps` add up to unbounded writes, and a single one
    // writing flat out saturates the disk and takes the host down with it — journald, store
    // and swap included — with memory and CPU already capped.
    //
    // Measured live on 2026-08-19, on a VM with `io` already delegated to
    // `user@.service` BEFORE the base existed:
    //
    //     dlx-containers  memory.max  856956928     <- applied
    //     dlx-containers  cpu.max     85000 100000  <- applied
    //     dlx-containers  io.max      (empty)       <- NEVER written
    //
    // And the file accepted a manual write, with the exact value this function
    // now writes — so it was not the kernel refusing nor delegation
    // missing: it was this line simply not existing.
    if let Some(v) = aggregate_io_max_value() {
        let _ = std::fs::write(format!("{base}/io.max"), v);
    }
}

/// The `io.max` line of the AGGREGATE ceiling — `MAJ:MIN rbps=N wbps=N` — or `None`
/// when there is no ceiling to apply (`DELONIX_IO_MAX_BPS=0`) or the store's
/// device is not usable (overlay/tmpfs, `maj == 0`).
///
/// Kept separate from the write so it is testable without cgroupfs: what can be
/// fooled here is the SHAPE of the value, and that does not need a kernel to be verified.
fn aggregate_io_max_value() -> Option<String> {
    let cap_bps = host_io_max_bps();
    if cap_bps == 0 {
        return None; // ceiling disabled by environment
    }
    let dev = slice_io_device()?;
    Some(format!("{dev} rbps={cap_bps} wbps={cap_bps}"))
}

/// The full no-delegation warning: what is missing, what it risks, and how to
/// get it. Shown the first time per boot (see [`cgroup_warning_form`]).
const NO_DELEGATION_WARNING: &str =
    "delonix: warning — rootless WITHOUT cgroup delegation: memory/cpu/pids are\n\
     \x20        NOT enforced (a fork-bomb or leak may affect the host). To get\n\
     \x20        limits, run the engine under a systemd --user session with\n\
     \x20        delegation: `systemctl --user edit --force --full delonix.service`\n\
     \x20        with `[Service] Delegate=yes`, or start it via `systemd-run --user\n\
     \x20        --scope -p Delegate=yes ...`. Namespace/seccomp isolation\n\
     \x20        remains intact.";

/// The same warning after the first time: still on every start, because it is
/// still true, in one line that says where the full advice lives.
const NO_DELEGATION_REMINDER: &str =
    "delonix: warning — no cgroup delegation: memory/cpu/pids are NOT enforced \
     (`delonix system info`, `delonix system doctor`)";

/// The file under the state root that records the boot on which the full
/// no-delegation warning was last shown.
const CGROUP_WARN_MARKER: &str = ".cgroup-delegation-warned";

/// Which form of the no-delegation warning a start prints.
#[derive(Debug, PartialEq, Eq)]
enum CgroupWarning {
    Full,
    Short,
}

/// Full the first time on this boot, short afterwards — and records the boot.
///
/// The `Once` in [`setup_cgroup`] only dedups within ONE process, and every
/// `run`/`start`/`restart` is a new one, so the same seven lines came back on
/// each of them (e2e 2026-12-08). The state is the boot id in a marker under the
/// state root: a reboot shows the full advice again, and so does a state root
/// that never saw it. Anything that cannot be read or written — no marker path,
/// no boot id, a read-only root — falls back to the FULL form: repeating the
/// advice is the old behaviour, losing it would be the defect.
fn cgroup_warning_form(marker: Option<&std::path::Path>, boot: Option<&str>) -> CgroupWarning {
    let (Some(marker), Some(boot)) = (marker, boot.map(str::trim)) else {
        return CgroupWarning::Full;
    };
    if std::fs::read_to_string(marker).is_ok_and(|seen| seen.trim() == boot) {
        return CgroupWarning::Short;
    }
    let _ = std::fs::write(marker, format!("{boot}\n"));
    CgroupWarning::Full
}

fn setup_cgroup(c: &Container, pid: i32, io_dev: Option<&str>) -> Result<()> {
    // A limit this engine cannot read is REFUSED here, before a single cgroup
    // file is touched — and here, because `setup_cgroup` is the one entry every
    // caller passes through (CLI, CRI, `kind: Pod`, the Docker API).
    //
    // Measured 2026-09-07: `-m 64Mi` (the spelling Kubernetes uses, and the one a
    // `kind: Pod` manifest invites) was accepted, persisted, and reported by
    // `inspect` — while the container ran with `memory.max = max`, no ceiling at
    // all. The raw string went to the kernel, whose parser takes `64M` and not
    // `64Mi`; the write failed and the error was discarded. `--cpus 500m` was
    // worse than useless: it landed on a fallback of 1.0, DOUBLE the request.
    //
    // Refusing beats guessing. A ceiling the operator wrote and the kernel never
    // got is the failure this repo names as its worst — the record, `inspect` and
    // `describe` all agree, and the kernel is the only one telling the truth.
    if mem_limit_write_value(&c.memory_max).is_none() {
        return Err(Error::InvalidMemoryLimit(format!(
            "--memory {}: not a size — use bytes (67108864) or a suffix (64M, 64Mi, 1G, 1Gi)",
            c.memory_max
        )));
    }
    if !c.cpus.is_empty() && try_cpu_max_value(&c.cpus).is_none() {
        return Err(Error::InvalidCpuLimit(format!(
            "--cpus {}: not a number of cores — use a decimal (0.5, 2). Millicores (500m) are a Kubernetes spelling this flag does not take",
            c.cpus
        )));
    }
    // The GROUP is checked here too, in both privilege modes, for the same reason.
    // The rootless path used to DROP a group whose name was unsafe and start the
    // container with no group at all — the caller believed its containers were
    // capped together, and they were not. Its ceiling values went to the kernel raw
    // and a refused write was discarded. Refused now, before anything is placed.
    if let Some(gp) = &c.cgroup_parent {
        group_ceiling_files(gp, "0").map_err(Error::InvalidCgroupParent)?;
    }
    // Rootless: ALWAYS tries cgroup delegation (cpu/memory/pids) in the user's
    // delegated cgroup (systemd --user with `Delegate=yes`) — it is Podman's model
    // and the way to get REAL limits without root. Before, it was only tried with
    // `--privileged` (Kind nodes), leaving EVERY rootless-with-network container without
    // memory.max/pids.max/cpu.max — a fork-bomb/leak killed the host. If
    // delegation does not exist, it returns false and falls to the best-effort path below.
    // EXCEPT Kind nodes (privileged + io.x-k8s.kind* labels): those manage
    // their own cgroup in the CHILD (`setup_node_cgroup_ns` — sibling leaf with cpu
    // delegated + empty cgroup-ns root, kubelet invariants). Placing them
    // here in the parent changed the base the child uses and broke that validated dance.
    // The kubelet's hierarchy (ADR 0038) — before every other placement, because on this
    // path the kubelet owns resource policy and the engine only carries it out.
    if let Some(k) = &c.kube_cgroup {
        return setup_kube_cgroup(c, k, pid);
    }
    let kind_node = is_kind_node(c.privileged, &c.labels);
    if !kind_node && (is_rootless() || in_userns()) {
        // **The cgroup2 may be COVERED, and it is the normal path that covers it.**
        //
        // The `--net <custom>`/`--pod` re-exec goes through `ip netns exec`, which
        // mounts a FRESH sysfs over `/sys` — measured: `mount -t sysfs sysfs /sys`
        // in its own mount-ns leaves `/sys/fs/cgroup` with ZERO entries. Without a
        // visible `cgroup.controllers`, `try_delegated_base` fails on the first
        // `metadata()` of both candidates, the `create_dir_all` below fails too,
        // and `setup_cgroup` returns `Ok(())` with a warning whose text is FALSE:
        // it says «rootless WITHOUT cgroup delegation» when the session HAS
        // delegation — what is missing is visibility, not permission.
        //
        // What that produced, with none of the three ends erroring: the container
        // stayed in the cgroup of the process that launched it. So
        // `-m`/`--cpus`/`--pids-limit` enforced NOTHING on anything using a custom
        // network or a pod — that is, on everything that needs internal DNS,
        // namespace isolation, `--expose` or an HTTPRoute. And it was not just
        // reporting: `live_cgroup` returns that same cgroup and is used to WRITE,
        // so a `container pause` froze the operator's own session and a `container
        // update --memory` capped it to the container's limit.
        //
        // The fix was already written — `reveal_cgroup2_if_masked`, with this very
        // symptom in its doc-comment — and never had a caller. Seventh occurrence
        // of the `mount_live`/`set_net_rate`/`update_limits`/`publish_port_allow`/
        // `create_with_base`/`Container.nice` pattern: the capability exists and
        // the path never reaches it.
        //
        // It lives HERE, not in `-bin`, so every caller of the engine inherits it
        // (CRI included); and INSIDE the `!kind_node` arm so the Kind path stays
        // byte-for-byte the same — that one does its own reveal in the CHILD
        // (`setup_node_cgroup_ns`), a validated dance not to be touched. It is
        // best-effort and idempotent: with the cgroup2 already visible — the normal
        // case, no re-exec — it returns without doing anything.
        reveal_cgroup2_if_masked();
        if let Some(base) = setup_cgroup_delegated(c, pid, io_dev) {
            // The leaf's parent IS the base — that is where the aggregate
            // ceiling lives (or does not).
            warn_if_unprotected_memory(c, Some(&base));
            return Ok(());
        }
    }
    if kind_node && (is_rootless() || in_userns()) && cgroup_limits_apply() {
        return Ok(());
    }
    ensure_delonix_slice(); // the parent-slice with the aggregate limits (robustness)

    // `c.cgroup()` already names `delonix.slice/<group>/delonix-<id>` for a container
    // of a group. As ROOT the group level is created here, with its ceiling, before
    // the leaf; failing to is an error (see `ensure_root_group`). Rootless without
    // delegation falls through to the best-effort arm below exactly as before: the
    // `create_dir_all` of the leaf fails there and the warning says why.
    if let Some(gp) = &c.cgroup_parent {
        if !(is_rootless() || in_userns()) {
            ensure_root_group(delonix_compute::DELONIX_SLICE, gp)?;
        }
    }
    let cgroup = c.cgroup();
    let cg = cgroup.as_str();
    // Rootless (A13): without cgroup delegation (systemd), a non-root cannot
    // write to `/sys/fs/cgroup`. The limits become best-effort — the
    // namespace/seccomp isolation remains. (Like rootless Podman.)
    // Also `in_userns()`: the rootless ingress runs the spawn INSIDE the holder's userns
    // (MAPPED uid 0) — `is_rootless()` (geteuid) would be false, but there is no
    // cgroup delegation all the same; we treat it as rootless.
    if std::fs::create_dir_all(cg).is_err() {
        // `DELONIX_NO_CGROUP_WARN`: the caller already warned and does not want the
        // block repeated. This is how `cluster create` silences it: each node starts by
        // a RE-EXEC (new process), so the `Once` below — which only dedups within
        // ONE process — was not enough; a `--workers 3` showed the warning 4×.
        // The env var propagates through the re-exec chain (the children inherit it), the
        // `Once` handles the rest (a single process starting N containers).
        if is_rootless() || in_userns() {
            // The warning is about the ENVIRONMENT (there is no cgroup delegation in this
            // session), not about this container — hence ONCE per process, and
            // silenceable via env when the caller already warned (see above).
            let silenced = std::env::var_os("DELONIX_NO_CGROUP_WARN").is_some();
            if !silenced {
                static WARNED_ONCE: std::sync::Once = std::sync::Once::new();
                WARNED_ONCE.call_once(|| {
                    let marker = delonix_state::Store::default_root()
                        .parent()
                        .map(|root| root.join(CGROUP_WARN_MARKER));
                    let boot = delonix_node::host::host_boot_id();
                    eprintln!(
                        "{}",
                        match cgroup_warning_form(marker.as_deref(), boot.as_deref()) {
                            CgroupWarning::Full => NO_DELEGATION_WARNING,
                            CgroupWarning::Short => NO_DELEGATION_REMINDER,
                        }
                    );
                });
            }
            return Ok(());
        }
        return Err(Error::Syscall {
            context: "cgroup",
            message: format!("could not create {cg}"),
        });
    }
    // device cgroup (eBPF): denies block devices (host disks). Best-effort
    // (kernels without BPF_CGROUP_DEVICE). If it fails, warn instead of ignoring silently:
    // the primary protection remains (without CAP_MKNOD device nodes cannot be created, and
    // `bind_devices` refuses block devices), but the operator should know that this layer
    // is not active.
    if !attach_device_filter(cg) {
        eprintln!(
            "delonix: warning — device cgroup (eBPF) not applied on {}; block devices rely on caps/seccomp only",
            c.name
        );
    }
    write_limit(cg, "memory.max", &c.memory_max)?; // memory ceiling (kernel OOM-kill)
    if let Some(low) = c.memory_low.as_deref().and_then(mem_limit_write_value) {
        let _ = std::fs::write(format!("{cg}/memory.low"), low); // soft reclaim floor
    }
    // no swap beyond memory by default, otherwise the memory limit would be
    // bypassable; `--memory-swap` raises it. Best-effort: the swap controller
    // may be disabled on the system.
    let _ = std::fs::write(
        format!("{cg}/memory.swap.max"),
        swap_max_write_value(&c.memory_max, c.memory_swap.as_deref()),
    );
    // DB-01: `memory.oom.group = 1` so an OOM kills the WHOLE cgroup, not one
    // process inside it — otherwise a half-dead container keeps reporting Running.
    // The rootless-delegated leaf already writes this (with a test); the
    // rootful/non-delegated path here had been left behind. Best-effort: the
    // controller may be absent on an old kernel.
    let _ = std::fs::write(format!("{cg}/memory.oom.group"), "1");
    write_limit(cg, "cpu.max", &cpu_max_value(&c.cpus))?; // CPU ceiling
    write_limit(cg, "pids.max", &pids_max_write_value(c.pids_max.as_deref()))?; // process ceiling
                                                                                // --- scheduling / QoS (cgroup v2, best-effort) ---
    if let Some(w) = &c.cpu_weight {
        let _ = std::fs::write(format!("{cg}/cpu.weight"), w); // CPU priority
    }
    if let Some(set) = &c.cpuset {
        let _ = std::fs::write(format!("{cg}/cpuset.cpus"), set); // core pinning
    }
    write_cri_only_resources(cg, c);
    if let Some(w) = &c.io_weight {
        let _ = std::fs::write(format!("{cg}/io.weight"), w); // I/O priority
    }
    // Same absolute ceiling on the non-delegated (root) path — see the delegated
    // twin in `try_delegated_base`. Here `io` IS available, so this is the path
    // where `--device-read-bps` actually bites.
    write_io_max(cg, c, io_dev);
    std::fs::write(format!("{cg}/cgroup.procs"), pid.to_string())?;
    Ok(())
}

/// An explicit `/etc/resolv.conf`, as the CRI's `DNSConfig` describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DnsConfig {
    pub servers: Vec<String>,
    pub searches: Vec<String>,
    pub options: Vec<String>,
}

impl DnsConfig {
    /// Is there anything to write? An all-empty config is the same as none, and
    /// writing an EMPTY `resolv.conf` would be worse than not writing one: the
    /// libc resolver falls back to `127.0.0.1` and nothing resolves at all.
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty() && self.searches.is_empty() && self.options.is_empty()
    }

    /// Renders it in `resolv.conf` order — the one `resolv.conf(5)` documents
    /// and every resolver expects.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for s in &self.servers {
            out.push_str(&format!("nameserver {s}\n"));
        }
        if !self.searches.is_empty() {
            out.push_str(&format!("search {}\n", self.searches.join(" ")));
        }
        if !self.options.is_empty() {
            out.push_str(&format!("options {}\n", self.options.join(" ")));
        }
        out
    }
}

/// The startup specification of a container. Gathers the options that
/// grew over the phases: `detach` (1), `mounts`/volumes (4),
/// `new_netns`+`on_started` (3).
#[derive(Default, Clone)]
pub struct RunSpec<'a> {
    /// Runs in the background (does not wait for the `waitpid`).
    pub detach: bool,
    /// **Foreground pty** (`-t`): when set with `!detach`, `spawn` allocates a
    /// pseudo-terminal in the container (the same `setup_console` machinery the
    /// privileged-PID1 console uses — `setsid` + `TIOCSCTTY` + `dup2` of the
    /// slave over stdio) and pumps the master to the operator's stdio in raw
    /// mode. So `isatty(1)` is true inside the container even when the
    /// operator's own stdout is a pipe. Ignored when `detach` (no operator
    /// terminal to pump to).
    pub tty: bool,
    /// Keep the operator's stdin for a foreground run without a pty
    /// (Docker/Podman `-i`). When false, the child points fd 0 at
    /// `/dev/null` before the `exec`. Ignored when `detach` (stdin is always
    /// `/dev/null` there) and on the `-t` path (stdin is the pty slave).
    pub stdin_open: bool,
    /// Creates its own *network namespace* (`CLONE_NEWNET`).
    pub new_netns: bool,
    /// **Pod IPC/UTS sharing**: the init PID of the pod's infra container. When
    /// set, this container does NOT create its own IPC/UTS namespaces — it
    /// `setns` into the infra's (`/proc/<pid>/ns/{ipc,uts}`), so the pod's
    /// containers share System V/POSIX IPC and the UTS/hostname. Safe in rootless
    /// because the `--pod` re-exec already put us in the holder's userns (which
    /// owns those namespaces), where `setns` has privilege — the reason the old
    /// `join_netns` setns failed no longer applies. The netns is joined earlier by
    /// the re-exec's `ip netns exec`.
    pub pod_infra_pid: Option<i32>,
    /// **Pod PID sharing** (k8s `shareProcessNamespace`): when set together with
    /// `pod_infra_pid`, this container does NOT create its own PID namespace —
    /// it is cloned straight INTO the infra container's, so the pod's members
    /// see each other's processes. Unlike IPC/UTS (joined with `setns` from
    /// `container_init`), the PID namespace cannot be joined by the process
    /// itself: `setns(CLONE_NEWPID)` only moves FUTURE children. So `spawn`
    /// enters the infra's PID namespace in the PARENT, right before the
    /// `clone` — the child is then born inside it — and restores the parent's
    /// own immediately after, so the slirp hook / log shim / late-mount watcher
    /// it forks next stay in the host's PID namespace. Privilege comes from the
    /// holder's user namespace (the `--pod` re-exec), the same reason the
    /// IPC/UTS `setns` works. The infra container (the pod's first member) is
    /// PID 1 of the shared namespace and reaps the orphans reparented to it.
    pub pod_shared_pid: bool,
    /// **Pod PID sharing on the ROOT single-pass path** (ADR-0092): the host pid of a
    /// per-pod pause anchor whose PID namespace this container joins on THIS pass,
    /// decoupled from `pod_infra_pid`/`pod_shared_pid` (which are gated to the `--pod`
    /// re-exec and also carry IPC/UTS). When `Some`, the container does NOT create its
    /// own PID namespace (`clone_flags`) and `spawn` `setns`es into the anchor before
    /// the `clone` — exactly as the `pod_shared_pid` path, but WITHOUT a holder user
    /// namespace (root has the privilege) and WITHOUT touching IPC/UTS.
    pub pod_pidns_pid: Option<i32>,
    /// Volumes/bind mounts to inject into the rootfs.
    pub mounts: Vec<Mount>,
    /// Log file for the stdout/stderr (detached) — the "file" *log driver*.
    pub log_path: Option<String>,
    /// Writes each line in the CRI log format (`<rfc3339nano> stdout F <line>`),
    /// so `crictl`/kubelet can read the logs. Default: raw format.
    pub log_cri: bool,
    /// Creates a *user namespace* (`CLONE_NEWUSER`): the container's root stops
    /// being the host's root. Requires the write layer to be `chown`ed
    /// to [`USERNS_UID_BASE`] (the caller that prepares the rootfs handles that).
    pub userns: bool,
    /// AppArmor profile to apply on the `execve` (must be loaded on the host).
    pub apparmor: Option<String>,
    /// SELinux context to apply on the `execve` (only on hosts where SELinux is the LSM).
    pub selinux: Option<String>,
    /// *Hook* called with the PID after startup (Phase 3 configures the network there).
    /// **With userns it runs BEFORE releasing the child** — see `spawn`: the network must
    /// be ready before the entrypoint starts.
    pub on_started: Option<&'a StartedHook<'a>>,
    /// Called once the record names the new process, before a foreground start
    /// waits for it: what the caller held only until the container could be found
    /// by name (the claim on that name) is let go here, not when the container ends.
    pub on_published: Option<&'a dyn Fn()>,
    /// Container IP to write into `/etc/hosts` (mapped to the hostname), as
    /// Docker/Podman do. `None` = only the loopback entries.
    pub hosts_ip: Option<String>,
    /// DNS server to write into the container's `/etc/resolv.conf` (Docker/Podman
    /// always generate this file). On a custom network it is the *gateway* — the
    /// ingress internal resolver, which resolves container/VM names and forwards the
    /// rest; with `-p` (slirp) it is the slirp DNS. `None` → the host's is copied
    /// (`--net host` containers inherit the machine's DNS).
    pub dns: Option<String>,
    /// Caller-supplied resolver, which OVERRIDES `dns` when present. Carries
    /// searches and options too, which a single address cannot express — and
    /// which the CRI's `DNSConfig` always sends together.
    pub dns_config: Option<DnsConfig>,
    /// Shares the host's *PID namespace* (`--host-pid`; CRI `namespace_options.pid
    /// = NODE`): the container sees the host's processes. By default, isolated.
    pub host_pid: bool,
    /// Shares the host's *IPC namespace* (`--host-ipc`; CRI `namespace_options.ipc
    /// = NODE`): the host's shared memory/queues. By default, isolated.
    pub host_ipc: bool,
    /// Shares the host's *UTS namespace* (`--uts host`): the container sees (and
    /// cannot change) the host's hostname. By default, isolated — no `sethostname`
    /// is attempted when this is set, so the host's name is never touched.
    pub uts_host: bool,
    /// **Rootless ingress:** the process already runs INSIDE the ingress holder's
    /// user+network namespace (re-exec via `nsenter … ip netns exec`). It does not create
    /// `CLONE_NEWUSER` nor `CLONE_NEWNET` (inherits the holder's, already as uid 0), but
    /// treats the rootfs as `userns` (it is root in the inherited userns). See `delonix-sdn::infra`.
    pub inherit_userns: bool,
    /// image `USER`: uid/gid to switch to BEFORE the `exec` (Docker `User`).
    /// `None` or `Some(0)` = runs as root (uid 0) — the historical behavior.
    /// `Some(uid != 0)` makes the runtime (a) map a subuid range via
    /// `newuidmap` in rootless (otherwise the non-zero uid does not exist in the userns), (b)
    /// `chown` the rootfs to that uid/gid and (c) `setgid`/`setuid` before the `execve`.
    /// Needed for images that refuse root (e.g. Elasticsearch).
    pub run_uid: Option<u32>,
    pub run_gid: Option<u32>,
    /// The container's record already exists and this start replaces its
    /// incarnation (`start`, `restart`). A record that is gone by the time the
    /// new process is published was REMOVED while it started (`rm -f`), and the
    /// start is refused instead of recreating it — see `publish_incarnation`.
    /// `false` for a `run`, whose first publish creates the record.
    pub replaces_record: bool,
    /// **OCI inherited-fd stdio** (`oci-runtime` start, runc model): absolute
    /// host paths the container's stdout / stderr go STRAIGHT to — the files
    /// `create` resolved behind its own fd 1 / fd 2 (`Container::oci_stdout`/
    /// `oci_stderr`). When set, the init `dup2`s these onto 1/2 directly: no
    /// log shim, no rotation, no CRI framing — `runtimetest`'s TAP reaches the
    /// files verbatim, which is what the `runtime-tools` suite reads back.
    /// `None` keeps the historical detached-to-/dev/null (or log-pipe) path.
    pub oci_stdout: Option<String>,
    pub oci_stderr: Option<String>,
    /// Serve the live attach endpoint for a detached start (see [`attach`]).
    /// `None` for every start the CRI did not ask for: stdin is `/dev/null`.
    pub attach: Option<attach::AttachSpec>,
}

/// Creates and starts a container (without its own network) — the Phase 1 signature.
/// See [`create_with`] for what the returned [`Status`] means.
pub fn create(
    store: &Store,
    container: &mut Container,
    rootfs: &str,
    detach: bool,
) -> Result<Status> {
    spawn(
        store,
        container,
        rootfs,
        &RunSpec {
            detach,
            userns: container.userns, // honors the userns (needed in rootless)
            ..Default::default()
        },
        false,
    )
}

/// Like [`create`], but with its own *network namespace* and a CNI *hook*.
pub fn create_networked(
    store: &Store,
    container: &mut Container,
    rootfs: &str,
    detach: bool,
    on_started: &StartedHook<'_>,
) -> Result<Status> {
    spawn(
        store,
        container,
        rootfs,
        &RunSpec {
            detach,
            new_netns: true,
            on_started: Some(on_started),
            ..Default::default()
        },
        false,
    )
}

/// The general entry point (Phase 4): starts a container per a
/// [`RunSpec`] — combines volumes, network and detached mode.
/// Creates and starts a container.
///
/// Returns the container's status **as of this call's return**: with
/// `spec.detach` that is the freshly-started state (the process outlives us);
/// without it we are the container's real parent and this is its TERMINAL status,
/// carrying the actual exit code (`Stopped` for 0, `Failed(n)` for n≠0,
/// `Crashed` when a signal killed it). Callers that front a shell — `container
/// run` above all — must propagate it, or a failed workload reports success.
pub fn create_with(
    store: &Store,
    container: &mut Container,
    rootfs: &str,
    spec: &RunSpec<'_>,
) -> Result<Status> {
    spawn(store, container, rootfs, spec, spec.replaces_record)
}

/// [`create_with`] for a start that replaces the incarnation of a record that
/// exists — whatever `spec.replaces_record` says. It is how a supervisor's
/// policy restart starts: the spec is the one of its FIRST start, which may
/// have been a `run`, and a record removed while the restart ran must not be
/// recreated by it.
pub fn restart_with(
    store: &Store,
    container: &mut Container,
    rootfs: &str,
    spec: &RunSpec<'_>,
) -> Result<Status> {
    spawn(store, container, rootfs, spec, true)
}

/// Writes a file INSIDE the rootfs, refusing to follow a symlink planted by the
/// image.
///
/// HIGH FIXED HERE. These three files were written with `format!("{rootfs}/
/// etc/...")` + `fs::write`, and both `metadata()` and `write()` FOLLOW
/// symlinks. The rootfs is image-controlled content and, in rootless, the tree
/// belongs to the mapped uid — so the container itself can plant
/// `etc/hosts -> /home/<user>/.ssh/authorized_keys` at runtime, and the next
/// start writes it AS THE ENGINE, outside the rootfs.
///
/// It was a truncate-with-engine-fixed-content primitive until `--add-host`
/// made the CONTENT attacker-chosen, which turns it into code execution.
/// Proven live on this host before the fix.
///
/// `safe_bind_target` (this same file) resolves component by component and
/// refuses any symlink — it is the fix this repo already applied twice, to
/// bind mounts and to the build's `COPY`. This path had been left out.
/// For an overlay-backed container, the directory the PARENT must write into
/// before the clone: the write layer (`upper/`), because `merged/` is still an
/// empty mountpoint out here — the overlay only exists inside the container's
/// mount namespace. Writing to `upper/etc/hosts` and writing to `merged/etc/hosts`
/// land on the same file for the container; only the first is reachable now.
///
/// Returns `None` for a flat rootfs, so the legacy and root-mode paths keep
/// writing exactly where they always did.
///
/// Without this, `write_etc_files` would take its "image has no /etc" early exit
/// on EVERY overlay container (`merged/etc` does not exist yet) and silently skip
/// `/etc/hosts`, `/etc/hostname` and `/etc/resolv.conf` — a container that comes
/// up with no name resolution and no idea why.
fn overlay_staging_root(rootfs: &str) -> Option<String> {
    let base = std::path::Path::new(rootfs).parent()?;
    let lowers = std::fs::read_to_string(base.join("overlay-lowers")).ok()?;
    let upper = base.join("upper");
    // Mirror `/etc` from the lower stack so the caller's `symlink_metadata` check
    // passes. Created as a plain directory, NOT an opaque one: overlayfs then
    // MERGES it with the image's `/etc`, so the image's own files stay visible
    // and only the three files we write are ours.
    //
    // An image whose `/etc` is a SYMLINK is left alone on purpose. Creating a
    // directory over it would mask the link and change what the container sees;
    // `write_inside_rootfs` already refuses that shape loudly (`safe_bind_target`
    // walks component by component and rejects symlinks), and a loud refusal is
    // better than a silent divergence between the flat and overlay paths.
    let etc_is_dir = lowers.lines().filter(|l| !l.is_empty()).find_map(|l| {
        let p = std::path::Path::new(l).join("etc");
        std::fs::symlink_metadata(&p).ok().map(|m| m.is_dir())
    });
    if etc_is_dir != Some(false) {
        let _ = std::fs::create_dir_all(upper.join("etc"));
    }
    Some(upper.to_string_lossy().into_owned())
}

fn write_inside_rootfs(rootfs: &str, rel: &str, contents: &str) {
    // Loud, not silent: a refusal here means the image tried to redirect us out of
    // its own tree, which is the interesting case.
    let why = match safe_bind_target(rootfs, rel) {
        None => "path escapes the rootfs (symlink?)".to_string(),
        Some(path) => match std::fs::write(&path, contents) {
            Ok(()) => return,
            Err(e) => e.to_string(),
        },
    };
    eprintln!("delonix: '{rel}' was not written: {why}");
}

/// Writes `/etc/hostname` and `/etc/hosts` into the rootfs, as Docker/Podman (which
/// always manage these files). Done in the PARENT, before the clone, because it is here
/// that the name and IP are known; the rootfs is a host path (flat copy in
/// rootless, mounted overlay in root).
///
/// Why both:
/// - **`/etc/hostname`**: the `sethostname` of `container_init` is not enough in a
///   container with systemd — systemd RE-READS `/etc/hostname` at startup and
///   overrides it (a Kind node ended up with the image's `debuerreotype`).
/// - **`/etc/hosts`**: without it, `getent ahostsv4 $(hostname)` does not resolve — and it is
///   EXACTLY how the `kindest/node` entrypoint discovers the node's IP
///   ("detected IPv4 address:"); it came empty and the node did not start as control-plane.
fn write_etc_files(
    rootfs: &str,
    hostname: &str,
    ip: Option<&str>,
    dns: Option<&str>,
    dns_config: Option<&DnsConfig>,
    extra_hosts: &[String],
) {
    // An overlay container is written through its write layer: out here `merged/`
    // is an empty mountpoint, and the overlay only exists inside the container's
    // mount namespace. No-op for a flat rootfs.
    let staged = overlay_staging_root(rootfs);
    let rootfs = staged.as_deref().unwrap_or(rootfs);
    // `symlink_metadata`, not `metadata`: an `/etc` that is itself a symlink
    // must not be followed just to decide whether to proceed.
    if std::fs::symlink_metadata(format!("{rootfs}/etc")).is_err() {
        return; // image without /etc (e.g. scratch) — nothing to do
    }
    write_inside_rootfs(rootfs, "etc/hostname", &format!("{hostname}\n"));
    // `/etc/resolv.conf`: without it the libc resolver falls back to 127.0.0.1 and NOTHING
    // resolves by name (only by IP). On a custom network it points to the gateway (the
    // ingress resolver); on `--net host` the host's is copied. Like Docker.
    match (dns_config, dns) {
        // Explicit config wins: whoever passed `--dns`/the CRI's `DNSConfig`
        // named a resolver on purpose, and falling back to the gateway would
        // quietly resolve against something else.
        (Some(cfg), _) => write_inside_rootfs(rootfs, "etc/resolv.conf", &cfg.render()),
        // `timeout:2 attempts:3` is not cosmetic and not a guess at a specific
        // bug: DNS is UDP, and a datagram lost while the node reprograms its
        // dataplane (a workload starting, a firewall being reapplied) is a
        // NORMAL event, not a fault. The libc default is `timeout:5 attempts:2`
        // — so a single lost packet costs a caller FIVE seconds before the
        // first retry, which is how a transient loss turns into a visible
        // outage. Measured on this engine: with continuous lookups while pods
        // were being created, ~0.7 % of queries got no answer; three tries two
        // seconds apart absorb that without anyone noticing, and cost nothing
        // when nothing is lost.
        (None, Some(server)) => write_inside_rootfs(
            rootfs,
            "etc/resolv.conf",
            &format!("nameserver {server}\noptions ndots:0 timeout:2 attempts:3\n"),
        ),
        (None, None) => {
            if let Ok(host_resolv) = std::fs::read_to_string("/etc/resolv.conf") {
                write_inside_rootfs(rootfs, "etc/resolv.conf", &host_resolv);
            }
        }
    }
    let mut hosts = String::from(
        "127.0.0.1\tlocalhost\n\
         ::1\tlocalhost ip6-localhost ip6-loopback\n\
         fe00::0\tip6-localnet\n\
         ff00::0\tip6-mcastprefix\n\
         ff02::1\tip6-allnodes\n\
         ff02::2\tip6-allrouters\n",
    );
    // `--add-host name:ip`. The entries arrive ALREADY VALIDATED and normalized by
    // `cmd::container::parse_add_host` (LDH name, address parsed as
    // `IpAddr`) — there is no sanitizing to do here, and that is deliberate:
    // two validations in different places drift apart, and the one left behind is
    // the one that starts lying. An entry without a `:` can only come from a
    // hand-corrupted record; it is skipped.
    //
    // Written BEFORE the canonical `<ip> <hostname>` line: the libc resolver
    // returns the FIRST match, so this is the order that makes the
    // user's override win — it is what Docker and Podman do, and the
    // previous version had it the other way round (the entry was accepted and had
    // no effect at all).
    for entry in extra_hosts {
        if let Some((name, addr)) = entry.split_once(':') {
            hosts.push_str(&format!("{addr}\t{name}\n"));
        }
    }
    if let Some(ip) = ip {
        hosts.push_str(&format!("{ip}\t{hostname}\n"));
    }
    write_inside_rootfs(rootfs, "etc/hosts", &hosts);
}

/// `close_range(2)` by the syscall number, not through the `libc` wrapper.
///
/// The `libc::close_range` wrapper only exists for `target_env = "gnu"`: the
/// `libc` crate does not expose it on musl, and the static build of the Free binary died here
/// with `cannot find function `close_range` in crate `libc`` — two errors, one
/// per call. The syscall number (`SYS_close_range`) is defined for
/// Linux on any libc, and this file already uses it in the seccomp profile.
///
/// It stays exactly what the call site needs: `syscall(2)` is
/// a thin wrapper with no allocation, and this runs after a `fork` in a
/// process that may have other threads — where allocating is the one thing you
/// cannot do.
///
/// Failures are ignored on purpose, as they were before: on a kernel without
/// `close_range` (< 5.9) it returns `ENOSYS`, and the shim carries on with extra
/// descriptors instead of failing to start.
///
/// # Safety
///
/// Calls the kernel directly. The caller guarantees that the descriptors in
/// `[first, last]` are not used after this.
unsafe fn close_range_raw(first: u32, last: u32) {
    libc::syscall(
        libc::SYS_close_range,
        first as libc::c_uint,
        last as libc::c_uint,
        0 as libc::c_uint,
    );
}

/// Blocks until the container's init says its mount namespace is final, i.e.
/// until it writes the byte at the `ready_w` point in [`container_init`].
///
/// This is what `run -d` returning means. Without it the caller wins a race it
/// does not know it is in: measured on this host, 3 of 12 runs, a `container
/// exec` fired straight after `run -d` joined the namespace while `/` was still
/// the HOST's, ran the host's shell and wrote host files, exit 0.
///
/// Three ways out, and none of them is an unbounded wait:
///
/// * the byte arrives — the normal case, and it is already there by the time we
///   get here on every path with a user namespace (the child was released long
///   before);
/// * EOF — the init exited before its root filesystem was ready. It cannot mean
///   anything else: every path that reaches `execvp` passes the write first, so
///   a successful start ALWAYS sends the byte. [`spawn`] turns this into an error
///   for a detached start (see there); in the foreground the `waitpid` that
///   follows already hands the real exit code to the caller;
/// * the ceiling — a mount that hangs (a bind onto an unresponsive NFS server is
///   the real case) must not hang `run` forever, because before this change it
///   did not. It is said out loud rather than swallowed, and it is not the end
///   of the story: [`spawn`] marks the record `mount_pending`, which makes every
///   operation that ENTERS the container refuse ([`require_mounted`]), and hands
///   this descriptor to [`watch_late_mount`], which clears the mark when the
///   byte does arrive. Before that, the record read plain `Running` and an
///   `exec` in the next instant could land on the host (issue #793).
///
/// The descriptor is NOT closed here: past the ceiling it is the only way left
/// to learn that the mounts finished, and the caller decides who keeps it.
fn wait_for_mounts(ready_r: i32, name: &str) -> MountWait {
    // Generous by design: real mounts take milliseconds, so anything near this
    // is already pathological, and a tight ceiling would reintroduce the race on
    // a loaded machine — which is precisely when it was measured to bite.
    const CEILING_MS: i32 = 60_000;
    wait_for_mounts_with(ready_r, name, CEILING_MS)
}

/// How the wait for the init's «mounted» byte ended.
#[derive(Debug, PartialEq, Eq)]
enum MountWait {
    /// The byte arrived: the mount namespace is final.
    Ready,
    /// EOF with no byte: the init exited before its root filesystem was ready.
    InitExited,
    /// The ceiling passed, or the pipe could not be read. The container may still be
    /// mounting; never read as a failure, because it may not be one.
    Unknown,
}

/// [`wait_for_mounts`] with the ceiling as an argument, so a test can exercise
/// the three exits in milliseconds instead of a minute.
fn wait_for_mounts_with(ready_r: i32, name: &str, ceiling_ms: i32) -> MountWait {
    let mut pfd = libc::pollfd {
        fd: ready_r,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: single valid fd we own; poll writes only into `pfd.revents`.
    let n = unsafe { libc::poll(&mut pfd, 1, ceiling_ms) };
    let mut outcome = MountWait::Unknown;
    if n == 0 {
        eprintln!(
            "delonix: warning: {name} did not finish mounting within {}ms — its process is \
             running, but it is not reported as mounted: exec, cp and live mounts into it are \
             refused until its mounts are done",
            ceiling_ms
        );
    } else if n > 0 {
        // Drain the byte (or observe the EOF) so the fd is closed in a known state.
        let mut b = [0u8; 1];
        // SAFETY: valid fd, and `b` is a live 1-byte buffer we own.
        let got = unsafe { libc::read(ready_r, b.as_mut_ptr() as *mut libc::c_void, 1) };
        outcome = match got {
            1 => MountWait::Ready,
            0 => MountWait::InitExited,
            _ => MountWait::Unknown,
        };
    }
    outcome
}

/// Waits, with no ceiling, for the «mounted» byte that [`wait_for_mounts`] gave
/// up on. Unbounded on purpose and safely so: it runs in [`watch_late_mount`]'s
/// own process, never in the caller of `run`, and it always ends — the write end
/// is close-on-exec in the init, so the init's `execvp` or its exit closes it
/// and an EOF arrives if the byte does not.
fn await_late_mount(ready_r: RawFd) -> MountWait {
    loop {
        let outcome = wait_for_mounts_with(ready_r, "", -1);
        if outcome != MountWait::Unknown
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
        {
            return outcome;
        }
    }
}

/// Clears `mount_pending` on the record of the incarnation `(pid, starttime)`
/// when the late wait ended with the byte. Says whether it cleared it.
///
/// Only that incarnation, and only on [`MountWait::Ready`]: an EOF is an init
/// that exited before mounting (the supervisor's wait records that death), and a
/// record that names another process — a restart — or none is not ours to
/// touch. The mark is what keeps an `exec` off the host's filesystem; clearing it
/// on anything but the proof would reopen exactly that.
fn settle_late_mount(
    store: &impl StateRepository<Container>,
    id: &str,
    pid: i32,
    starttime: Option<u64>,
    outcome: &MountWait,
) -> bool {
    if *outcome != MountWait::Ready {
        return false;
    }
    let mut cleared = false;
    let _ = store.update(id, |c| {
        let same = c.pid == Some(pid) && (starttime.is_none() || c.pid_starttime == starttime);
        cleared = same && c.mount_pending;
        if cleared {
            c.mount_pending = false;
        }
        cleared
    });
    cleared
}

/// Keeps waiting for the «mounted» byte of a start that passed its ceiling, in
/// a process of its own, and clears the record's `mount_pending` when it comes.
/// Returns the watcher's pid, or `None` when it could not be forked — then the
/// mark stays and entering the container stays refused until it restarts, the
/// safe side of the two.
///
/// A forked process and not a thread: the caller is a supervisor that forks and
/// `clone`s later (health monitor, policy restarts) on the assumption that it is
/// single-threaded — the same reason the log shim and the health monitor are
/// processes. Like the shim it keeps nothing of its caller: every other
/// descriptor is closed and stdio goes to `/dev/null`, so a caller capturing
/// `run -d`'s output never waits on it (the third occurrence of «detached is not
/// without the caller's fds» was a helper that kept them). It ends with the
/// byte or with the init — see [`await_late_mount`].
fn watch_late_mount(
    store: &impl StateRepository<Container>,
    c: &Container,
    ready: OwnedFd,
) -> Option<Pid> {
    let pid = c.pid?;
    let starttime = c.pid_starttime;
    // SAFETY: the caller is single-threaded (the same assumption the `clone` in
    // `spawn` makes); the child only waits, updates the record and `_exit`s.
    match unsafe { fork() } {
        Ok(ForkResult::Child) => {
            let fd = ready.as_raw_fd();
            // SAFETY: in the forked watcher, which never returns: no Rust object
            // owns the closed fds; `fd` is excluded from both ranges; `/dev/null`
            // is a static C string and checked before `dup2`.
            unsafe {
                if fd > 3 {
                    close_range_raw(3, fd as u32 - 1);
                }
                close_range_raw(fd as u32 + 1, u32::MAX);
                libc::setsid();
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                if null >= 0 {
                    libc::dup2(null, 0);
                    libc::dup2(null, 1);
                    libc::dup2(null, 2);
                    if null > 2 {
                        libc::close(null);
                    }
                }
            }
            let outcome = await_late_mount(fd);
            settle_late_mount(store, &c.id, pid, starttime, &outcome);
            // SAFETY: leaves without running the caller's destructors.
            unsafe { libc::_exit(0) }
        }
        Ok(ForkResult::Parent { child }) => Some(child),
        // Fails closed, and quietly on purpose: the ceiling's warning has already
        // said that entering is refused until the mounts are seen done, and with
        // no watcher that stays true until the container restarts.
        Err(_) => None,
    }
}

/// Refuses to enter a container whose mounts were never seen finished.
///
/// `exec`, `cp` and live mounts all join the init's mount namespace, and until
/// the init says its root filesystem is in place `/` in there may still be the
/// HOST's — measured: a `container exec` in that window ran the host's `/bin/sh`
/// and wrote host files, exit 0. A start that waited for the proof leaves the
/// mark clear; only one that passed its ceiling sets it (see
/// [`Container::mount_pending`](delonix_compute::Container)), and the proof
/// arriving later clears it. Class «unavailable»: wait and retry.
pub fn require_mounted(container: &Container) -> Result<()> {
    if container.mount_pending {
        return Err(Error::MountPending(format!(
            "container {} has not finished mounting: its process runs, but its root filesystem \
             was never seen in place, and entering it now could land on the host's filesystem \
             — retry once its mounts are done",
            container.short_id()
        )));
    }
    Ok(())
}

/// Says on stderr why an `execvp` failed and returns the reason. One function
/// for the container's init and for `exec`, so the two cannot word the same
/// failure differently — or one of them say nothing at all, which `exec` did.
fn report_exec_failure(program: &std::ffi::CStr, err: nix::errno::Errno) -> String {
    let reason = format!("exec {}: {err}", program.to_string_lossy());
    eprintln!("delonix: {reason}");
    reason
}

/// The exit code of a command whose `execvp` failed: the shell's convention,
/// which Docker and Podman follow too. 127 when there is no such program
/// (`ENOENT`), 126 when there is one and it cannot be executed — a directory,
/// a file without the execute bit, a binary for another machine (`EACCES`,
/// `ENOEXEC`, …). Every failure used to be 127, so `run IMG /etc` read as
/// «not found» about a path that exists.
fn exec_failure_code(err: nix::errno::Errno) -> i32 {
    match err {
        nix::errno::Errno::ENOENT => 127,
        _ => 126,
    }
}

/// How long a detached `run` waits for its command's `execvp` once the mount
/// namespace is final. Long enough for the common case, short enough that a
/// one-off chown of a large rootfs does not hold `run -d` hostage.
const EXEC_CEILING_MS: i32 = 5_000;

/// Waits for the exec pipe: `Some(reason)` when the init wrote one (its `execvp`
/// failed), `None` on EOF (the command started) or past the ceiling (unknown,
/// reported as a start, as before this wait existed).
fn wait_for_exec(exec_r: i32, ceiling_ms: i32) -> Option<String> {
    let mut pfd = libc::pollfd {
        fd: exec_r,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: single valid fd we own; poll writes only into `pfd.revents`.
    let n = unsafe { libc::poll(&mut pfd, 1, ceiling_ms) };
    let mut reason = None;
    if n > 0 {
        let mut buf = [0u8; 512];
        // SAFETY: valid fd, and `buf` is a live buffer we own.
        let got = unsafe { libc::read(exec_r, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if got > 0 {
            reason = Some(
                String::from_utf8_lossy(&buf[..got as usize])
                    .trim()
                    .to_string(),
            );
        }
    }
    // SAFETY: ours, and unused from here on.
    unsafe { libc::close(exec_r) };
    reason
}

/// Undoes a child that [`spawn`] cloned but will not hand over, in the only
/// order that leaves nothing behind: SIGKILL, REAP it, and only then remove its
/// cgroup.
///
/// Every failure between the `clone` and the record used to stop at the
/// SIGKILL. A cgroup v2 leaf cannot be removed while a process is in it, and a
/// killed process stays in its cgroup until it has finished exiting — which, for
/// an init that already mounted its overlay, means flushing it to disk first
/// (state `D`, measured at up to 15 s in the `rm -f` fix). So:
///
/// - the userns path returned without removing the cgroup at all, and the one
///   `setup_cgroup` had just created stayed on the host for good. Measured
///   2026-09-28: `run -d -p` with a `slirp4netns` that fails (the `on_started`
///   hook, which runs after the cgroup exists) left an EMPTY `dlx-<id>` behind
///   on 4 runs out of 4 — the record was never written, so nothing would ever
///   find it again;
/// - the path without userns removed it right after the signal, while the
///   process was still in it, so the removal could fail with `EBUSY` and leave
///   the same leaf (not measured: that path needs root);
/// - nobody reaped the child: a caller that lives on (a supervisor that retries,
///   a server) kept a zombie per failed start.
///
/// We are the child's parent, so the wait is a plain `waitpid` — the same one
/// the two later failure paths of `spawn` already do before their cgroup
/// removal.
fn discard_child(container: &Container, pid: Pid) {
    let _ = kill(pid, Signal::SIGKILL);
    let _ = waitpid(pid, None);
    remove_container_cgroup(container);
}

/// Starts the container's init and hands it over to the caller.
///
/// The body is a sequence of named steps, and the ORDER of the steps is the
/// contract — every step below says what it must come after and why. The
/// ones the comments call CRITICAL are the userns handshake (the cgroup and
/// the network before the «GO» byte, and the «GO» before the console
/// `recv_fd`), the mount wait (the last thing before the record is published)
/// and the publish itself (after the wait, never before). The split into
/// functions changed none of it: same syscalls, same order, same error paths
/// (Sprint 23, N27).
/// The mounts an incarnation starts with: on a policy restart the record's
/// current list — empty included, which is what removing the last volume
/// leaves — else what the caller resolved. PURE.
fn restart_mounts(replaces_record: bool, spec: &[Mount], record: &[Mount]) -> Vec<Mount> {
    if replaces_record {
        record.to_vec()
    } else {
        spec.to_vec()
    }
}

fn spawn(
    store: &Store,
    container: &mut Container,
    rootfs: &str,
    spec: &RunSpec<'_>,
    replaces_record: bool,
) -> Result<Status> {
    // Cold-start phase profiler — a no-op unless DELONIX_PROFILE_SPAWN is set
    // (see `spawn_profile`). `begin` stamps the entry so every later `mark` is a
    // delta from here; it is pure measurement and changes nothing.
    spawn_profile::begin();
    // A cgroup group that `setup_cgroup` would refuse is refused HERE, before the
    // rootfs is written to or a process cloned: the refusal must not cost a child
    // that then has to be discarded. `setup_cgroup` keeps its own check — it is the
    // entry the limits are enforced at — and this is the earlier copy of it.
    if let Some(gp) = &container.cgroup_parent {
        group_ceiling_files(gp, "0").map_err(Error::InvalidCgroupParent)?;
    }
    // `rshared` (bidirectional) mount propagation is a privilege, refused HERE —
    // before the rootfs is touched or a child cloned — rather than degraded to
    // `rslave` in silence (ADR-0093). It opens a peer group with the host's mount
    // tree, so a mount made inside the container shows up on the host; Kubernetes
    // requires `privileged` for `mountPropagation: Bidirectional`, and a rootless
    // engine cannot touch the host's peer groups however privileged the container
    // claims to be. `root_propagation` only turns the container root rec-SHARED
    // once this check has passed.
    if spec.mounts.iter().any(Mount::is_rshared)
        && !rshared_allowed(container.privileged, is_rootless())
    {
        let why = if is_rootless() {
            "this engine is rootless, so it has no privilege over the host's mount tree"
        } else {
            "this container is not privileged"
        };
        return Err(Error::BidirectionalNeedsPrivileged(format!(
            "mount propagation 'rshared' (bidirectional, Kubernetes \
             `mountPropagation: Bidirectional`) is refused: {why}. It would open a \
             peer group with the host's mount tree so a mount made inside the \
             container appears on the host, which needs a privileged container on \
             a rootful engine. Use 'rslave' for one-way host\u{2192}container \
             propagation, or run privileged on a rootful node."
        )));
    }
    // `--hostname` (CRI `PodSandboxConfig.hostname`) overrides the container's
    // name in the UTS namespace and in `/etc/hostname`+`/etc/hosts`; without it,
    // the name is used (historical behavior).
    let hostname = container
        .hostname
        .clone()
        .unwrap_or_else(|| container.name.clone());
    write_etc_files(
        rootfs,
        &hostname,
        spec.hosts_ip.as_deref(),
        spec.dns.as_deref(),
        // From the RECORD, not the invocation: that is what makes the entries
        // survive `stop`/`start` and `restart`, which rebuild the spec.
        spec.dns_config.as_ref(),
        &container.extra_hosts,
    );
    let argv = command_argv(&container.command)?;

    // The disk `--device-*` caps is the one this container writes to: its
    // directory in the store, which holds the writable `upper/` (or the flat
    // copy). Not `rootfs` itself — as root that is the overlay's `merged/`,
    // already mounted in the host's namespace here and anonymous to `stat`
    // (measured 2026-09-27: `merged` 0:161, `upper` 259:1). Only when asked:
    // nothing asked, nothing probed.
    let io_dev = container.io_max.as_ref().and_then(|_| {
        let rootfs = std::path::Path::new(rootfs);
        io_device_of(rootfs.parent().unwrap_or(rootfs))
    });
    let env = spawn_env(store, container);
    record_secret_versions(store, container);
    let mut inputs = InitInputs::gather(container, rootfs, spec, hostname, argv, env);
    // A policy restart (`replaces_record`) starts from the RECORD the
    // supervisor just reloaded; `spec` is the first start's, carried for the
    // life of the supervisor. Its mounts ignored every `update
    // --volume-add/-rm` since: a crash came back without the hot-added volume
    // (writes going to the rootfs) or with the removed one. The record's list
    // is the current truth.
    inputs.mounts = restart_mounts(replaces_record, &spec.mounts, &container.mounts);
    let detach = inputs.detach;

    // Console (pty): two callers, one mechanism.
    //  - `--privileged` detached with log (Kind nodes, systemd as PID 1): a real
    //    `/dev/console` whose output — the systemd boot state included — is
    //    captured in the log, so `docker logs -f` (= what Kind uses to detect
    //    readiness) sees it. The master becomes a LOG source.
    //  - a FOREGROUND `-t` run (`foreground_tty`): the same pty, but its master
    //    is pumped to the OPERATOR's stdio, not a log — so `isatty(1)` holds
    //    inside the container even when the operator's stdout is a pipe.
    // The non-tty, non-privileged path stays byte-for-byte identical (no pty).
    let foreground_tty = spec.tty && !detach;
    let console =
        console_wanted(inputs.privileged, detach, spec.log_path.is_some()) || foreground_tty;
    // Foreground capture (Docker/Podman parity): a run WITHOUT `-d` now logs
    // too. The pipes are opened exactly as in detached mode and the shim runs
    // in ECHO mode — file and terminal both. Before this, `container logs` on
    // a foreground container was ENOENT: nothing ever wrote the file. The
    // stderr pipe is opened here even outside CRI so the echo can keep the
    // streams apart (stderr→2); the FILE still merges them untagged, exactly
    // as `open_log_pipes`'s doc comment wants for the non-CRI format.
    let foreground_capture = !detach && !console && spec.log_path.is_some();
    let (log_pipe, log_err_pipe) = open_log_pipes(
        (detach || foreground_capture) && !console && spec.log_path.is_some(),
        // An attached client gets the two streams apart, whatever the file does.
        spec.log_cri || foreground_capture || spec.attach.is_some(),
    );
    // OCI inherited-fd stdio (`oci-runtime` start): open the `stdout-<uuid>`/
    // `stderr-<uuid>` files `create` resolved and hand their WRITE fds to the
    // child, which `dup2`s them onto 1/2 in `detach_stdio` — bypassing the log
    // shim entirely (they are plain files, not a pipe: nothing to read/rotate/
    // frame). The parent's own copies are closed right after the clone below.
    let oci_out_fd = spec.oci_stdout.as_deref().and_then(open_oci_stdio);
    let oci_err_fd = spec.oci_stderr.as_deref().and_then(open_oci_stdio);
    let console_sock = if console { open_console_sock() } else { None };
    // The attach endpoint belongs to the log shim, so it needs a log pipe to
    // read; a console's stdin is its pty. Bound before the clone: a client may
    // connect as soon as the start is reported.
    let (attach_listener, attach_stdin) = match &spec.attach {
        Some(a) if log_pipe.is_some() => {
            let dir = store.base().join("containers").join(&container.id);
            let l = attach::listen(&dir).map_err(|e| Error::Syscall {
                context: "attach endpoint",
                message: e.to_string(),
            })?;
            (Some(l), if a.stdin { open_pipe() } else { None })
        }
        _ => (None, None),
    };
    for fd in attach_stdin.into_iter().flat_map(|(r, w)| [r, w]) {
        // SAFETY: our own descriptor, just created. The container keeps only the
        // copy `dup2` puts on fd 0.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }

    let (flags, userns) = clone_flags(spec);
    let pipes = open_start_pipes(userns)?;
    // --secret-files: read and decrypted here, at the same point of the start it
    // always was — see `secret_file_pairs`.
    inputs.secret_files = secret_file_pairs(store, container);
    // --config-files: the cleartext sibling, read here the same way.
    inputs.config_files = config_file_pairs(store, container);
    let io = IoSpec {
        detach,
        stdin_open: spec.stdin_open,
        stdin_fd: attach_stdin.map(|(r, _)| r),
        // OCI inherited-fd stdio wins over the log pipe: the container writes
        // STRAIGHT to the `create` files (runc model). Otherwise the write end
        // of the logging-shim pipe, as before.
        log_fd: oci_out_fd.or_else(|| log_pipe.map(|(_, w)| w)),
        log_err_fd: oci_err_fd.or_else(|| log_err_pipe.map(|(_, w)| w)),
        sync: pipes.sync,
        console_sock,
        ready_w: Some(pipes.ready.1),
        exec_w: pipes.exec.map(|(_, w)| w),
        cg_sync: pipes.cg_sync,
    };
    // Pod PID sharing (`shareProcessNamespace`): enter the infra's PID namespace
    // HERE, in the parent, so the `clone` below is born inside it —
    // `setns(CLONE_NEWPID)` only moves FUTURE children, never the caller. The
    // guard restores our own PID namespace the instant the clone returns (success
    // or not), so the slirp hook, the log shim and the late-mount watcher we fork
    // afterwards stay in the host's PID namespace.
    // End of the pre-clone phase: everything above (etc files, `InitInputs::gather`
    // with its CStrings/mounts, pipes, console socket, secret/config resolution) is
    // the per-process setup Docker/Podman pay once in a resident daemon and the
    // daemonless delonix re-pays per `run`.
    spawn_profile::mark("pre_clone");
    let pidns_guard = enter_pod_pidns(spec)?;
    let cloned = clone_init(inputs, io, flags, &pipes);
    drop(pidns_guard);
    let pid = cloned?;
    // The `clone` returned: the child's namespaces (user/mount/pid/net/…) exist.
    spawn_profile::mark("clone");

    // CRITICAL ORDER: the user namespace handshake (releasing the child with the byte
    // "GO") MUST come BEFORE the console recv. In console mode the init only allocates the
    // pty and sends the master AFTER receiving the GO; if the parent blocked on recv_fd
    // before writing the GO, it would deadlock (parent waits for the master, child waits for the
    // GO). Hence: 1st userns, 2nd console+log_shim.
    //
    // Network already configured by the hook before the GO? (only on the userns/sync path)
    let handshaken = match pipes.sync {
        Some(sync) => {
            userns_handshake(container, pid, sync, spec, io_dev.as_deref())?;
            true
        }
        None => false,
    };

    // Log source: in console mode it is the pty MASTER (received from the init by
    // SCM_RIGHTS, ALREADY after the userns GO above); otherwise the READ end
    // of the stdout/stderr pipe.
    let log_src: Option<i32> = match console_sock {
        Some(sock) => receive_console_master(sock),
        None => log_pipe.map(|(r, _)| r),
    };
    // A foreground `-t` keeps the pty master as the OPERATOR's conduit (pumped
    // around `wait_foreground` below); every other start that has a `log_src`
    // feeds it to the log shim. `None` on the tty path means the init could not
    // allocate the pty — the foreground wait then runs with inherited stdio, as
    // it did before `-t`.
    let mut tty_shim_echoes = false;
    let tty_master = if foreground_tty {
        // With a log path, the pty master ALSO feeds a shim in echo mode: the
        // shim becomes the one reader of the master (output → terminal AND
        // log file), while this process keeps stdin→master, raw mode and
        // resize (`wait_foreground_tty`, which then must NOT read the master
        // itself — two readers would split the byte stream between them).
        // The shim gets its own dup: `start_log_shim` closes the fd it is
        // given on the parent side, and the master must survive for the
        // stdin pump and the final close.
        if let (Some(master), true) = (log_src, spec.log_path.is_some()) {
            // SAFETY: duplicating our own just-received master fd.
            let shim_src = unsafe { libc::dup(master) };
            if shim_src >= 0 {
                start_log_shim(
                    shim_src,
                    log_pipe,
                    log_err_pipe,
                    spec,
                    container,
                    true,
                    None,
                    pidfd_open(pid.as_raw()),
                );
                tty_shim_echoes = true;
            }
        }
        log_src
    } else {
        if let Some(src) = log_src {
            start_log_shim(
                src,
                log_pipe,
                log_err_pipe,
                spec,
                container,
                foreground_capture,
                attach_listener.as_ref().map(|l| (l, attach_stdin)),
                console_sock.and_then(|_| pidfd_open(pid.as_raw())),
            );
        }
        None
    };
    // The shim and the container hold their copies; a write end left here would
    // keep the container's stdin from ever ending.
    drop(attach_listener);
    for fd in attach_stdin.into_iter().flat_map(|(r, w)| [r, w]) {
        // SAFETY: our own copies, closed once and not used again.
        unsafe { libc::close(fd) };
    }
    // OCI inherited-fd stdio: no shim consumes these (they are files, not a
    // pipe), and the child already `dup2`'d them onto 1/2, so the parent closes
    // its own inherited copies here to avoid leaking a write handle to the
    // `stdout`/`stderr` files (which would also keep them from reaching EOF for
    // any reader). Guarded to the OCI path so the log-pipe fds, closed by
    // `start_log_shim`, are never double-closed.
    for fd in [oci_out_fd, oci_err_fd].into_iter().flatten() {
        // SAFETY: our own inherited copy of a file fd, unused in the parent.
        unsafe { libc::close(fd) };
    }

    mark_running(container, pid);
    // The cgroup stays HERE, ahead of the wait: it is what the container's
    // limits hang off, and every millisecond it is not in one is a millisecond
    // it runs uncapped. Mounting allocates nothing, so waiting first would buy
    // no safety and cost that.
    // Already done before the GO on the userns path (the rootless default). The
    // path without userns now has its OWN sync point — the `cg_sync` barrier the
    // child blocks on right before `execvp` — so this places it in the cgroup
    // (and runs the network hook) BEFORE releasing the entrypoint, the same
    // guarantee the userns handshake gives. The child is already past the console
    // `recv_fd` above (it sent the pty master before reaching the barrier), so
    // writing the GO here cannot deadlock.
    if !handshaken {
        place_without_userns(container, pid, spec, io_dev.as_deref(), pipes.cg_sync)?;
    }

    // Do not return until the child has finished shaping its mount namespace.
    // Everything above this line is unchanged on purpose: the userns handshake,
    // the console `recv_fd` and the log shim have an order the comments above
    // call CRITICAL, and this wait needs none of it — it only has to be the LAST
    // thing before the caller gets control.
    // SAFETY: the read end of the readiness pipe, ours alone from here on: every
    // early return below drops (closes) it, and a start that passed the ceiling
    // hands it to the late-mount watcher instead.
    let ready_r = unsafe { OwnedFd::from_raw_fd(pipes.ready.0) };
    let mounted = wait_for_mounts(ready_r.as_raw_fd(), &container.name);
    // The child has finished shaping its mount namespace — this window is where
    // the OVERLAY mount lives (rootless mounts it inside the child's mount ns,
    // `mount_overlay_if_marked`), plus `pivot_root` and the `/proc`,`/sys`,`/dev`
    // bind/tmpfs set. It is the parent's only view of that child-side cost.
    spawn_profile::mark("mounts");
    // Past the ceiling the process runs, but nobody has seen its root filesystem
    // in place: the record says so, and whatever enters it refuses until the
    // proof arrives (`require_mounted`). It used to be published as plain
    // `Running`, which a CRI `StartContainer` answered as success and an
    // `ExecSync` could then run on the host's filesystem (issue #793). Never a
    // failure: the container may well come up a moment later, and killing it
    // would turn a slow disk into a crash loop.
    container.mount_pending = mounted == MountWait::Unknown;
    refuse_failed_detached_start(container, pid, spec, pipes.exec, detach, &mounted)?;

    publish_or_discard(store, container, pid, replaces_record)?;
    if let Some(hook) = spec.on_published {
        hook();
    }
    // Startup is done: the process runs, is in its cgroup, its network is up and
    // its record is published. Emit the phase profile here — the `wait_foreground`
    // below is the WORKLOAD, not the start. `net` tags host vs isolated so the two
    // runs can be compared (the hook's presence is what drives the `net` phase).
    spawn_profile::flush(
        &container.name,
        if spec.on_started.is_some() || spec.new_netns {
            "isolated"
        } else {
            "host"
        },
    );
    if container.mount_pending {
        watch_late_mount(store, container, ready_r);
    } else {
        drop(ready_r);
    }

    if detach {
        return Ok(container.status.clone());
    }
    if let Some(master) = tty_master {
        return wait_foreground_tty(store, container, pid, master, tty_shim_echoes);
    }
    wait_foreground(store, container, pid)
}

/// Waits on a foreground `-t` container while pumping its pty master to the
/// operator's stdio in raw mode — the parent half of `setup_console`, modelled
/// on the interactive `exec -t` path (`exec_with`).
///
/// The master is sized to the operator's terminal, the operator's terminal goes
/// raw (a no-op when stdin is not a tty — e.g. `echo x | run -t`, which still
/// gets the pty for stdout), and two detached threads copy master→stdout and
/// stdin→master for the life of the process. On exit the terminal is restored
/// and the master closed. `wait_foreground` keeps doing the status recording;
/// this only wraps it in the pump.
fn wait_foreground_tty(
    store: &Store,
    container: &mut Container,
    pid: Pid,
    master: i32,
    output_via_shim: bool,
) -> Result<Status> {
    let follow = FollowWinsize::start(master);
    let saved = set_raw_mode();
    // `master` is an `i32` (Copy): each pump thread gets its own copy of the fd
    // number, both referring to the one master the parent closes once below.
    // With a log shim in echo mode the SHIM is the master's reader (terminal
    // and log file both); a second reader here would steal bytes from it, so
    // only stdin→pty is pumped then.
    if !output_via_shim {
        std::thread::spawn(move || pump_fd(master, 1)); // pty -> operator stdout
    }
    std::thread::spawn(move || pump_fd(0, master)); // operator stdin -> pty
    let r = wait_foreground(store, container, pid);
    drop(follow);
    restore_mode(saved);
    // SAFETY: the received master, closed exactly once after the process exited.
    // The pump threads read/write it until their syscall returns the EOF the
    // close-after-exit produces, then end; a late write races only to a closed
    // fd (harmless `EBADF`), never to a reused one, since nothing else opens in
    // between on this path.
    unsafe { libc::close(master) };
    r
}

/// The command as `execve` takes it. Refused before anything is cloned: a NUL
/// inside an argument cannot cross into a C string, and an empty command has
/// nothing to exec.
fn command_argv(command: &[String]) -> Result<Vec<CString>> {
    let argv: Vec<CString> = command
        .iter()
        .map(|a| {
            CString::new(a.as_str())
                .map_err(|_| Error::InvalidCommandArgv(format!("invalid argument: {a:?}")))
        })
        .collect::<Result<_>>()?;
    if argv.is_empty() {
        return Err(Error::EmptyCommand("empty command".into()));
    }
    Ok(argv)
}

/// The init's environment: the record's, plus the `--secret` values in env mode.
///
/// The values are resolved HERE, at spawn time, from the vault, and go straight
/// into the child's environment — they are NEVER written into `container.env`,
/// hence never into the record on disk.
///
/// **This is the fix for a confirmed credential leak.** The CLI used to do
/// `c.env.extend(sstore.resolve_env(&secrets))` before saving, so every value
/// a `kind: Secret` protected landed in CLEARTEXT in
/// `<root>/containers/<id>.json` and was printed verbatim by `container
/// inspect`/`describe` — while `secret inspect` carefully redacts the same
/// values and hides them behind `--reveal`. The vault encrypts at rest and the
/// first consumer undid it, permanently, in a plain file that outlives the
/// container. `--secret-files` never had the bug precisely because it resolved
/// at spawn time ([`secret_file_pairs`]); this makes the env path do the same,
/// so both modes now keep the plaintext to process memory only.
///
/// Resolving per spawn also means a rotated secret takes effect on the next
/// `start`, instead of the record pinning the value captured at create time.
fn spawn_env(store: &Store, container: &Container) -> Vec<String> {
    let mut env = container.env.clone();
    if !container.secret_files && !container.secrets.is_empty() {
        if let Ok(ss) = delonix_state::SecretStore::open(store.base()) {
            env.extend(container.vault_env(ss.resolve_env(&container.secrets)));
        }
    }
    // Configs: the cleartext sibling. In env mode they are resolved here too,
    // from the plaintext `ConfigStore`, and re-read per spawn so a changed config
    // takes effect on the next start. A config carries no secret, so (unlike a
    // secret) it is fine for its values to live in the record's env — they still
    // resolve fresh here rather than being pinned at create time.
    if !container.config_files && !container.configs.is_empty() {
        if let Ok(cs) = delonix_state::ConfigStore::open(store.base()) {
            env.extend(container.vault_env(cs.resolve_env(&container.configs)));
        }
    }
    env
}

/// Which VERSION of each secret this start read (`name=version`, names only —
/// never a value), so a rotation after the start can be told apart from a
/// container that already has it. Written with the record the spawn saves.
fn record_secret_versions(store: &Store, container: &mut Container) {
    if !container.secrets.is_empty() {
        if let Ok(ss) = delonix_state::SecretStore::open(store.base()) {
            let seen: Vec<String> = container
                .secrets
                .iter()
                .filter_map(|n| ss.load(n).ok().map(|s| format!("{n}={}", s.version.max(1))))
                .collect();
            container
                .annotations
                .insert("delonix.io/secret-versions".to_string(), seen.join(","));
        }
    }
}

/// `--secret-files`: reads+decrypts the values NOW (on the host, before the
/// child's pivot) to write them into an in-namespace tmpfs. Only names/root
/// touch outside memory; the values are captured (moved) into the clone's
/// closure = the child's memory.
fn secret_file_pairs(store: &Store, container: &Container) -> Vec<(String, String)> {
    if container.secret_files && !container.secrets.is_empty() {
        match delonix_state::SecretStore::open(store.base()) {
            Ok(ss) => {
                let mut map = std::collections::BTreeMap::new();
                for n in &container.secrets {
                    if let Ok(s) = ss.load(n) {
                        for (k, v) in s.data {
                            map.insert(k, v);
                        }
                    }
                }
                map.into_iter().collect()
            }
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    }
}

/// `--config-files`: reads the values NOW from the cleartext `ConfigStore`, to
/// write them into an in-namespace tmpfs at `/run/config`. The cleartext sibling
/// of [`secret_file_pairs`].
fn config_file_pairs(store: &Store, container: &Container) -> Vec<(String, String)> {
    if container.config_files && !container.configs.is_empty() {
        match delonix_state::ConfigStore::open(store.base()) {
            Ok(cs) => {
                let mut map = std::collections::BTreeMap::new();
                for n in &container.configs {
                    if let Ok(c) = cs.load(n) {
                        for (k, v) in c.data {
                            map.insert(k, v);
                        }
                    }
                }
                map.into_iter().collect()
            }
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    }
}

/// Everything the init reads that is not a descriptor, OWNED: the clone's
/// closure outlives every borrow `spawn` holds, so it takes this by move and
/// the child builds its [`ContainerInitSpec`] of borrows into it — no
/// allocation in the child (see the `main.rs` note on why it must not
/// allocate before `exec`).
///
/// Gathered from the record and the spec by [`InitInputs::gather`], which is
/// PURE: what the child will be confined by is a data test, not a live run.
struct InitInputs {
    rootfs: String,
    cid: String,
    hostname: String,
    argv: Vec<CString>,
    env: Vec<String>,
    workdir: Option<String>,
    run_uid: Option<u32>,
    run_gid: Option<u32>,
    group_add: Vec<u32>,
    ulimits: Vec<String>,
    sysctls: Vec<String>,
    oom_score_adj: Option<i32>,
    init: bool,
    umask: Option<u32>,
    cgroupns_host: bool,
    mounts: Vec<Mount>,
    read_only: bool,
    tmpfs: Vec<String>,
    devices: Vec<String>,
    /// Filled by [`secret_file_pairs`] just before the clone, where it always
    /// was read — not by `gather`, which touches no vault.
    secret_files: Vec<(String, String)>,
    /// Filled by [`config_file_pairs`] just before the clone — the cleartext
    /// sibling of `secret_files`, written into a tmpfs at `/run/config`.
    config_files: Vec<(String, String)>,
    caps: CapSets,
    apparmor: Option<String>,
    selinux: Option<String>,
    seccomp_unconfined: bool,
    seccomp_profile_json: Option<String>,
    seccomp_detect: bool,
    no_new_privs: bool,
    privileged: bool,
    masked_paths: Vec<String>,
    readonly_paths: Vec<String>,
    pod_infra_pid: Option<i32>,
    has_own_netns: bool,
    has_own_ipcns: bool,
    has_own_utsns: bool,
    host_pid: bool,
    inherit_userns: bool,
    node_cgroup: bool,
    node_limits: Vec<(&'static str, String)>,
    detach: bool,
}

impl InitInputs {
    fn gather(
        container: &Container,
        rootfs: &str,
        spec: &RunSpec<'_>,
        hostname: String,
        argv: Vec<CString>,
        env: Vec<String>,
    ) -> Self {
        // --privileged: keeps ALL caps + seccomp unconfined + cgroupns + /sys RW
        // (see setup_rootfs). Strictly gated — the non-privileged path is identical.
        let privileged = container.privileged;
        // Capabilities: `--privileged` keeps ALL caps (single-mask). An OCI
        // bundle that gave DISTINCT sets (`container.oci_caps`) installs them
        // verbatim — the only path that raises a non-empty ambient set. Everyone
        // else keeps the single-mask model derived from `cap_add`/`cap_drop`,
        // byte-for-byte as before.
        let caps = if privileged {
            CapSets::from_keep(all_caps_mask())
        } else if let Some(oc) = container.oci_caps.as_ref() {
            CapSets {
                bounding: mask_from_names(&oc.bounding),
                effective: mask_from_names(&oc.effective),
                permitted: mask_from_names(&oc.permitted),
                inheritable: mask_from_names(&oc.inheritable),
                ambient: mask_from_names(&oc.ambient),
            }
        } else {
            CapSets::from_keep(resolve_cap_keep(&container.cap_drop, &container.cap_add))
        };
        InitInputs {
            rootfs: rootfs.to_string(),
            // Container id: used for the Kind node's dedicated cgroup leaf.
            cid: container.id.clone(),
            hostname,
            argv,
            env,
            // image CWD (OCI WorkingDir) — captured for the child to `chdir` before the exec.
            workdir: container.workdir.clone(),
            run_uid: spec.run_uid,
            run_gid: spec.run_gid,
            group_add: container.group_add.clone(),
            ulimits: container.ulimits.clone(),
            sysctls: container.sysctls.clone(),
            oom_score_adj: container.oom_score_adj,
            init: container.init,
            umask: container.umask,
            cgroupns_host: container.cgroupns_host,
            mounts: spec.mounts.clone(),
            read_only: container.read_only,
            tmpfs: container.tmpfs.clone(),
            devices: container.devices.clone(),
            secret_files: Vec::new(),
            config_files: Vec::new(),
            caps,
            apparmor: spec.apparmor.clone(),
            selinux: spec.selinux.clone(),
            seccomp_unconfined: privileged || container.seccomp.as_deref() == Some("unconfined"),
            // The profile travels as its CONTENT, not its path: the file lives on the
            // host and the init runs after `pivot_root`, where that path no longer
            // resolves. Read once, in the parent, where it still exists.
            seccomp_profile_json: container.seccomp_profile.clone(),
            seccomp_detect: container.seccomp.as_deref() == Some("detect"),
            // Default ON — stricter than Docker/Podman, deliberately. See `no_new_privs`.
            no_new_privs: container.no_new_privs.unwrap_or(true),
            privileged,
            masked_paths: container.masked_paths.clone(),
            readonly_paths: container.readonly_paths.clone(),
            pod_infra_pid: spec.pod_infra_pid,
            // Same condition that decides whether `CLONE_NEWNET` is actually added
            // in `clone_flags` — the one place that knows whether this container
            // ends up with an EXCLUSIVE network namespace of its own, vs sharing
            // one (the real host's, under `--net host`, or the holder's under
            // rootless ingress). `apply_sysctls` needs this to know whether
            // `net.*` sysctls are safe.
            has_own_netns: spec.new_netns && !spec.inherit_userns,
            // Same condition `clone_flags` uses to add `CLONE_NEWIPC`: the
            // container owns its IPC namespace only when it neither shares the
            // host's (`--host-ipc`) nor joins a pod infra's (which it `setns`es
            // into). `apply_sysctls` needs this to know whether the IPC sysctls
            // are safe (else they hit the shared namespace — the host's).
            has_own_ipcns: !spec.host_ipc && spec.pod_infra_pid.is_none(),
            // Gates `sethostname`: set the hostname UNLESS `--uts host` (the UTS
            // ns is the host's and must not be renamed). A pod member keeps
            // setting it (it shares the pod's UTS, the historic behaviour) — only
            // `--uts host` suppresses it.
            has_own_utsns: !spec.uts_host,
            host_pid: spec.host_pid,
            inherit_userns: spec.inherit_userns,
            node_cgroup: is_kind_node(privileged, &container.labels),
            node_limits: if is_kind_node(privileged, &container.labels) {
                node_limit_files(container)
            } else {
                Vec::new()
            },
            detach: spec.detach,
        }
    }

    /// The child's view of these inputs, plus the descriptors that tie it back
    /// to the parent. Borrows only — called in the child.
    fn init_spec(&self, io: IoSpec) -> ContainerInitSpec<'_> {
        ContainerInitSpec {
            rootfs: &self.rootfs,
            cid: &self.cid,
            node_limits: &self.node_limits,
            process: ProcessSpec {
                hostname: &self.hostname,
                argv: &self.argv,
                env: &self.env,
                workdir: self.workdir.as_deref(),
                run_uid: self.run_uid,
                run_gid: self.run_gid,
                group_add: &self.group_add,
                ulimits: &self.ulimits,
                sysctls: &self.sysctls,
                oom_score_adj: self.oom_score_adj,
                init: self.init,
                umask: self.umask,
            },
            filesystem: FilesystemSpec {
                mounts: &self.mounts,
                read_only: self.read_only,
                tmpfs: &self.tmpfs,
                devices: &self.devices,
                secret_files: &self.secret_files,
                config_files: &self.config_files,
            },
            security: SecuritySpec {
                caps: self.caps,
                apparmor: self.apparmor.as_deref(),
                selinux: self.selinux.as_deref(),
                seccomp_unconfined: self.seccomp_unconfined,
                seccomp_profile_json: self.seccomp_profile_json.as_deref(),
                seccomp_detect: self.seccomp_detect,
                no_new_privs: self.no_new_privs,
                privileged: self.privileged,
                masked_paths: &self.masked_paths,
                readonly_paths: &self.readonly_paths,
                // KRN-0004 fatia 1: Landlock rides on `--read-only` — a container
                // that already froze its rootfs gets FS confinement reinforced in
                // the kernel. Never on a privileged container (it opted out of the
                // confinement block below). Fatia 2: a dedicated opt-in.
                landlock: self.read_only && !self.privileged,
            },
            namespaces: NamespaceSpec {
                pod_infra_pid: self.pod_infra_pid,
                has_own_netns: self.has_own_netns,
                has_own_ipcns: self.has_own_ipcns,
                has_own_utsns: self.has_own_utsns,
                host_pid: self.host_pid,
                inherit_userns: self.inherit_userns,
                node_cgroup: self.node_cgroup,
                cgroupns_host: self.cgroupns_host,
            },
            io,
        }
    }
}

/// The cgroup files a Kind node's record asks for. A value the kernel would not
/// read is left out: `setup_cgroup` has refused it by then.
fn node_limit_files(c: &Container) -> Vec<(&'static str, String)> {
    let mut files = vec![
        ("pids.max", pids_max_write_value(c.pids_max.as_deref())),
        ("memory.oom.group", "0".to_string()),
    ];
    if let Some(memory) = mem_limit_write_value(&c.memory_max) {
        files.push((
            "memory.swap.max",
            swap_max_write_value(&c.memory_max, c.memory_swap.as_deref()),
        ));
        files.push(("memory.max", memory));
    }
    if let Some(cpu) = try_cpu_max_value(&c.cpus) {
        files.push(("cpu.max", cpu));
    }
    files
}

/// KIND node (label `io.x-k8s.kind.*`): only these get the dedicated cgroup-ns —
/// a normal `--privileged` container keeps its cgroup hierarchy intact.
fn is_kind_node(privileged: bool, labels: &BTreeMap<String, String>) -> bool {
    privileged && labels.keys().any(|k| k.starts_with("io.x-k8s.kind"))
}

/// Console (pty) for PID 1 — see the caller in [`spawn`].
fn console_wanted(privileged: bool, detach: bool, has_log_path: bool) -> bool {
    privileged && detach && has_log_path
}

/// A plain `pipe(2)`, `(read, write)`, or `None` when the kernel refused one.
fn open_pipe() -> PipePair {
    let mut fds = [0i32; 2];
    // SAFETY: pipe() fills 2 fds.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
        Some((fds[0], fds[1]))
    } else {
        None
    }
}

/// A `(read, write)` pipe, or `None` when the kernel refused one or none was wanted.
type PipePair = Option<(i32, i32)>;

/// Opens an **OCI inherited-fd stdio** target for writing (append): the file
/// `oci-runtime create` resolved behind its fd 1 / fd 2. Returned fd is handed
/// to the child (via [`IoSpec`]), which `dup2`s it onto its own stdout/stderr.
///
/// `O_APPEND` so stdout and stderr both grow a file the suite created empty,
/// without either truncating the other's tail on a shared target; `O_CLOEXEC`
/// keeps the raw high fd out of the container's `execve` (it survives only as
/// the `dup2`'d fd 1/2, which carry no close-on-exec). The file already exists
/// (the suite opens it `O_CREAT|O_EXCL`, a shell `>` truncates it first), so no
/// `O_CREAT`; a vanished file yields `None` → the caller falls back to the
/// historical `/dev/null` detach.
fn open_oci_stdio(path: &str) -> Option<i32> {
    let cpath = std::ffi::CString::new(path).ok()?;
    // SAFETY: opening a caller-resolved path with a fixed, benign flag set.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_WRONLY | libc::O_APPEND | libc::O_CLOEXEC,
        )
    };
    (fd >= 0).then_some(fd)
}

/// The pipes the log shim reads: stdout always, stderr only in CRI mode.
///
/// Logging shim: in detached, the container's stdout/stderr go through a pipe to
/// a `log_shim` process that writes to `log_path` WITH size-based rotation. In
/// console mode the "pipe" is instead the MASTER of the pty (received from the
/// container), so no pipe is created — the caller passes `wanted = false`.
///
/// The SECOND pipe, for stderr, exists ONLY in CRI mode. The CRI log line carries
/// a stream tag (`<ts> stdout|stderr F <line>`) and the kubelet — and `critest` —
/// read it; with a single pipe every line was emitted as `stdout`, including a
/// `touch: ...: Read-only file system` that is stderr by definition. Two specs
/// failed on exactly that, and the cause looked like a missing security feature
/// rather than a mislabelled stream. The non-CRI format has no tag, so splitting
/// there would only interleave the two streams worse. That path stays
/// byte-for-byte as it was.
///
/// The READ ends are the shim's alone, and the shim is a `fork` that never
/// execs. Close-on-exec keeps them out of everything that does exec while this
/// start holds them — the container's own command had one as a stray fd 3.
fn open_log_pipes(wanted: bool, log_cri: bool) -> (PipePair, PipePair) {
    let log_pipe = if wanted { open_pipe() } else { None };
    if let Some((r, _)) = log_pipe {
        // SAFETY: our own descriptor, just created.
        unsafe { libc::fcntl(r, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let log_err_pipe = if log_pipe.is_some() && log_cri {
        open_pipe()
    } else {
        None
    };
    if let Some((r, _)) = log_err_pipe {
        // SAFETY: our own descriptor, just created; see the stdout pipe above.
        unsafe { libc::fcntl(r, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    (log_pipe, log_err_pipe)
}

/// Socketpair of the *console socket* (runc): the init allocates the pty in the
/// container's devpts and returns the master through here. `(parent, child)`;
/// the child inherits both in the clone and closes the parent's (see
/// `setup_console`).
fn open_console_sock() -> Option<(i32, i32)> {
    let mut sv = [0i32; 2];
    // SAFETY: socketpair() fills 2 fds (AF_UNIX/SOCK_DGRAM, as in `exec`).
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, sv.as_mut_ptr()) } == 0 {
        Some((sv[0], sv[1]))
    } else {
        None
    }
}

/// The namespaces the child is cloned into, and whether one of them is a new
/// user namespace (which is what decides the uid-map handshake). PURE.
///
/// Isolation by default: mount, PID, UTS and **IPC** (System V/POSIX). The isolated
/// IPC prevents a container from seeing/altering the host's shared memory and message
/// queues (like Docker). `--host-pid`/`--host-ipc` (and the CRI
/// `namespace_options: NODE`) waive that isolation.
/// Pod IPC/UTS sharing: a pod member does NOT create its own IPC/UTS — it will
/// `setns` into the infra container's (in `container_init`), so the pod shares
/// System V/POSIX IPC and the UTS/hostname. (PID stays isolated here; sharing
/// it is `shareProcessNamespace`, handled separately.)
///
/// --privileged gets its own cgroup namespace (the systemd inside the container sees
/// its cgroup as root and can delegate sub-cgroups) — but NOT from here: the
/// `container_init` does `unshare(CLONE_NEWCGROUP)` AFTER moving to a
/// dedicated leaf `dlx-<id>` (see `setup_node_cgroup_ns`), so that the node's
/// cgroup-ns root is EMPTY (the no-internal-processes rule the kubelet
/// requires) — instead of anchoring in the cgroup-scope shared with `kind`.
fn clone_flags(spec: &RunSpec<'_>) -> (CloneFlags, bool) {
    let join_pod = spec.pod_infra_pid.is_some();
    // Pod PID sharing: the member is cloned straight into the infra's PID
    // namespace (the parent `setns`es there just before the `clone`, see
    // `spawn`), so it must NOT be given a fresh one here. TWO sources: the native
    // `--pod` pair (`pod_infra_pid` + `pod_shared_pid`, which also carries IPC/UTS),
    // or the root single-pass pause anchor (`pod_pidns_pid`, PID only — ADR-0092).
    let share_pod_pid = join_pod && spec.pod_shared_pid;
    let join_pidns = share_pod_pid || spec.pod_pidns_pid.is_some();
    let mut flags = CloneFlags::CLONE_NEWNS;
    if !join_pod && !spec.uts_host {
        flags |= CloneFlags::CLONE_NEWUTS;
    }
    if !spec.host_pid && !join_pidns {
        flags |= CloneFlags::CLONE_NEWPID;
    }
    if !spec.host_ipc && !join_pod {
        flags |= CloneFlags::CLONE_NEWIPC;
    }
    // Rootless ingress: we inherit the holder's netns + userns (we are already there via
    // nsenter), so we do NOT create our own. Only the mount/pid/ipc/uts ones.
    if spec.new_netns && !spec.inherit_userns {
        flags |= CloneFlags::CLONE_NEWNET;
    }
    let userns = spec.userns && !spec.inherit_userns;
    if userns {
        flags |= CloneFlags::CLONE_NEWUSER;
    }
    (flags, userns)
}

/// The three pipes between the parent and the child it is about to clone.
struct StartPipes {
    /// The userns handshake: the child waits on it for the parent to map the
    /// uid/gid. Only with a new user namespace.
    sync: Option<(i32, i32)>,
    /// READINESS pipe — the child's proof that the mount namespace is finished.
    /// See the `ready_w` write in `container_init` for the defect this closes.
    /// `O_CLOEXEC` on BOTH ends is load-bearing on the write side: it is what
    /// turns "the init died, or reached `execvp` without writing" into an EOF the
    /// parent can act on instead of a wait with no end.
    ready: (i32, i32),
    /// EXEC pipe — the child's proof that its command really started. Written only
    /// when the `execvp` fails; a successful one closes the CLOEXEC write end with
    /// nothing in it, so the parent reads EOF.
    exec: Option<(i32, i32)>,
    /// CGROUP-PLACEMENT barrier — the non-userns twin of `sync`. Present only
    /// WITHOUT a new user namespace (the path that goes through
    /// `place_without_userns`): the child blocks on it before `execvp` until the
    /// parent has written it into the resource-limited leaf. Like `sync`, it must
    /// survive the clone, so NO `O_CLOEXEC`. `None` on the userns path, whose
    /// `sync` already carries the GO after `setup_cgroup`.
    cg_sync: Option<(i32, i32)>,
}

/// Opens the [`StartPipes`], in the order they always were: sync, readiness,
/// exec. A sync or readiness pipe the kernel refuses fails the start (closing
/// what was already opened); a missing exec pipe only loses the exec check.
fn open_start_pipes(userns: bool) -> Result<StartPipes> {
    let sync = if userns {
        let mut fds = [0i32; 2];
        // SAFETY: pipe() fills the 2-fd array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(Error::Syscall {
                context: "pipe",
                message: "failed to create pipe".into(),
            });
        }
        Some((fds[0], fds[1]))
    } else {
        None
    };
    let ready = {
        let mut fds = [0i32; 2];
        // SAFETY: pipe2() fills the 2-fd array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            if let Some((r, w)) = sync {
                // SAFETY: our own fds, not handed to anyone yet.
                unsafe {
                    libc::close(r);
                    libc::close(w);
                }
            }
            return Err(Error::Syscall {
                context: "pipe",
                message: "failed to create the readiness pipe".into(),
            });
        }
        (fds[0], fds[1])
    };
    let exec = {
        let mut fds = [0i32; 2];
        // SAFETY: pipe2() fills the 2-fd array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            None
        } else {
            Some((fds[0], fds[1]))
        }
    };
    // The cgroup-placement barrier is the userns `sync`'s counterpart: it exists
    // on the path WITHOUT a new user namespace (where `sync` is `None` and the
    // child would otherwise `execvp` before the parent's `cgroup.procs` write).
    // Plain `pipe` (no `O_CLOEXEC`): the child keeps it across the clone and reads
    // the GO on it before the exec. A failure here only loses the barrier (the
    // historical race), never the start.
    let cg_sync = if userns {
        None
    } else {
        let mut fds = [0i32; 2];
        // SAFETY: pipe() fills the 2-fd array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            None
        } else {
            Some((fds[0], fds[1]))
        }
    };
    Ok(StartPipes {
        sync,
        ready,
        exec,
        cg_sync,
    })
}

/// `clone`s the init with `inputs` moved into it, and drops the parent's copy
/// of the write ends the child alone must hold.
///
/// The parent drops the readiness WRITE end unconditionally: while it holds a
/// copy, the pipe never reaches EOF, so a child that dies before signalling
/// would leave the read in [`wait_for_mounts`] waiting forever. On a failed
/// `clone` both ends go, or the error path would leak a pair of fds per attempt.
/// Restores, on drop, the PID namespace the parent creates children in — the
/// other half of [`enter_pod_pidns`]. It holds an fd to the parent's OWN PID
/// namespace and `setns`es back to it, which resets the children-namespace
/// WITHOUT moving the parent (it never left: `setns(CLONE_NEWPID)` changes only
/// the namespace of future children). Best-effort: a failed restore would only
/// mean the parent's next fork lands in the infra's PID namespace, and the only
/// forks left in `spawn` by then (log shim, late-mount watcher, slirp hook) are
/// harmless there — but it has never been observed to fail.
struct PidnsGuard(OwnedFd);

impl Drop for PidnsGuard {
    fn drop(&mut self) {
        let _ = setns(self.0.as_fd(), CloneFlags::CLONE_NEWPID);
    }
}

/// Enters the pod infra's PID namespace for the NEXT child — the shared-PID
/// (`shareProcessNamespace`) half the PID namespace needs that IPC/UTS do not:
/// a process cannot `setns` ITSELF into a PID namespace (that only moves its
/// future children), so the join has to happen in the parent, right before the
/// `clone`. `Ok(None)` when nothing was asked (the common case); `Ok(Some)`
/// after a successful `setns`, the guard restoring the parent's own namespace on
/// drop. Privilege comes from the holder's user namespace (the `--pod`
/// re-exec), which owns the infra's PID namespace — the same reason the IPC/UTS
/// `setns` in `container_init` works.
fn enter_pod_pidns(spec: &RunSpec<'_>) -> Result<Option<PidnsGuard>> {
    // The PID namespace to join: the root single-pass pause anchor (ADR-0092) takes
    // precedence; otherwise the native `--pod` pair. Root `setns(CLONE_NEWPID)` into
    // the anchor needs no holder user namespace — that privilege question is the
    // caller's (the CRI only sets `pod_pidns_pid` on the rootful path).
    let target = spec.pod_pidns_pid.or(if spec.pod_shared_pid {
        spec.pod_infra_pid
    } else {
        None
    });
    let Some(infra) = target else {
        return Ok(None);
    };
    // Our OWN PID namespace first, opened before the `setns` so the restore
    // cannot fail to find it.
    let own = open(
        "/proc/self/ns/pid",
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(syserr("open /proc/self/ns/pid"))?;
    // SAFETY: a valid fd just returned by `open`.
    let own = unsafe { OwnedFd::from_raw_fd(own) };
    let path = format!("/proc/{infra}/ns/pid");
    let target = open(
        path.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(syserr("open pod infra pid ns"))?;
    // SAFETY: a valid fd just returned by `open`.
    let target = unsafe { OwnedFd::from_raw_fd(target) };
    setns(target, CloneFlags::CLONE_NEWPID).map_err(syserr("setns pod pid ns"))?;
    Ok(Some(PidnsGuard(own)))
}

fn clone_init(
    inputs: InitInputs,
    io: IoSpec,
    flags: CloneFlags,
    pipes: &StartPipes,
) -> Result<Pid> {
    let mut stack = vec![0u8; 1024 * 1024];
    let cb = Box::new(move || container_init(inputs.init_spec(io)));
    // SAFETY: single-threaded; the child mounts the container and does `exec`.
    let cloned = unsafe { clone(cb, &mut stack, flags, Some(Signal::SIGCHLD as i32)) };
    // SAFETY: our own end; the child got its copy through the `clone`.
    unsafe { libc::close(pipes.ready.1) };
    if let Some((_, w)) = pipes.exec {
        // SAFETY: our own end; the child got its copy through the `clone`.
        unsafe { libc::close(w) };
    }
    match cloned {
        Ok(p) => Ok(p),
        Err(e) => {
            // SAFETY: nothing else refers to the read end once there is no child.
            unsafe { libc::close(pipes.ready.0) };
            if let Some((r, _)) = pipes.exec {
                // SAFETY: as above.
                unsafe { libc::close(r) };
            }
            if let Some((r, w)) = pipes.cg_sync {
                // SAFETY: no child was created, so both ends of the cgroup barrier
                // are ours alone; closing them avoids leaking a pair per failed clone.
                unsafe {
                    libc::close(r);
                    libc::close(w);
                }
            }
            Err(syserr("clone")(e))
        }
    }
}

/// User namespace: the parent maps the uid/gid, places the child in its cgroup,
/// runs the network hook and only THEN releases it via the pipe. `Ok` means all
/// four happened; on any failure the child is discarded ([`discard_child`]).
fn userns_handshake(
    container: &mut Container,
    pid: Pid,
    sync: (i32, i32),
    spec: &RunSpec<'_>,
    io_dev: Option<&str>,
) -> Result<()> {
    let (r, w) = sync;
    // SAFETY: the parent closes the read and uses the write to release the child.
    unsafe {
        libc::close(r);
    }
    // Subuid map (range) by default in rootless when there are helpers
    // `newuidmap`/`newgidmap` + /etc/subuid: besides allowing the image's USER≠0,
    // it lets the entrypoints that `chown` to service uids work —
    // e.g.: nginx chowns the caches to uid 101; with a single-uid map that
    // gave `chown(...) failed (22: Invalid argument)` and the container exited. Without the
    // helpers, it keeps the single-uid map (historical behavior). Does not affect
    // ingress containers (they inherit the holder's userns).
    let want_range = spec.run_uid.map(|u| u != 0).unwrap_or(false) || have_subid_helpers();
    if let Err(e) = write_userns_maps(pid.as_raw(), want_range) {
        // SAFETY: `w` is the write end of the userns sync pipe, closed once; the child is
        // killed right after, so nothing writes to it later.
        unsafe {
            libc::close(w);
        }
        discard_child(container, pid);
        return Err(e);
    }
    // NETWORK BEFORE THE GO (critical order): the child is still BLOCKED waiting
    // for this byte, so it is here — and only here — that we can guarantee the
    // network is ready BEFORE the entrypoint runs. With the hook after the GO
    // there was a real race: `slirp4netns` configures `tap0` from the PARENT
    // while the child is already running, and an entrypoint that reads the IP ONCE at
    // startup (e.g. that of `kindest/node`: "detected IPv4 address:") saw it
    // EMPTY and the node died. Docker/podman also only start the process with the
    // network already up. Without userns (sync=None) there is no blocking point: the
    // hook runs in `place_without_userns`, as before (the race remains, but that path
    // is not the rootless/Kind one).
    // CGROUP BEFORE THE GO (critical order) — same reason as the network
    // right below, and it was missing for exactly the same class of race.
    //
    // A cgroup v2 migration moves ONE process, never its descendants. With
    // this write after the GO, the entrypoint was already running: anything
    // it forked in that window stayed in the CALLER's cgroup — outside the
    // leaf, outside `dlx-containers`, and therefore outside both the
    // per-container ceiling and the aggregate one that protects the host.
    // The window lasts milliseconds; the consequence is PERMANENT, because
    // nothing ever moves those descendants back.
    //
    // Measured before this fix, with `-m 64M`: allocating 256 MiB in PID 1
    // was killed (rc=137, correct), and the SAME allocation in a forked
    // child returned 0 — three times out of three; at 2 GiB it also
    // returned 0, i.e. 32x the ceiling. The children showed up in the
    // invoking shell's `cgroup.procs`. Registered as ACH-016 in
    // `scripts/e2e.sh`, which fails on it until this lands.
    if let Err(e) = setup_cgroup(container, pid.as_raw(), io_dev) {
        // SAFETY: same teardown as the userns-map failure just above.
        unsafe {
            libc::close(w);
        }
        discard_child(container, pid);
        return Err(e);
    }
    // The command is still held back, so nothing has been killed yet. By pid: the
    // record does not name the process at this point on every path.
    container.oom_kills_at_start = cgroup_of_pid(pid.as_raw()).and_then(|g| oom_kill_count(&g));
    spawn_profile::mark("cgroup");
    let net_err = spec.on_started.and_then(|hook| hook(pid.as_raw()).err());
    // Network hook (CNI/slirp). `None` for `--net host` — the phase is then ~0,
    // which is exactly the host-vs-isolated split `docs/measured-comparison.md` asks
    // to measure separately.
    spawn_profile::mark("net");
    // SAFETY: writes 1 byte (the "you may proceed") and closes the write.
    unsafe {
        let go = [1u8; 1];
        let _ = libc::write(w, go.as_ptr() as *const libc::c_void, 1);
        libc::close(w);
    }
    if let Some(e) = net_err {
        discard_child(container, pid);
        return Err(e);
    }
    Ok(())
}

/// Receives the pty master the init allocated, over the console socketpair.
/// Called AFTER the userns «GO» — see the CRITICAL ORDER note in [`spawn`].
/// `None` if the init could not allocate the pty (falls through without log,
/// without blocking).
fn receive_console_master((csp, csc): (i32, i32)) -> Option<i32> {
    // SAFETY: the parent drops the child's end and receives the master from the init.
    unsafe { libc::close(csc) };
    // Receive timeout: if the init DIES before sending the pty master
    // (e.g. the kindest/node entrypoint aborts early) and a reparented grandchild
    // holds the socketpair end, the `recvmsg` would block FOREVER — the
    // `run` would hang without log nor exit. With SO_RCVTIMEO, after 10s
    // it gives up (None → no log, but the container proceeds and the status reconciles).
    // SAFETY: `csp` is our end of the console socketpair; `tv` is a live `timeval` and the
    // length passed is its exact size.
    unsafe {
        let tv = libc::timeval {
            tv_sec: 10,
            tv_usec: 0,
        };
        libc::setsockopt(
            csp,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    let m = recv_fd(csp);
    // SAFETY: `csp` is ours and closed once, after `recv_fd` returned; the received master
    // is a separate fd.
    unsafe { libc::close(csp) };
    m
}

/// Starts the logging shim (reads the pipe/master, writes the log with
/// rotation), then drops the parent's ends. Reparented to the init when
/// `delonix run` finishes; dies when the container closes the source, or, for a
/// console, when its init exits (`console_init`, see [`ConsoleHold`]).
#[allow(clippy::too_many_arguments)]
fn start_log_shim(
    src: i32,
    log_pipe: PipePair,
    log_err_pipe: PipePair,
    spec: &RunSpec<'_>,
    container: &Container,
    echo: bool,
    attach: Option<(&std::os::unix::net::UnixListener, PipePair)>,
    console_init: Option<OwnedFd>,
) {
    let lp = spec.log_path.clone().unwrap_or_default();
    let driver = container.log_driver.clone().unwrap_or_default();
    let tag = format!("delonix/{}", container.name);
    // SAFETY: fork of a single-threaded process; the child-shim only does I/O and _exit.
    if let Ok(ForkResult::Child) = unsafe { fork() } {
        // Drops the WRITE end of the pipe (if it exists) — only the container keeps it.
        if let Some((_, logw)) = log_pipe {
            // SAFETY: in the forked shim child: `logw` is the write end of a pipe created
            // by `spawn`; the child's copy is closed once so that only the container
            // keeps it open.
            unsafe { libc::close(logw) };
        }
        if let Some((_, errw)) = log_err_pipe {
            // SAFETY: in the forked shim child: `errw` is the write end of a pipe created
            // by `spawn`; the child's copy is closed once so that only the container
            // keeps it open.
            unsafe { libc::close(errw) };
        }
        // This shim never execs — it just loops copying `src` to the log file for as
        // long as the container lives — so CLOEXEC never takes effect for it: every
        // OTHER fd the caller had open at fork time (e.g. a long-lived server's OTHER
        // live connections, its listening socket, epoll/eventfd) would otherwise stay
        // open here for the container's whole life, keeping those connections from
        // ever reaching EOF on the peer's side even after the caller itself is done
        // with them. Close everything except `src` before doing anything else —
        // `close_range` is a raw syscall (no allocation), the safe choice this soon
        // after forking a process that may have other threads.
        // Keep BOTH read ends (stdout and, in CRI mode, stderr) — close
        // everything else. They are not adjacent, so the ranges are computed
        // from the sorted pair rather than assumed contiguous.
        let mut keep: Vec<u32> = vec![src as u32];
        if let Some((r, _)) = log_err_pipe {
            keep.push(r as u32);
        }
        if let Some((l, stdin)) = attach {
            keep.push(l.as_raw_fd() as u32);
            // The write end only: with the read one here too, a container that
            // closed its stdin would never be noticed.
            keep.extend(stdin.map(|(_, w)| w as u32));
        }
        keep.extend(console_init.as_ref().map(|fd| fd.as_raw_fd() as u32));
        keep.sort_unstable();
        // SAFETY: in the forked shim child, which never returns (it ends in `log_shim`,
        // then `_exit`): no Rust object here owns the fds being closed, so none is closed
        // twice by a destructor; `keep` is excluded from every range.
        unsafe {
            let mut lo = 3u32;
            for k in &keep {
                if *k > lo {
                    close_range_raw(lo, k - 1);
                }
                lo = k + 1;
            }
            close_range_raw(lo, u32::MAX);
        }
        // The shim outlives `delonix run` (it lives as long as the container lives).
        // It must DROP the stdio inherited from the parent — otherwise a caller that captures
        // the stdout of `run -d` (the Docker shim, `$(...)`, CI/scripts) stays
        // blocked waiting for EOF until the container dies. setsid + /dev/null
        // detach it completely; the shim writes to its own log file.
        // SAFETY: in the forked shim child: `setsid` has no preconditions, `/dev/null` is a
        // static C string, and the fd is checked before `dup2` onto 0/1/2 and closed once.
        unsafe {
            libc::setsid();
            let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
            if null >= 0 {
                libc::dup2(null, 0);
                // Echo mode (a FOREGROUND run): stdout/stderr stay the
                // operator's terminal — echoing is the whole point, and the
                // EOF-holding concern above is the wanted semantic there (the
                // operator is watching until the container exits anyway).
                if !echo {
                    libc::dup2(null, 1);
                    libc::dup2(null, 2);
                }
                if null > 2 {
                    libc::close(null);
                }
            }
        }
        let hub = attach.map(|(l, stdin)| {
            // SAFETY: this process never returns and `spawn`'s owners of these
            // descriptors never run here, so each has this one owner.
            unsafe {
                attach::Hub::new(
                    FromRawFd::from_raw_fd(l.as_raw_fd()),
                    stdin.map(|(_, w)| OwnedFd::from_raw_fd(w)),
                    spec.attach.as_ref().is_some_and(|a| a.stdin_once),
                )
            }
        });
        log_shim(
            src,
            log_err_pipe.map(|(r, _)| r),
            lp,
            MAX_LOG_BYTES,
            driver,
            tag,
            spec.log_cri,
            echo,
            hub,
            console_init.and_then(|init| ConsoleHold::open(src, init)),
        ); // does not return (the parent does not wait)
    }
    // The parent drops the ends: only the container (the source, via fd 1/2 or the pty
    // slave) and the shim (src) keep them. When the container dies, the shim sees EOF/EIO.
    // SAFETY: parent side: the shim and the container hold their own copies; ours is closed
    // once and never used again.
    unsafe { libc::close(src) };
    if let Some((_, logw)) = log_pipe {
        // SAFETY: parent side: the shim and the container hold their own copies; ours is
        // closed once and never used again.
        unsafe { libc::close(logw) };
    }
    // Both ends of the stderr pipe: the read one belongs to the shim now, the
    // write one to the container. A copy left open here would keep the shim
    // from ever seeing EOF, so it would outlive the container forever.
    if let Some((r, w)) = log_err_pipe {
        // SAFETY: parent side: the shim owns its copy of the read end and the container its
        // copy of the write end; ours are closed once.
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }
}

/// The in-memory record of this incarnation — not yet published: see
/// [`publish_or_discard`] for why the store only learns it after the mount wait.
fn mark_running(container: &mut Container, pid: Pid) {
    container.pid = Some(pid.as_raw());
    container.pid_starttime = proc_starttime(pid.as_raw());
    container.status = Status::Running;
    // A fresh, successful start makes any earlier crash diagnosis stale — clear it so
    // `describe`/`ls` don't keep pointing at a cause that no longer applies.
    container.crash_reason = None;
    container.crashed_at = None;
}

/// The cgroup and the network hook for a child cloned WITHOUT a user namespace,
/// which has no sync point to block it on: it is already running here.
fn place_without_userns(
    container: &mut Container,
    pid: Pid,
    spec: &RunSpec<'_>,
    io_dev: Option<&str>,
    cg_sync: Option<(i32, i32)>,
) -> Result<()> {
    // The child is BLOCKED on the cgroup barrier right before its `execvp` (see
    // `cg_sync` in `container_init`), so — unlike before — it has NOT faulted its
    // workload memory yet. We own the write end and close the read end we do not
    // use; a failure below SIGKILLs the child via `discard_child` and then frees
    // both ends.
    if let Some((r, _)) = cg_sync {
        // SAFETY: our copy of the child's read end; the child holds its own.
        unsafe { libc::close(r) };
    }
    let release = |cg_sync: Option<(i32, i32)>| {
        if let Some((_, w)) = cg_sync {
            // SAFETY: our end of the barrier; write the 1-byte GO and close it,
            // exactly as the userns path releases the child with its `sync` byte.
            unsafe {
                let go = [1u8; 1];
                let _ = libc::write(w, go.as_ptr() as *const libc::c_void, 1);
                libc::close(w);
            }
        }
    };
    let abort = |cg_sync: Option<(i32, i32)>| {
        if let Some((_, w)) = cg_sync {
            // SAFETY: the child is being SIGKILLed; closing the write end also
            // unblocks any read still pending (EOF) and frees our end.
            unsafe { libc::close(w) };
        }
    };
    // A cgroup that could not be set up must not leave the container running: it is
    // one GO away from `execve` here, outside every ceiling, and still holding the
    // descriptors its caller waits on — a `run -d` hung forever on exactly this
    // (measured 2026-09-15, a cgroupfs pod parent with no controllers enabled). Same
    // teardown the userns path already does.
    if let Err(e) = setup_cgroup(container, pid.as_raw(), io_dev) {
        discard_child(container, pid);
        abort(cg_sync);
        return Err(e);
    }
    // The command is still held back, so nothing has been killed yet. By pid: the
    // record does not name the process at this point on every path.
    container.oom_kills_at_start = cgroup_of_pid(pid.as_raw()).and_then(|g| oom_kill_count(&g));
    spawn_profile::mark("cgroup");
    // Configures the network (or other startup) BEFORE releasing the child — with
    // the barrier in place, the hook now runs with the entrypoint STILL stopped, so
    // the network is ready before it starts, the same guarantee the userns path had.
    if let Some(hook) = spec.on_started {
        if let Err(e) = hook(pid.as_raw()) {
            discard_child(container, pid);
            abort(cg_sync);
            return Err(e);
        }
    }
    spawn_profile::mark("net");
    // In the leaf, network up: release the entrypoint to `execvp` inside the cgroup.
    release(cg_sync);
    Ok(())
}

/// Refuses a DETACHED start whose command never ran, with the real exit code.
///
/// Two ways a detached start fails after the clone, both of which used to
/// return `Ok`, publish the record and let `run -d` exit 0 over a dead
/// container — a script or a CI job reads that 0 as success. We are the
/// parent, so the real exit code is one `waitpid` away, and the record is never
/// published. The foreground path needs nothing: its `waitpid` in
/// [`wait_foreground`] already returns the code to the caller.
///
/// - The command could not be executed. `run -d /no-such-binary` returned 0 and
///   the container turned up `Exited (127)` a moment later (measured); Docker
///   refuses it on the spot with 127. Bounded: the `execvp` comes after the
///   confinement and, for an image with a non-root `USER`, after a one-off
///   chown of the rootfs, and `run -d` must not wait for that — past the
///   ceiling the start is reported as it always was.
/// - The init exited before mounting — measured 2026-09-16 on Ubuntu 24.04 with
///   the userns restriction on: `run -d` rc=0, and the next `exec` said «not
///   running».
///
/// Always consumes the exec pipe's read end. A refusal leaves `container.pid`
/// naming the child it reaped, on purpose: the start hook already ran, and the
/// supervisor releases what it attached (the container's own slirp) by that pid.
fn refuse_failed_detached_start(
    container: &Container,
    pid: Pid,
    spec: &RunSpec<'_>,
    exec_pipe: Option<(i32, i32)>,
    detach: bool,
    mounted: &MountWait,
) -> Result<()> {
    let exec_failure = match exec_pipe {
        Some((r, _)) if detach && *mounted == MountWait::Ready => wait_for_exec(r, EXEC_CEILING_MS),
        Some((r, _)) => {
            // SAFETY: ours, and unused on this path.
            unsafe { libc::close(r) };
            None
        }
        None => None,
    };
    if let Some(reason) = exec_failure {
        let code = waitpid(pid, None).map(wait_to_code).unwrap_or(-1);
        remove_container_cgroup(container);
        return Err(Error::Syscall {
            context: "container start",
            message: format!(
                "{}: the container's command did not start ({reason}), exit code {code}",
                container.name
            ),
        });
    }
    if *mounted == MountWait::InitExited && detach {
        let code = waitpid(pid, None).map(wait_to_code).unwrap_or(-1);
        remove_container_cgroup(container);
        // The init's own words: a detached init writes to the log file, and no record
        // will exist for `container logs` to find — so the reason travels in the error.
        let said = init_last_words(spec.log_path.as_deref());
        return Err(Error::Syscall {
            context: "container start",
            message: format!(
                "{}: the container's init exited with code {code} before its root filesystem \
                 was ready, so the container is not running: {said}",
                container.name
            ),
        });
    }
    Ok(())
}

/// The last three lines of the init's log, joined with ` | `, or «it printed
/// nothing» when there is no log or it holds only blank text.
fn init_last_words(log_path: Option<&str>) -> String {
    log_path
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| last_lines(&s, 3))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "it printed nothing".to_string())
}

/// The last `n` lines of `text`, in order, joined with ` | `. PURE.
fn last_lines(text: &str, n: usize) -> String {
    text.lines()
        .rev()
        .take(n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Publishes the incarnation, or takes the process down when the publish is
/// refused.
///
/// The record is published AFTER the mount wait, and that ordering is the whole
/// point. `pid` + `Running` in the store is what a THIRD process reads to
/// decide the container is there to be entered — the CRI, `serve docker-api`,
/// a concurrent CLI — and none of them went through the `run` that waited.
/// Measured on the fixed binary with the save still ahead of the wait: in 2 of
/// 15 runs, at the instant the record gained a `pid`, `/proc/<pid>/root` was
/// still the HOST's root. Publishing later costs nothing and closes it: until
/// this line the container has no pid in the store, so an `exec` gets the
/// "not running" refusal (exit 3) instead of the host's filesystem.
///
/// A hook that fails before this now leaves the record untouched rather than
/// saying `Running` for a process it just SIGKILLed — the honest of the two,
/// and the same direction this engine has taken everywhere else.
///
/// Under the record's lock, never a bare `save` — see `publish_incarnation`.
/// A publish that is refused leaves a running process that no record names,
/// which is exactly the leak it exists to prevent: take it down. The cgroup
/// stays when another incarnation may be live — the leaf is keyed by the id,
/// and may be the rival's — and goes with the process when the record was
/// removed: then there is no one else, and `rm -f` has already run.
fn publish_or_discard(
    store: &Store,
    container: &mut Container,
    pid: Pid,
    replaces_record: bool,
) -> Result<()> {
    if let Err(e) = publish_incarnation(store, container, replaces_record) {
        if e.number() == PUBLISH_REMOVED {
            discard_child(container, pid);
        } else {
            let _ = kill(pid, Signal::SIGKILL);
            let _ = waitpid(pid, None);
        }
        container.pid = None;
        container.pid_starttime = None;
        return Err(e);
    }
    Ok(())
}

/// The foreground start: waits for the init, records how it ended and returns
/// that terminal status.
///
/// RETURN the terminal status instead of discarding it. In the foreground we
/// ARE the container's parent, so this `waitpid` holds the one authoritative
/// exit code that exists — and throwing it away is why `delonix container run
/// ... sh -c "exit 42"` exited 0, along with `exit 1` and even a failed
/// `execve` of the entrypoint. Any CI job, migration, backup or health probe
/// run through this path saw success on failure.
fn wait_foreground(store: &Store, container: &mut Container, pid: Pid) -> Result<Status> {
    let cgroup = live_cgroup(container);
    let oom_before = oom_kills_before(container, &cgroup);
    // A signal sent to this process is the container's (see `sigproxy`). Held only
    // until the exit is seen, while the pid is still ours to signal.
    let relay = sigproxy::Relay::to(pid.as_raw(), true);
    // Not reaped until the record says how it ended: see `wait_exit`.
    let st = wait_exit(pid)?;
    drop(relay);
    let status = wait_to_status(st);
    let oom = died_of_oom(&status, oom_before, oom_kill_count(&cgroup));
    // Under the lock, on the record as it is NOW — the supervisor's way. A
    // bare `save` of the copy this run has held since the start reverted
    // everything written meanwhile (a `rename`, an `update --memory`, a
    // `network connect`, a `stop`'s mark), and recreated a record an `rm -f`
    // had already removed, pointing at a purged directory. A record gone is
    // left gone: `update` of a missing record fails, and that is the answer.
    let starttime = container.pid_starttime;
    let mut ours = true;
    let mut current_name = None;
    let _ = store.update(&container.id, |c| {
        current_name = Some(c.name.clone());
        ours = record_exit(c, pid.as_raw(), starttime, &status, oom);
        ours
    });
    let _ = waitpid(pid, None);
    // The name too comes from the record as it is now — see `wait_and_record`.
    if let Some(name) = current_name {
        container.name = name;
    }
    container.status = status.clone();
    container.pid = None;
    container.mount_pending = false;
    if oom && !container.stopped_by_user {
        container.crash_reason = Some(OOM_KILLED.to_string());
        container.crashed_at = Some(now_unix());
    }
    if ours {
        remove_container_cgroup(container);
    }
    Ok(status)
}

/// Publishes the incarnation `c` a spawn just started — its `pid`, its
/// `starttime`, `Running` — as ONE critical section on the record, the lock
/// every other writer of it already takes.
///
/// **It was a bare `save`, and a bare `save` does not take the lock.** Every
/// other writer of a live record goes through `Store::update` — the old
/// supervisor's `wait_and_record`, `stop`'s `persist_stop` — which re-reads the
/// record under the `flock`, changes it, and writes it back. A `save` landing
/// between that read and that write is simply undone: the update writes back the
/// copy it read, and the new pid is gone from the record.
///
/// Observed on the chaos harness (2026-09-28, pod members restarted by `net
/// netns up`): a `container start <id>` supervisor and its `sleep 300`, in S,
/// alive after the teardown had `rm -f`'d every container and deleted the
/// sandbox — never signalled. This is the interleaving that loses it, and
/// `publish_tests` replays it on the real store and its real `flock`: the
/// restart's `stop` gives up waiting after its bound (the SIGKILLed workload
/// stuck in D, flushing its overlay — over 30 s on this host's loaded disk, the
/// same day), records `Stopped`, and the `start` spawns the new incarnation.
/// The old one finally exits, its supervisor's `update` reads `Stopped`, no pid
/// — and writes it back AFTER the new `save`, and `rm -f` then finds a record
/// with no process to signal. The window is wider than scheduling: both writes
/// `fsync`, and on a disk that held a process in D for 30 s an `fsync` is
/// anything but instant.
///
/// Under the lock the two serialize, and whichever comes second sees the other:
/// the old supervisor's guard ([`describes_incarnation`]) leaves a newer pid
/// alone, and this one refuses to write over ANOTHER live incarnation — two
/// starts of the same record (a `start` racing a supervisor's policy restart)
/// used to both publish, the last one winning and the other running outside
/// the record. The loser gets [`Error::AlreadyRunning`], and its caller kills
/// what it started.
///
/// A record that does not exist is a first publish (a `run`), and is created —
/// unless this start REPLACES a record (`replaces_record`: `start`, a policy
/// restart). Then its absence means it was removed while the start ran, and
/// recreating it was the rest of the leak: `rm -f` had found the record with no
/// pid yet, removed it, and purged the container's directory; the start then
/// published over the removal a record of a process running on a purged tree,
/// after the caller's `ps -aq` had already been walked. It is refused instead
/// ([`PUBLISH_REMOVED`], «no such container»), and the process goes with it.
/// The other half is `rm -f`'s: [`remove_waiting`] removes the record under the
/// same lock, so one of the two always sees the other.
fn publish_incarnation(store: &Store, c: &Container, replaces_record: bool) -> Result<()> {
    let pid = c.pid.unwrap_or(0);
    let mut rival = None;
    let published = store.update(&c.id, |cur| {
        if publish_would_orphan(cur, pid, c.pid_starttime) {
            rival = cur.pid;
            return false;
        }
        *cur = c.clone();
        true
    });
    match published {
        Ok(_) => {}
        Err(delonix_state::Error::NoSuchContainer(_)) if replaces_record => {
            return Err(delonix_state::Error::NoSuchContainer(format!(
                "{} was removed while it was starting; the process it started was stopped",
                c.short_id()
            ))
            .into());
        }
        Err(delonix_state::Error::NoSuchContainer(_)) => store.save(c)?,
        Err(e) => return Err(e.into()),
    }
    match rival {
        Some(other) => Err(Error::AlreadyRunning(format!(
            "container {} is already running as pid {other}: this start was not published, \
             and its process was stopped",
            c.short_id()
        ))),
        None => Ok(()),
    }
}

/// The dictionary number of a start refused because its record was removed
/// while it ran (`delonix_state::Error::NoSuchContainer`, «no such container»).
const PUBLISH_REMOVED: u16 = 4101;

/// Whether writing the incarnation (`pid`, `starttime`) over the record `cur`
/// would drop ANOTHER live incarnation from it — the process that nothing would
/// ever find again: not `ps`, not `rm -f`. PURE but for the liveness probe.
fn publish_would_orphan(cur: &Container, pid: i32, starttime: Option<u64>) -> bool {
    !describes_incarnation(cur, pid, starttime) && cur.is_live()
}

/// Whether a supervisor may record the death of the process (`pid`,
/// `starttime`) it waited on: yes unless the record already names ANOTHER live
/// incarnation. A record with no pid is fine — `stop` clears it before this wait
/// returns, and the final status (`Exited (0)` for a requested stop) is still
/// this supervisor's to write.
fn describes_incarnation(c: &Container, pid: i32, starttime: Option<u64>) -> bool {
    match c.pid {
        None => true,
        Some(p) => p == pid && (starttime.is_none() || c.pid_starttime == starttime),
    }
}

/// Waits for a child to exit and says how, WITHOUT reaping it. The caller writes
/// the record first and reaps after.
///
/// Reaping first left an instant in which the pid was gone and the record still
/// said `Running`: anyone reading it then (`reconcile_status`, which every
/// listing and the CRI call) could only conclude «it died» and wrote `Crashed`,
/// exit 137, over a container that had exited 0. The supervisor corrected it a
/// moment later, but a kubelet that polled in between had already read a
/// failure. Measured 2026-12-28 through the CRI: 1 in 10 reads right after the
/// exit. A zombie still answers for its pid, so until the reap the record reads
/// `Running`, and after it the real code is already there.
fn wait_exit(pid: Pid) -> Result<WaitStatus> {
    use nix::sys::wait::{waitid, Id, WaitPidFlag};
    loop {
        match waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT) {
            Err(nix::errno::Errno::EINTR) => continue,
            r => return r.map_err(syserr("waitid")),
        }
    }
}

/// Waits for the container to terminate and **records the REAL state** (with the exit code) in
/// the `Store`. Returns the final state.
///
/// Only works for whoever called [`create_with`] — because `waitpid` is only
/// permitted to the **parent** of the process. That is its reason to exist: in a normal `run -d`
/// the CLI exits right away, the container is reparented to the host `init` and the
/// exit code dies with it — `reconcile_status` can then only
/// say "it died" (`Crashed`/137), never *why*. A supervisor that calls
/// `create_with` and then this becomes the container's parent and captures the
/// true code (`Failed(n)`), which is what an `on-failure` restart policy
/// needs to know to decide.
pub fn wait_and_record(
    store: &impl StateRepository<Container>,
    container: &mut Container,
) -> Result<Status> {
    let pid = container
        .pid
        .ok_or_else(|| Error::NotRunning(container.short_id().to_string()))?;
    // Resolved while the init is still alive: `live_cgroup` reads
    // `/proc/<pid>/cgroup`, which is gone once the wait reaps it.
    let cgroup = live_cgroup(container);
    let oom_before = oom_kills_before(container, &cgroup);
    // Not reaped until the record says how it ended: see `wait_exit`.
    let st = wait_exit(Pid::from_raw(pid))?;
    let status = wait_to_status(st);
    let oom = died_of_oom(&status, oom_before, oom_kill_count(&cgroup));
    // `update` (flock) and not `save`: the CRI/CLI may be reconciling the
    // same container right now — see `Store::update`.
    let waited_starttime = container.pid_starttime;
    let mut ours = true;
    let mut current_name = None;
    let _ = store.update(&container.id, |c| {
        current_name = Some(c.name.clone());
        ours = record_exit(c, pid, waited_starttime, &status, oom);
        ours
    });
    let _ = waitpid(Pid::from_raw(pid), None);
    // BUG FIXED (2026-12-10): the caller's copy was read when the container
    // started, so after a `container rename` the supervisor's `die` event, and
    // everything else it did with `container.name`, still carried the OLD name.
    // The record, read under the lock just now, is what the name is.
    if let Some(name) = current_name {
        container.name = name;
    }
    container.status = status.clone();
    container.pid = None;
    if oom && !container.stopped_by_user {
        container.crash_reason = Some(OOM_KILLED.to_string());
        container.crashed_at = Some(now_unix());
    }
    // The cgroup is keyed by the container id, so a NEWER incarnation lives in the
    // very same leaf: removing it from here would pull it out from under a running
    // process (or, between its `mkdir` and its join, out from under its start).
    if ours {
        remove_container_cgroup(container);
    }
    Ok(status)
}

/// Writes the end of the incarnation `(pid, starttime)` into the record `c`, and
/// says whether the record still belonged to it. PURE — the decision is tested
/// without a single process.
///
/// **A record that already names ANOTHER live incarnation is left untouched**
/// ([`describes_incarnation`], the same guard `persist_stop` uses). A `stop`
/// followed at once by a `start` brings up a new process and saves its pid
/// BEFORE this wait returns; writing `pid = None` over it lost the new process
/// from the record — it survived `rm -f` (measured, #377; and on a pod member, a
/// `stop -t 0` + `start` left it `Crashed` in 7 of 10 runs, #357).
///
/// **A requested stop is never a crash**, either. [`stop`] already writes
/// `Stopped` "even if SIGKILL was needed"; the supervisor then waited on the same
/// process, saw `Signaled`, and wrote `Crashed` over it. It is not an edge case: a
/// PID 1 with no SIGTERM handler does not die on SIGTERM at all, so `stop` reaches
/// its SIGKILL for the most ordinary container there is (measured 2026-09-10,
/// `run -d alpine sleep 600` + `stop` read `Dead`). The flag alone did not hold:
/// `start` clears `stopped_by_user` before it launches, so a stop that `start`
/// followed quickly was still turned into a crash. A record `Stopped` with no pid
/// is `stop`'s own write, and it stands.
///
/// The RETURNED status of [`wait_and_record`] stays the real one: the `die` event
/// keeps the true exit code, and the restart policy keeps deciding on what
/// actually happened to the process. Only what a reader sees is corrected.
fn record_exit(
    c: &mut Container,
    pid: i32,
    starttime: Option<u64>,
    status: &Status,
    oom: bool,
) -> bool {
    if !describes_incarnation(c, pid, starttime) {
        return false;
    }
    let stop_recorded = c.pid.is_none() && matches!(c.status, Status::Stopped);
    let stopped = c.stopped_by_user || stop_recorded;
    c.status = if stopped && matches!(status, Status::Crashed) {
        Status::Stopped
    } else {
        status.clone()
    };
    c.pid = None;
    // The mark belongs to the incarnation that just ended.
    c.mount_pending = false;
    // A reader that saw the process gone before this write recorded that it did
    // not know why. Now it is known, and `wait` must not go on saying otherwise.
    if c.crash_reason.as_deref() == Some("process_gone") {
        c.crash_reason = None;
        c.crashed_at = None;
    }
    // Not over a requested stop: the operator's `stop` is the cause there,
    // whatever the counter did meanwhile.
    if oom && !stopped {
        c.crash_reason = Some(OOM_KILLED.to_string());
        c.crashed_at = Some(now_unix());
    }
    true
}

// ----------------------------------------------------------------------------
// Exec: run a command inside an existing container
// ----------------------------------------------------------------------------

/// Runs `argv` inside the container's namespaces, via `setns`.
///
/// Uses a **double fork**: the 1st child stays single-threaded (kernel requirement
/// for `setns` to the *user namespace*); does `setns` to all namespaces; and the
/// 2nd child — created after joining the *pid namespace* — is the one that actually
/// enters that namespace (`setns(PID)` only affects future children).
/// Allocates a pseudo-terminal (master, slave) with the current terminal's size.
/// Uses `posix_openpt` (without libutil). `None` if not possible.
/// Allocates a pty from the **container's** devpts (`/dev/ptmx` → `pts/ptmx`).
/// Runs in the grandchild (already inside the container's mnt ns), so the resulting `/dev/pts/N`
/// resolves inside it — `tty` prints the right name, just like
/// Docker. Returns `(master, slave, slave_path)`; the master is sent to the parent
/// by SCM_RIGHTS and the `path` (`/dev/pts/N`) serves for the `/dev/console` bind.
fn open_pty_in_container() -> Option<(i32, i32, String)> {
    // SAFETY: static C string path; every fd returned is checked, and closed on each failure
    // path before returning; `ptsname_r` is given `buf`'s real length, so `CStr::from_ptr`
    // reads a NUL-terminated string inside `buf`.
    unsafe {
        let m = libc::open(c"/dev/ptmx".as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
        if m < 0 {
            return None;
        }
        if libc::grantpt(m) != 0 || libc::unlockpt(m) != 0 {
            libc::close(m);
            return None;
        }
        let mut buf = [0 as libc::c_char; 128];
        if libc::ptsname_r(m, buf.as_mut_ptr(), buf.len()) != 0 {
            libc::close(m);
            return None;
        }
        let path = std::ffi::CStr::from_ptr(buf.as_ptr())
            .to_string_lossy()
            .into_owned();
        let s = libc::open(buf.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
        if s < 0 {
            libc::close(m);
            return None;
        }
        Some((m, s, path))
    }
}

/// Gives a `/dev/console` (pty) to PID 1 of a `--privileged` detached container and
/// captures it into the log file. The `master` goes to the parent (which wires it to the
/// `log_shim`), the `slave` becomes `/dev/console` + stdio — it is where **systemd**,
/// as PID 1, writes the boot state (e.g. "Reached target Multi-User
/// System"). Without this that state went only to the *journal*, invisible to the
/// `docker logs -f` that Kind uses to detect the node ready. runc *console
/// socket* model. Runs in the container's init (already with the `/dev`/devpts mounted and
/// still with caps), before dropping privileges and the `execve`.
fn setup_console(console_sock: (i32, i32)) {
    let (sp, sc) = console_sock;
    // SAFETY: the init does not use the parent's end of the socketpair.
    unsafe { libc::close(sp) };
    let Some((m, s, path)) = open_pty_in_container() else {
        // SAFETY: `sc` is the init's end of the console socketpair, closed once on this failure
        // path (the success path closes it below instead).
        unsafe { libc::close(sc) };
        return;
    };
    copy_winsize(0, s);
    // Delivers the master to the parent (which pumps it to the log) and drops it here.
    send_fd(sc, m);
    // SAFETY: master and socket are no longer needed inside the container.
    unsafe {
        libc::close(m);
        libc::close(sc);
    }
    // `/dev/console` = bind of the slave's node (char device of the pty). It is what systemd
    // opens by name to print the boot state. Best-effort.
    let _ = std::fs::File::create("/dev/console"); // mount point
    let _ = mount(
        Some(path.as_str()),
        "/dev/console",
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    );
    // New session + controlling tty on the slave + stdio = slave (runc
    // `terminal:true` model). PID 1 (child of the clone) is not a group leader → the setsid
    // succeeds; systemd inherits this and writes to the captured pty.
    // SAFETY: direct FFI over the valid slave; best-effort.
    unsafe {
        libc::setsid();
        libc::ioctl(s, libc::TIOCSCTTY as _, 0);
        libc::dup2(s, 0);
        libc::dup2(s, 1);
        libc::dup2(s, 2);
        if s > 2 {
            libc::close(s);
        }
    }
}

/// A control-message buffer carrying `cmsghdr`'s alignment (DA-1).
///
/// A bare `[u8; N]` has alignment 1, so the `*cmsghdr` that `CMSG_FIRSTHDR`
/// returns into it is **misaligned** — reading or writing its fields
/// (`cmsg_level`, `cmsg_len`, …) is undefined behaviour. Giving the storage a
/// `cmsghdr` member forces the correct alignment on every platform (size_t on
/// 64-bit), while keeping room for one `c_int` of `SCM_RIGHTS` payload.
#[repr(C)]
union CmsgBuf {
    _align: libc::cmsghdr,
    bytes: [u8; 64],
}

/// Sends an fd over a Unix socket (SCM_RIGHTS). The grandchild allocates the pty in the container's
/// devpts and passes the `master` to the parent through here (runc *console socket* model).
fn send_fd(sock: i32, fd: i32) -> bool {
    // SAFETY: every pointer placed in `msg` (`iov`, `dummy`, `cmsgbuf`) points at a local that
    // outlives `sendmsg`; `cmsgbuf` (64 bytes, `cmsghdr`-aligned, DA-1) is larger than
    // `CMSG_SPACE(sizeof(c_int))`, so `CMSG_FIRSTHDR` is non-null and `CMSG_DATA` has room for
    // one `c_int`, and the `*cmsghdr` into it is properly aligned. `msghdr` is a C struct for
    // which all-zero is valid.
    unsafe {
        let mut dummy: u8 = 0;
        let mut iov = libc::iovec {
            iov_base: (&mut dummy as *mut u8).cast::<libc::c_void>(),
            iov_len: 1,
        };
        let mut cmsgbuf = CmsgBuf { bytes: [0u8; 64] };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsgbuf.bytes.as_mut_ptr().cast::<libc::c_void>();
        // `as _`: the type of the cmsg fields differs between glibc (size_t) and musl (socklen_t).
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        std::ptr::copy_nonoverlapping(&fd, libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), 1);
        libc::sendmsg(sock, &msg, 0) >= 0
    }
}

/// Receives an fd sent by SCM_RIGHTS (the parent receives the grandchild's pty master).
fn recv_fd(sock: i32) -> Option<i32> {
    // SAFETY: same buffers as `send_fd` (the `cmsghdr`-aligned `CmsgBuf`, DA-1), all locals alive
    // across `recvmsg`; the header is null-checked and its level and type verified before
    // `CMSG_DATA` is read as one `c_int`, which stays inside the 64-byte `cmsgbuf`.
    unsafe {
        let mut dummy: u8 = 0;
        let mut iov = libc::iovec {
            iov_base: (&mut dummy as *mut u8).cast::<libc::c_void>(),
            iov_len: 1,
        };
        let mut cmsgbuf = CmsgBuf { bytes: [0u8; 64] };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsgbuf.bytes.as_mut_ptr().cast::<libc::c_void>();
        msg.msg_controllen = cmsgbuf.bytes.len() as _;
        if libc::recvmsg(sock, &mut msg, 0) < 0 {
            return None;
        }
        // MSG_CTRUNC = the kernel had to drop part of the control data (our buffer
        // was too small, or the fd could not be installed in our table). What is
        // left is NOT a trustworthy SCM_RIGHTS payload — reading it could hand us a
        // garbage or stale descriptor. Reject.
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return None;
        }
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null()
            || (*cmsg).cmsg_level != libc::SOL_SOCKET
            || (*cmsg).cmsg_type != libc::SCM_RIGHTS
        {
            return None;
        }
        // The header must actually carry at least one fd. A short `cmsg_len`
        // (sender passed no fd, or a truncated message slipped past the flag
        // check) would make the `copy_nonoverlapping` below read uninitialised
        // bytes of `cmsgbuf` as a descriptor. `CMSG_LEN` is the length a header
        // with exactly one fd must have; anything smaller is rejected.
        if (*cmsg).cmsg_len < libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _ {
            return None;
        }
        let mut fd: libc::c_int = -1;
        std::ptr::copy_nonoverlapping(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), &mut fd, 1);
        if fd < 0 {
            None
        } else {
            Some(fd)
        }
    }
}

/// Copies bytes from one fd to another until EOF (one direction of the pty proxy).
/// Writes all of `bytes` to a raw fd, retrying short writes. Best-effort (the
/// consumers are the operator's terminal and log echoes — a vanished terminal
/// must not kill the shim that is still writing the file).
fn write_all_fd(fd: i32, bytes: &[u8]) {
    let mut off = 0usize;
    while off < bytes.len() {
        // SAFETY: `off < len`, so pointer and remaining length stay inside `bytes`.
        let w = unsafe {
            libc::write(
                fd,
                bytes[off..].as_ptr() as *const libc::c_void,
                bytes.len() - off,
            )
        };
        if w <= 0 {
            return;
        }
        off += w as usize;
    }
}

/// Gives terminal `to` the window size of terminal `from`. Nothing happens when
/// `from` is not a terminal.
///
/// The side that CREATES a pty calls this before the command runs. The size used
/// to be set only by the parent, once it had received the master: by then the
/// command could already have read its terminal's size, and it read 0 by 0
/// (measured: `run -t alpine stty size`).
///
/// Only two `ioctl`s on integers and a local, so it is safe after a `fork` and
/// inside a signal handler.
fn copy_winsize(from: i32, to: i32) {
    // SAFETY: `ws` is a zeroed `winsize` (all-integer C struct) that `TIOCGWINSZ`
    // fills and `TIOCSWINSZ` reads; a descriptor that is not a terminal, or not
    // open, makes the call fail and nothing else.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(from, libc::TIOCGWINSZ, &mut ws) == 0 {
            libc::ioctl(to, libc::TIOCSWINSZ, &ws);
        }
    }
}

/// The pty master that follows the operator's terminal, `-1` for none.
static WINCH_MASTER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn forward_winsize(_: libc::c_int) {
    // SAFETY: `__errno_location` is this thread's errno; the interrupted code must
    // not see it changed by a failed `ioctl` here.
    unsafe {
        let errno = *libc::__errno_location();
        let master = WINCH_MASTER.load(std::sync::atomic::Ordering::Acquire);
        if master >= 0 {
            copy_winsize(0, master);
        }
        *libc::__errno_location() = errno;
    }
}

/// While it lives, the container's pty has the size of the operator's terminal:
/// now, and after every resize (`SIGWINCH`). Without the second half a window
/// made larger left `vim` and `less` drawing in the old size.
struct FollowWinsize;

impl FollowWinsize {
    fn start(master: i32) -> Self {
        WINCH_MASTER.store(master, std::sync::atomic::Ordering::Release);
        Self::handle(forward_winsize as extern "C" fn(libc::c_int) as libc::sighandler_t);
        // After the handler is in place, so a resize in between is not lost.
        copy_winsize(0, master);
        FollowWinsize
    }

    fn handle(action: libc::sighandler_t) {
        // SAFETY: `sigaction` is a C struct for which all-zero is valid, and the
        // handler has the ABI it expects. `SA_RESTART` because the caller is in a
        // `waitpid` that must not come back with `EINTR`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = action;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
        }
    }
}

impl Drop for FollowWinsize {
    /// Before the master is closed: its number may be reused by another file.
    fn drop(&mut self) {
        Self::handle(libc::SIG_DFL);
        WINCH_MASTER.store(-1, std::sync::atomic::Ordering::Release);
    }
}

fn pump_fd(from: i32, to: i32) {
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: `buf` is a live local and its exact length is passed; `from` stays open for
        // the duration of the pump (the caller owns it).
        let n = unsafe { libc::read(from, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
        let mut off = 0isize;
        while off < n {
            // SAFETY: `0 <= off < n <= buf.len()`, so the pointer and the remaining length stay
            // inside `buf`.
            let w = unsafe {
                libc::write(
                    to,
                    buf.as_ptr().offset(off) as *const libc::c_void,
                    (n - off) as usize,
                )
            };
            if w <= 0 {
                return;
            }
            off += w;
        }
    }
}

/// The terminal state to put back if we die from a signal.
///
/// A raw terminal is not ours to leak. `restore_mode` runs on every NORMAL exit
/// from the interactive path — including the error one, which is why the `?` in
/// `exec` sits after it — but a signal runs no Rust code at all: no destructors,
/// no unwinding. **Measured**, not deduced: a `SIGTERM` to a
/// `delonix container exec -it` left the caller's shell with `ECHO` and
/// `ICANON` off, i.e. no echo and no line editing until they typed `reset`
/// blind. Any signal death does it — a `kill`, a CI timeout, a session
/// teardown, the OOM killer.
///
/// An `AtomicPtr` and not a `static mut`: the handler has to read this from
/// asynchronous context, and an atomic load is one of the few things that is
/// legal there. `tcsetattr`, `signal` and `raise` are on POSIX's
/// async-signal-safe list; nothing else in the handler allocates, locks or
/// formats.
static TTY_ORIGINAL: std::sync::atomic::AtomicPtr<libc::termios> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Restores the terminal, then dies of the signal we were asked to die of.
///
/// Re-raising with the default disposition is what keeps the exit status
/// honest: a process killed by `SIGTERM` must still look killed by `SIGTERM`
/// (`128+15`) to whatever is waiting on it. Swallowing the signal to exit
/// cleanly would trade a broken terminal for a lie about how the process ended.
extern "C" fn restore_tty_on_signal(sig: libc::c_int) {
    // SAFETY: signal handler: only an atomic load and `tcsetattr`, `signal`, `raise`, which are
    // async-signal-safe. The pointer is never freed once published (see `restore_mode`), so a
    // handler running on another thread cannot read freed memory.
    unsafe {
        let p = TTY_ORIGINAL.load(std::sync::atomic::Ordering::Acquire);
        if !p.is_null() {
            libc::tcsetattr(0, libc::TCSANOW, p);
        }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// Puts the user's terminal in raw mode (for the interactive shell). Returns
/// the previous state to restore. `None` if the stdin is not a terminal.
///
/// Also arms the signal safety net above — here and not at the call site, so
/// every caller of the interactive path inherits it. Same reason `missing_wg`
/// was fixed at the module boundary rather than in one command.
fn set_raw_mode() -> Option<libc::termios> {
    // SAFETY: fd 0 is checked to be a terminal first; `t` is a zeroed `termios` (a C struct for
    // which all-zero is valid) filled by `tcgetattr`; the handler has the `extern "C"
    // fn(c_int)` ABI that `signal` expects.
    unsafe {
        if libc::isatty(0) == 0 {
            return None;
        }
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut t) != 0 {
            return None;
        }
        let saved = t;

        // Publish BEFORE going raw: the other order leaves a window in which
        // the terminal is already raw and the handler has nothing to put back.
        let prev = TTY_ORIGINAL.swap(
            Box::into_raw(Box::new(saved)),
            std::sync::atomic::Ordering::AcqRel,
        );
        // A nested interactive session would leave `prev` non-null. It is NOT
        // freed: a signal handler on another thread (the pty pumps are threads)
        // may have loaded it a moment ago, and freeing it would hand that handler
        // a dangling pointer. One `termios` per session, in a process that ends
        // with the session, is the price of never having a use-after-free in a
        // signal handler.
        let _ = prev;
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
            libc::signal(
                sig,
                restore_tty_on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }

        libc::cfmakeraw(&mut t);
        libc::tcsetattr(0, libc::TCSANOW, &t);
        Some(saved)
    }
}

fn restore_mode(saved: Option<libc::termios>) {
    if let Some(t) = saved {
        // SAFETY: `t` was filled by `tcgetattr` on the same fd 0.
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &t);
        }
    }
    // Disarm whether or not we had a terminal: leaving the handlers installed
    // would make a later, unrelated `SIGINT` run `tcsetattr` on whatever fd 0
    // happens to be by then.
    let p = TTY_ORIGINAL.swap(std::ptr::null_mut(), std::sync::atomic::Ordering::AcqRel);
    // `p` is deliberately leaked, never freed: see `set_raw_mode` — a handler on
    // another thread may still be reading it.
    if !p.is_null() {
        // SAFETY: setting a signal back to `SIG_DFL` has no preconditions.
        unsafe {
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
                libc::signal(sig, libc::SIG_DFL);
            }
        }
    }
}

/// Per-call overrides for [`exec`] — `docker exec -e/-w/-u` parity. Empty/`None`
/// fields reproduce the exact previous behavior (container's own env, `chdir("/")`
/// unconditionally, container's own persisted user).
#[derive(Default)]
pub struct ExecOverrides<'a> {
    /// Extra `KEY=VAL` pairs applied ON TOP of the container's own env, for this
    /// call only (never persisted) — `exec -e`.
    pub extra_env: &'a [String],
    /// Overrides the working directory for this call only — `exec -w`. `None`
    /// falls back to the container's OWN configured `workdir` (BUG FIXED: `exec`
    /// used to hardcode `chdir("/")` unconditionally, ignoring `Container::workdir`
    /// entirely — even a plain `exec` with no `-w` landed in `/`, not the
    /// image/`-w`-configured directory `run` itself already honors).
    pub workdir: Option<&'a str>,
    /// Overrides the exec'd process's uid/gid for this call only — `exec -u`.
    /// `None` falls back to the container's own `run_uid`/`run_gid`.
    pub user: Option<(u32, Option<u32>)>,
    /// Supplementary groups for the `-u` user — the image's `getgrouplist(3)`
    /// for that user (every `/etc/group` line that names them), resolved by the
    /// CLI against the rootfs. Empty unless `-u` was given. docker/podman apply
    /// these on `exec -u` so group-gated access behaves the same inside; without
    /// them `exec -u 0` showed an empty `groups=` where docker lists a dozen.
    /// The grandchild filters them to the userns-mapped gid range (setgroups is
    /// all-or-nothing) and applies them best-effort, never aborting the exec.
    pub supplementary_groups: &'a [u32],
    /// Kills the exec'd process after this many seconds and reports it as 137
    /// (128+SIGKILL) — `None` waits forever (the `exec`/CRI default). Set by the
    /// health monitor so an EXEC-form probe needs no `/bin/sh` deadline script:
    /// the deadline is enforced by the MIDDLE process, the probe's direct parent,
    /// which kills AND reaps it — no process is orphaned to the container's PID 1
    /// (the leak the shell self-kill in `cmd/container.rs` exists to avoid). Only
    /// a single-process probe (a healthcheck binary) is clean this way; a probe
    /// that forks its own children is the shell path's territory, not this one.
    pub timeout_secs: Option<u64>,
    /// `exec -d`: daemonize the exec'd process inside the container and let the
    /// CALLER return as soon as it is launched, instead of waiting for it to
    /// finish. The grandchild gets its own session (`setsid`, no controlling
    /// terminal) and stdio redirected to `/dev/null`, so a backgrounded command
    /// neither holds nor writes to the operator's terminal after the CLI exits
    /// — the same shape `docker exec -d` has. Mutually exclusive with a pty
    /// (`-t`): a detached exec never allocates one. Always `false` for the CRI
    /// and the health monitor, which need the exit code.
    pub detach: bool,
    /// `exec --privileged`: run THIS command with the full capability set and
    /// with seccomp/AppArmor unconfined, as an explicit opt-in for pointed
    /// debugging of a NON-privileged container. It is OR-ed with the container's
    /// own `privileged`, never subtracted: a `false` here keeps the reduced
    /// default exactly as before (the CRI, the health monitor and the dashboard
    /// all pass `false`), and it changes NOTHING about the container or any other
    /// exec — only this one process is elevated. Docker `exec --privileged`.
    pub privileged: bool,
    /// Where the exec'd command's stdout AND stderr go, instead of the
    /// caller's own: an fd the grandchild `dup2`s onto 1 and 2 just before it
    /// execs. `None` inherits the caller's stdio, as every exec did before.
    ///
    /// The build's `RUN` is the user: its output feeds the progress fold, so a
    /// build shows one live line per stage and unfolds the output only when a
    /// step fails. Redirecting inside the `RUN`'s shell instead would write a
    /// file into the rootfs being built, which is part of the image.
    pub output_fd: Option<i32>,
    /// The exec'd command reads `/dev/null` instead of the caller's stdin —
    /// `container exec` without `-i`, as docker and podman do. `false` keeps
    /// the inherited stdin, which every other caller needs or never reads: the
    /// kind-mode `kubectl` relay reads a piped manifest through it. Ignored
    /// with a pty, whose slave is the command's stdin.
    pub stdin_null: bool,
}

/// Points fd 0 at `/dev/null`, for a forked child about to exec — what
/// [`ExecOverrides::stdin_null`] asks. A failed open keeps the inherited stdin,
/// as the `exec -d` redirect does.
fn stdin_to_devnull() {
    if let Ok(devnull) = open(
        "/dev/null",
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        // SAFETY: `devnull` is the fd just opened; `dup2` onto 0 is valid and
        // `devnull` is closed once when it is not 0 itself.
        unsafe {
            libc::dup2(devnull, 0);
            if devnull > 0 {
                libc::close(devnull);
            }
        }
    }
}

pub fn exec(container: &Container, argv: &[String], tty: bool) -> Result<i32> {
    exec_with(container, argv, tty, &ExecOverrides::default())
}

/// Keep only the gids that `pid`'s userns actually maps on the CONTAINER side,
/// read from `/proc/<pid>/gid_map` in the host context (before the fork, while
/// the path still resolves there). `setgroups` is all-or-nothing: a single
/// unmapped gid makes the kernel reject the whole call (EINVAL), dropping even
/// the valid supplementary groups. A rootless container that could not map a
/// subgid range maps only gid 0 (`0 <egid> 1`), so the image's `wheel`/`disk`/…
/// simply do not exist for it — filter them out rather than lose everything.
///
/// An unreadable or empty map (we share the host userns — no `user` ns joined)
/// means every gid is valid: return the list untouched.
fn gids_mapped_in(pid: i32, groups: &[u32]) -> Vec<u32> {
    let Ok(map) = std::fs::read_to_string(format!("/proc/{pid}/gid_map")) else {
        return groups.to_vec();
    };
    // Each line: `<inside> <outside> <count>` — gid g is mapped iff some line has
    // inside <= g < inside + count (the container-side `inside` is what matters).
    let ranges: Vec<(u32, u32)> = map
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let inside: u32 = f.next()?.parse().ok()?;
            let _outside = f.next()?;
            let count: u32 = f.next()?.parse().ok()?;
            Some((inside, count))
        })
        .collect();
    if ranges.is_empty() {
        return groups.to_vec();
    }
    groups
        .iter()
        .copied()
        .filter(|g| {
            ranges
                .iter()
                .any(|(start, count)| *g >= *start && *g < start.saturating_add(*count))
        })
        .collect()
}

pub fn exec_with(
    container: &Container,
    argv: &[String],
    tty: bool,
    overrides: &ExecOverrides,
) -> Result<i32> {
    // Guard against PID reuse: the `exec` enters the namespaces via
    // setns(pid) — if the PID was recycled, we would enter the namespaces of a
    // process belonging to the host. We require the same `starttime`.
    let pid = container
        .pid
        .filter(|p| safe_to_signal(*p, container.pid_starttime))
        .ok_or_else(|| Error::NotRunning(container.short_id().to_string()))?;
    require_mounted(container)?;
    // The exec joins the container's cgroup, so in a frozen one it froze too: the
    // caller hung until someone resumed the container.
    if is_frozen(container) {
        return Err(Error::NotRunning(format!(
            "{} is paused — resume it with `delonix container unpause {}` first",
            container.short_id(),
            container.name
        )));
    }

    // Joins the user namespace FIRST (to gain caps in that ns and be able to join the
    // rest); then UTS, NET, PID and MNT (mnt last). The `user` is ALWAYS included:
    // the skip-by-inode logic below removes it if we already share it (host
    // container). Crucial for the rootless INGRESS containers, which **inherit** the holder's user ns
    // (they do not create their own) and therefore had `container.userns=false` — without the
    // setns(user) the setns(uts) gave EPERM (the UTS belongs to that user ns).
    // IPC WAS MISSING, and its absence was invisible until something read a
    // value that depends on it. An `exec` is supposed to look like the container
    // from the inside; without joining the IPC namespace it sees the HOST's
    // System V objects and the host's `kernel.shm*`/`fs.mqueue.*` — the very
    // knobs `--sysctl` sets. Measured: a container created with
    // `kernel.shm_rmid_forced=1` reported `0` through `exec`, because the value
    // is resolved in the READER's ipc namespace, not the one the file lives in.
    // It read as "the sysctl was not applied" and cost a detour through the
    // engine's sysctl path, which was correct all along.
    //
    // `mnt` stays LAST: the order is load-bearing (see below).
    // `cgroup` too, so `/proc/self/cgroup` in an exec reads like the container's own.
    let ns_list: &[&str] = &["user", "uts", "net", "ipc", "cgroup", "pid", "mnt"];
    // Open the fds in the PARENT (they resolve in the host context); they are inherited by the fork.
    // Skip the namespaces we ALREADY share (same inode) — e.g. a container
    // with a user ns but no network shares the host's `net`, and joining it after
    // entering the user ns would give EPERM (we lose privilege over the host's ns).
    use std::os::unix::fs::MetadataExt;
    let self_pid = std::process::id();
    let mut fds: Vec<(&str, i32)> = Vec::new();
    for ns in ns_list {
        let target = format!("/proc/{pid}/ns/{ns}");
        let mine = format!("/proc/{self_pid}/ns/{ns}");
        if let (Ok(a), Ok(b)) = (std::fs::metadata(&target), std::fs::metadata(&mine)) {
            if a.ino() == b.ino() {
                continue; // we are already in this namespace
            }
        }
        let fd = open(
            target.as_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(syserr("open ns"))?;
        fds.push((ns, fd));
    }
    // Did we actually enter a user ns? (i.e., we did not already share it). If so, we become
    // uid 0 inside it after the setns — whether the container CREATED it (`userns`)
    // or INHERITED it from the ingress holder.
    let joined_userns = fds.iter().any(|(n, _)| *n == "user");

    let cargv: Vec<CString> = argv
        .iter()
        .map(|a| {
            CString::new(a.as_str())
                .map_err(|_| Error::InvalidCommandArgv(format!("invalid argument: {a:?}")))
        })
        .collect::<Result<_>>()?;

    // `exec -t`: the grandchild allocates a pty in the container's devpts and passes the master to the
    // PARENT over a socketpair (SCM_RIGHTS). This way the `/dev/pts/N` resolves inside the
    // container (`tty` prints the name) — runc *console socket* model.
    let pty_sock: Option<(i32, i32)> = if tty {
        let mut sv = [0i32; 2];
        // SAFETY: socketpair with valid arguments; sv filled on success.
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, sv.as_mut_ptr()) } == 0 {
            Some((sv[0], sv[1]))
        } else {
            None
        }
    } else {
        None
    };

    // 1st fork: the child stays single-threaded.
    // SAFETY: the child only does simple syscalls and `_exit`.
    // The container's cgroup, resolved in the PARENT while `/proc/<pid>/cgroup`
    // is still readable in the host context.
    let exec_cgroup = live_cgroup(container);
    // Supplementary groups for `exec -u` (the image's getgrouplist for that
    // user), filtered NOW to the gids the container's userns maps — read in the
    // host context, before the fork, while `/proc/<pid>/gid_map` resolves here.
    // `setgroups` is all-or-nothing; an unmapped gid would drop the whole list.
    let exec_supp_groups = gids_mapped_in(pid, overrides.supplementary_groups);
    // SAFETY: `fork` from a process that is NOT always single-threaded: besides the CLI, `exec`
    // is called from the health-monitor THREAD of a `run -d` supervisor (`cmd/container.rs`).
    // glibc's `fork` resets malloc's locks, but not the std locks (stderr, environment) another
    // thread may hold; the child's `eprintln!`/`format!` can then deadlock. Known, and removed
    // by ADR-0040 D5 (`ProcessLauncher`); the child otherwise only makes syscalls on fds opened
    // by this function.
    match unsafe { fork() }.map_err(syserr("fork"))? {
        ForkResult::Child => {
            // JOIN THE CONTAINER'S CGROUP, before the setns — while this process
            // still sees the HOST's `/sys/fs/cgroup`, which is where the cgroup
            // lives.
            //
            // BUG FIXED HERE, measured: an `exec` used to stay in the cgroup of
            // whoever ran the command, so it escaped EVERY limit the container
            // has. With `-m 128M` on the container (`memory.max = 134217728`), a
            // process started by `container exec` allocated 300 MB and was never
            // killed — memory the HOST paid for, on a container that was supposed
            // to be capped, and invisible to the container's own stats. `docker
            // exec` joins the cgroup; this did not.
            //
            // Best-effort with a LOUD warning rather than a hard failure: a host
            // without cgroup delegation has no limits on the container either, so
            // refusing here would break `exec` where nothing was being enforced
            // anyway. Silence is what is not acceptable — the caller has to know
            // the process is running uncapped.
            let procs = format!("{exec_cgroup}/cgroup.procs");
            if std::path::Path::new(&procs).exists() {
                if let Err(e) = std::fs::write(&procs, b"0") {
                    eprintln!(
                        "delonix: warning: this exec is NOT in the container's cgroup \
                         ({procs}: {e}) — it runs without the container's memory/CPU limits"
                    );
                }
            }
            // The container's `--ulimit`s, for the same reason: they are
            // per-PROCESS (not per-cgroup), so a fresh process starts with the
            // caller's. Measured: init had `nofile 1234`, the exec `1048576`.
            // Fail-closed like the init: an exec running without a limit the
            // container has is the same silent gap the init no longer allows.
            if let Err(e) = apply_ulimits(&container.ulimits) {
                let code = setup_abort(&e);
                // SAFETY: `_exit` in the forked child, as the `setns` failure below.
                unsafe { libc::_exit(code as i32) };
            }
            for (ns, fd) in &fds {
                // SAFETY: valid inherited fd; `OwnedFd` closes it after the `setns`.
                let owned = unsafe { OwnedFd::from_raw_fd(*fd) };
                if let Err(e) = setns(owned, CloneFlags::empty()) {
                    eprintln!("delonix: setns({ns}) failed: {e}");
                    // SAFETY: `_exit` in the forked child: it must not run the parent's
                    // destructors or atexit handlers, and it never returns.
                    unsafe { libc::_exit(125) };
                }
            }
            // If we joined a user ns (created OR inherited), we become uid 0 INSIDE
            // (same as the container's init).
            // SAFETY: after setns(user) we have CAP_SETUID in the container's user ns.
            if joined_userns {
                // SAFETY: integer syscalls; after `setns(user)` this process holds
                // CAP_SETUID/CAP_SETGID in the container's user namespace.
                unsafe {
                    libc::setgid(0);
                    libc::setuid(0);
                }
            }
            // 2nd fork: enters the already-joined pid namespace.
            // SAFETY: the grandchild does `exec` or `_exit`.
            match unsafe { fork() } {
                Ok(ForkResult::Child) => {
                    // `exec -w <dir>`: an EXPLICIT override must EXIST. docker/podman
                    // abort the exec (rc≠0) when the requested workdir is missing;
                    // this used to swallow the error and land the process in `/` with
                    // rc 0 — a silent lie about where the command ran. Only the
                    // workdir INHERITED from the container keeps the best-effort
                    // fallback: a container may legitimately have no WORKDIR and `/`
                    // is the documented default there (see `ExecOverrides::workdir`).
                    let explicit_workdir = overrides.workdir.filter(|w| !w.is_empty());
                    let workdir = explicit_workdir
                        .or(container.workdir.as_deref())
                        .filter(|w| !w.is_empty())
                        .unwrap_or("/");
                    if let Err(e) = chdir(workdir) {
                        if explicit_workdir.is_some() {
                            eprintln!("delonix: exec: cannot change directory to {workdir}: {e}");
                            // SAFETY: `_exit` in the forked grandchild: it must not run
                            // the parent's destructors or atexit handlers, and it never
                            // returns. 126 = "command cannot execute", the same code the
                            // confinement check below uses and what `docker exec` returns
                            // for a bad `-w`.
                            unsafe { libc::_exit(126) };
                        }
                    }
                    // `exec -d`: daemonize so the backgrounded command outlives the
                    // CLI cleanly — a new session detaches it from the operator's
                    // controlling terminal (no SIGHUP when that terminal closes),
                    // and stdio goes to the container's `/dev/null` so it neither
                    // reads from nor writes to the terminal the CLI just returned.
                    // `-d` is mutually exclusive with `-t`, so there is never a pty
                    // here. Docker `exec -d` has the same shape.
                    if overrides.detach {
                        // SAFETY: `setsid` takes no arguments and only detaches this
                        // forked grandchild into a new session; `dup2`/`close` act on
                        // the `/dev/null` fd opened just below (if the open failed we
                        // simply keep the inherited fds).
                        unsafe { libc::setsid() };
                        if let Ok(devnull) =
                            open("/dev/null", OFlag::O_RDWR | OFlag::O_CLOEXEC, Mode::empty())
                        {
                            // SAFETY: `devnull` is the fd just opened; `dup2` onto
                            // 0/1/2 is valid and `devnull` is closed once when it is
                            // not itself one of the std fds.
                            unsafe {
                                libc::dup2(devnull, 0);
                                libc::dup2(devnull, 1);
                                libc::dup2(devnull, 2);
                                if devnull > 2 {
                                    libc::close(devnull);
                                }
                            }
                        }
                    }
                    // `stdin_null`: an `exec` without `-i` reads nothing from the
                    // operator. Without it the command inherited the terminal, so
                    // `exec c cat` waited on the keyboard and a piped stdin was
                    // consumed by a command that was never asked to read it.
                    if overrides.stdin_null && pty_sock.is_none() {
                        stdin_to_devnull();
                    }
                    // `output_fd`: the caller's pipe as this command's stdout and
                    // stderr. The pipe's own fd is O_CLOEXEC, so only the two
                    // copies made here survive the exec below.
                    if let Some(out) = overrides.output_fd {
                        // SAFETY: `out` is an fd the caller opened and keeps open
                        // until this exec returns; it was inherited through both
                        // forks. `dup2` onto 1 and 2 is valid for any open fd.
                        unsafe {
                            libc::dup2(out, 1);
                            libc::dup2(out, 2);
                        }
                    }
                    // pty: allocates in the container's devpts, sends the master to the parent, and
                    // uses the slave as stdio (new session + controlling terminal).
                    if let Some((sp, sc)) = pty_sock {
                        // SAFETY: `sp` is the parent's end of the pty socketpair; the
                        // grandchild's copy is closed once and never used.
                        unsafe { libc::close(sp) }; // the grandchild only uses its own side
                        if let Some((m, s, _path)) = open_pty_in_container() {
                            copy_winsize(0, s);
                            send_fd(sc, m);
                            // SAFETY: `m`, `s` were just returned by `open_pty_in_container`
                            // and `sc` is the grandchild's socketpair end; each is closed once
                            // (`s` only when it is not already one of 0/1/2); `setsid`,
                            // `TIOCSCTTY` and `dup2` take plain integers.
                            unsafe {
                                libc::close(m);
                                libc::close(sc);
                                libc::setsid();
                                libc::ioctl(s, libc::TIOCSCTTY as _, 0);
                                libc::dup2(s, 0);
                                libc::dup2(s, 1);
                                libc::dup2(s, 2);
                                if s > 2 {
                                    libc::close(s);
                                }
                            }
                        } else {
                            // SAFETY: `sc` is the grandchild's socketpair end, closed once on
                            // this failure path.
                            unsafe { libc::close(sc) };
                        }
                    }
                    // The user this exec will become (`-u`, else the container's
                    // own) — computed here so `apply_env` can derive `HOME` from
                    // its passwd entry, matching the init. `-u 0`/no-user ⇒ uid 0.
                    let exec_user = overrides
                        .user
                        .or_else(|| container.run_uid.map(|u| (u, container.run_gid)));
                    // #1084: the user switch runs BEFORE the capability drop, as in
                    // the init (`switch_user_keeping_caps`). It ran after it, so in a
                    // container started with `--cap-drop ALL` CAP_SETUID/CAP_SETGID
                    // were gone and `exec -u 10001` failed with `setgid`/`setuid`
                    // failed — Docker and Podman switch first. The process still
                    // reaches the program with the container's confinement: the
                    // drop and the filter below run after the switch, and the
                    // `execve` of a non-root uid recomputes its capabilities.
                    // `--user` (CRI `RunAsUser`/`RunAsUserName`): the `exec` runs as the
                    // SAME user as the init process — it is what the CRI conformance
                    // checks (`execSync id -u` == RunAsUser). Without this, the `exec`
                    // always stayed uid 0 of the userns and `id -u` reported 0. setgid
                    // BEFORE setuid (after dropping the uid one can no longer change group).
                    // `exec -u` overrides the container's own user for this call only
                    // (`exec_user` was bound above, before `apply_env`, so HOME could
                    // be derived from this user's passwd entry).
                    // Supplementary groups, exactly as the init got them. An `exec`
                    // is supposed to look like the container from the inside, and
                    // the CRI checks precisely that — `execSync id -G` is how the
                    // conformance suite reads a container's groups, there being no
                    // other way in. Without this the exec kept the CALLER's groups,
                    // which show up as a row of 65534 (unmapped in the userns): not
                    // just the wrong answer, a small leak of the host's identity.
                    // Reset supplementary groups UNCONDITIONALLY — even with an
                    // empty `group_add`, so the exec never inherits the CALLER's
                    // host groups. An empty list clears them; skipping the call
                    // left a row of 65534 (unmapped in the userns) — the wrong
                    // answer and a small leak of the host's identity. The uid!=0
                    // branch below re-sets groups (with the primary gid), so this
                    // only has to cover the root / no-user-switch path.
                    if exec_user.filter(|(u, _)| *u != 0).is_none() {
                        // Root / no uid switch: the container's own `--group-add`
                        // plus, for an explicit `-u 0`, root's supplementary
                        // groups from the image's `/etc/group` (docker lists them
                        // for `exec -u 0`; an empty `exec_supp_groups` — a plain
                        // exec with no `-u` — keeps the prior behavior exactly).
                        let mut groups = container.group_add.clone();
                        groups.extend_from_slice(&exec_supp_groups);
                        groups.sort_unstable();
                        groups.dedup();
                        // SAFETY: gids mapped in the container's userns; we are root there.
                        // A zero-length list with a dangling-but-valid ptr clears groups.
                        if unsafe { libc::setgroups(groups.len(), groups.as_ptr()) } != 0 {
                            // EPERM here means the exec target dropped CAP_SETGID
                            // (e.g. `drop ALL capabilities`): there are no host
                            // groups left to clear and nothing we can do — and the
                            // message must NOT leak onto the container's stderr,
                            // which critest captures (CRI-F2, «dropping ALL
                            // capabilities»). Only a genuinely unexpected error warns.
                            let err = std::io::Error::last_os_error();
                            if err.raw_os_error() != Some(libc::EPERM) {
                                eprintln!("delonix: exec setgroups({groups:?}) failed: {err}");
                            }
                        }
                    }
                    if let Some((uid, gid)) = exec_user.filter(|(u, _)| *u != 0) {
                        let gid = gid.unwrap_or(uid);
                        // Primary gid + `--group-add` + the `-u` user's
                        // supplementary groups from the image's `/etc/group`
                        // (getgrouplist parity with docker/podman `exec -u`).
                        let mut groups: Vec<u32> = vec![gid];
                        groups.extend_from_slice(&container.group_add);
                        groups.extend_from_slice(&exec_supp_groups);
                        groups.sort_unstable();
                        groups.dedup();
                        // Keeps the capability sets across the switch so the
                        // drop below still narrows them, as the init does.
                        // `false`: a groups failure stays off the exec's stderr,
                        // which `ExecSync` returns verbatim.
                        if let Err(e) = switch_user_keeping_caps(uid, gid, &groups, false) {
                            eprintln!("delonix: exec {e}");
                            // SAFETY: `_exit` in the forked child: it must not run the
                            // parent's destructors or atexit handlers.
                            unsafe { libc::_exit(126) };
                        }
                    }
                    // ALWAYS, even for a container created with NO_NEW_PRIVS off.
                    //
                    // An `exec` is a fresh process the operator starts, not the
                    // workload's own pid 1, so being stricter than the container
                    // costs nothing real — and the alternative was measured to
                    // cost plenty: making this conditional while
                    // `verify_confinement` below still demanded NNP made every
                    // `exec` into such a container abort with 126, which showed
                    // up as four unrelated seccomp specs failing.
                    set_no_new_privs();
                    // Mirrors the INIT's confinement (see `spawn`): a `--privileged`
                    // container keeps ALL caps also in `exec` — without
                    // this, `exec` always fell back to the default set (KEPT_CAPS, without
                    // CAP_NET_ADMIN), and debugging a Kind node from inside (`nft`,
                    // `iptables`) gave "Operation not permitted" even though the init
                    // had the caps. Docker/podman: `exec` inherits the container's profile.
                    // `exec --privileged` (`overrides.privileged`) elevates THIS
                    // call to the full set on top of the container's own profile —
                    // OR-ed, never subtracted, so a non-privileged container keeps
                    // its reduced default for every exec that does NOT pass the
                    // flag. Docker `exec --privileged`.
                    let effective_privileged = container.privileged || overrides.privileged;
                    let exec_keep = if effective_privileged {
                        all_caps_mask()
                    } else {
                        resolve_cap_keep(&container.cap_drop, &container.cap_add)
                    };
                    // `exec` mirrors the container's single-mask confinement
                    // (an OCI bundle's distinct sets belong to its init, not to
                    // a later `exec`), so the from_keep form keeps this path
                    // byte-for-byte: inheritable 0, ambient unraised.
                    drop_capabilities(&CapSets::from_keep(exec_keep)); // same confinement
                    let exec_unconf =
                        effective_privileged || container.seccomp.as_deref() == Some("unconfined");
                    // The `exec` mirrors the container's profile, like it
                    // mirrors its capabilities: a process that could run inside
                    // the container must not be more permitted just because it
                    // arrived through `exec`.
                    let exec_profile = container.seccomp_profile.clone();
                    // `keep_privs: false` ALWAYS here, even for a container
                    // created with NO_NEW_PRIVS off. Two reasons, and the second
                    // is the one that bit: the privileged install needs
                    // CAP_SYS_ADMIN and this runs AFTER `drop_capabilities`, so
                    // it could only ever fail; and its fallback warning would go
                    // to the EXEC's stderr — which callers read. `ExecSync` in
                    // the CRI returns stderr verbatim and the conformance suite
                    // compares it to an exact string, so one line of well-meant
                    // diagnostics failed a dozen unrelated specs.
                    apply_seccomp(
                        exec_unconf,
                        container.seccomp.as_deref() == Some("detect"),
                        false,
                        exec_profile.as_deref(),
                    );
                    // FAIL-CLOSED: the `exec` process must stay as confined as
                    // the container's init; aborts if some control failed silently.
                    if !insecure_besteffort() {
                        // The filter above installs NO_NEW_PRIVS whatever the container's own
                        // policy, so that is what to verify — asserting the container's
                        // `false` here would check a claim this process never made.
                        if let Err(e) = verify_confinement(!exec_unconf, exec_keep, true) {
                            eprintln!("delonix: exec confinement NOT verified ({e}); aborting");
                            // SAFETY: `_exit` in the forked child: it must not run the parent's
                            // destructors or atexit handlers, and it never returns.
                            unsafe { libc::_exit(126) };
                        }
                    }
                    // `exec -e`: extra env applied ON TOP of the container's own,
                    // for this call only — never persisted to `Container.env`.
                    let exec_env: Vec<String> = if overrides.extra_env.is_empty() {
                        container.env.clone()
                    } else {
                        let mut v = container.env.clone();
                        v.extend(overrides.extra_env.iter().cloned());
                        v
                    };
                    apply_env(
                        &container.name,
                        &exec_env,
                        exec_user.map(|(u, _)| u).unwrap_or(0),
                    );
                    // `exec --privileged` drops MAC confinement for this call too,
                    // the same way it drops the seccomp filter and the cap limit —
                    // otherwise an AppArmor profile would still gate the elevated
                    // command. Skipped ONLY when the flag was passed; a normal exec
                    // still inherits the container's profile, fail-closed.
                    if let (false, Some(p)) = (effective_privileged, &container.apparmor) {
                        // Same MAC confinement as the init process, and equally
                        // fatal: an `exec` that silently escapes the container's
                        // profile is a hole in the confinement of a container
                        // that IS confined.
                        if let Err(e) = apply_apparmor(p) {
                            eprintln!("delonix: exec --apparmor {p}: {e}. Not running unconfined.");
                            std::process::exit(126);
                        }
                    }
                    // `execvp` only returns when it failed. Say why, as the
                    // container's own init does: a bare 127 with nothing on
                    // stderr (measured: `exec <c> id` in an image whose PATH
                    // had lost /usr/bin) reads as the command having run and
                    // printed nothing.
                    let Err(err) = execvp(&cargv[0], &cargv);
                    report_exec_failure(&cargv[0], err);
                    // SAFETY: `_exit` in the forked child: it must not run the parent's
                    // destructors or atexit handlers, and it never returns.
                    unsafe { libc::_exit(exec_failure_code(err)) };
                }
                Ok(ForkResult::Parent { child }) => {
                    // the middle does not hold the pty/socket (otherwise the master never gives EOF).
                    if let Some((sp, sc)) = pty_sock {
                        // SAFETY: the middle process holds copies of both socketpair ends it
                        // never uses; each is closed once so the master can reach EOF.
                        unsafe {
                            libc::close(sp);
                            libc::close(sc);
                        }
                    }
                    let code = wait_grandchild_deadline(child, overrides.timeout_secs);
                    // SAFETY: `_exit` in the forked child: it must not run the parent's
                    // destructors or atexit handlers, and it never returns.
                    unsafe { libc::_exit(code & 0xff) };
                }
                // SAFETY: `_exit` in the forked child: it must not run the parent's destructors
                // or atexit handlers, and it never returns.
                Err(_) => unsafe { libc::_exit(126) },
            }
        }
        ForkResult::Parent { child } => {
            // BUG FOUND: `fds` (the ns fds opened above, in the PARENT) were
            // never closed on this branch. Only the CHILD closes its copies
            // (via `OwnedFd::from_raw_fd` before `setns`) — the PARENT's
            // copies leaked for the rest of this (typically long-running:
            // CLI process, or the CRI server) process's life. `O_CLOEXEC`
            // only helps across an `execve` of THIS process, which a
            // persistent caller may never do. Worse than an fd leak: each
            // leaked fd PINS the referenced namespace alive (mnt/net/pid/
            // user) even after the container dies, blocking its teardown.
            // Symmetric with `mount_live`/`unmount_live`, which already get
            // this right via `OwnedFd` (through `open_container_ns`).
            for (_, fd) in &fds {
                // SAFETY: the parent's copies of the namespace fds opened above; the child
                // closes its own through `OwnedFd`, the parent closes these exactly once.
                unsafe { libc::close(*fd) };
            }
            // `exec -d`: the launch is done — the middle process is already in the
            // container's namespaces and has forked the grandchild that execs the
            // command. Return now instead of waiting for it. The caller (the CLI)
            // exits right after, so the middle reparents to init, reaps the
            // grandchild, and _exits; the grandchild itself runs on inside the
            // container's PID namespace, reparented to its PID 1. `docker exec -d`
            // likewise returns before the command finishes and prints nothing. A
            // detached exec never allocates a pty (it conflicts with `-t`), so
            // there is nothing to drain below.
            if overrides.detach {
                return Ok(0);
            }
            if let Some((sp, sc)) = pty_sock {
                // SAFETY: `sc` is the child's end; the parent's copy is closed once.
                unsafe { libc::close(sc) }; // the parent receives on its side
                let master = recv_fd(sp);
                // SAFETY: `sp` is ours and closed once, after `recv_fd` returned; the received
                // master is a separate fd.
                unsafe { libc::close(sp) };
                if let Some(m) = master {
                    let follow = FollowWinsize::start(m);
                    // the parent talks to the master: stdin→master and master→stdout, in raw mode.
                    let saved = set_raw_mode();
                    std::thread::spawn(move || pump_fd(m, 1)); // master -> stdout
                    std::thread::spawn(move || pump_fd(0, m)); // stdin -> master
                    let status = waitpid(child, None).map_err(syserr("waitpid"));
                    drop(follow);
                    restore_mode(saved);
                    // SAFETY: `m` is the received master, closed once after both pump threads'
                    // child has exited.
                    unsafe { libc::close(m) };
                    return Ok(wait_to_code(status?));
                }
                // the grandchild could not allocate the pty: behaves as non-tty.
                let status = waitpid(child, None).map_err(syserr("waitpid"))?;
                Ok(wait_to_code(status))
            } else {
                let status = waitpid(child, None).map_err(syserr("waitpid"))?;
                Ok(wait_to_code(status))
            }
        }
    }
}

/// Runs a native HTTP/TCP health probe INSIDE the container's network namespace
/// and returns an exit-style code: 0 healthy, non-zero unhealthy, 137 if the
/// deadline killed it. The ENGINE does the probe itself — a `connect()` to
/// `127.0.0.1:port`, optionally an HTTP `GET <path>` — so an image that ships no
/// `/bin/sh` and no `curl`/`wget`/`nc` (a distroless) can still be health-checked
/// (review 2026-11-04). It hits the container's own loopback, exactly where a
/// probe that ran inside it would, and exactly where a server bound to
/// `0.0.0.0`/`127.0.0.1` listens.
///
/// The namespace join mirrors [`exec_with`]: enter the container's USER ns first
/// (to gain caps over the net ns it owns, created OR inherited), then its NET ns
/// — nothing else, a loopback connect needs neither mnt nor pid. The probe runs
/// in a forked child, the SOLE child of the caller (the health monitor process,
/// or the CLI), so the deadline wait that would kill it also reaps it — nothing
/// is orphaned, the same property the exec-form path has.
pub fn health_probe_net(
    container: &Container,
    port: u16,
    http_path: Option<&str>,
    timeout_secs: u64,
) -> Result<i32> {
    let pid = container
        .pid
        .filter(|p| safe_to_signal(*p, container.pid_starttime))
        .ok_or_else(|| Error::NotRunning(container.short_id().to_string()))?;
    use std::os::unix::fs::MetadataExt;
    let self_pid = std::process::id();
    // USER before NET: joining the net ns owned by the container's userns needs
    // caps in that userns, which setns(user) grants. Skip either if we already
    // share it (same inode) — a host-networked container shares `net`.
    let mut fds: Vec<i32> = Vec::new();
    for ns in ["user", "net"] {
        let target = format!("/proc/{pid}/ns/{ns}");
        let mine = format!("/proc/{self_pid}/ns/{ns}");
        if let (Ok(a), Ok(b)) = (std::fs::metadata(&target), std::fs::metadata(&mine)) {
            if a.ino() == b.ino() {
                continue;
            }
        }
        let fd = open(
            target.as_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(syserr("open ns"))?;
        fds.push(fd);
    }
    let http_owned = http_path.map(str::to_string);
    // SAFETY: fork from a caller single-threaded at this point (the health
    // monitor process, or the CLI). The child makes syscalls and ONE `format!`
    // (malloc, which `fork` resets) and leaves via `_exit` — no stderr, no env,
    // none of the std locks `fork` does not reset.
    match unsafe { fork() }.map_err(syserr("fork"))? {
        ForkResult::Child => {
            for fd in &fds {
                // SAFETY: inherited ns fd; `OwnedFd` closes it after the setns.
                let owned = unsafe { OwnedFd::from_raw_fd(*fd) };
                if setns(owned, CloneFlags::empty()).is_err() {
                    // SAFETY: `_exit` in the forked child — 1 reads as unhealthy.
                    unsafe { libc::_exit(1) };
                }
            }
            let code = probe_loopback(port, http_owned.as_deref(), timeout_secs);
            // SAFETY: `_exit` in the forked child; must not run the parent's destructors.
            unsafe { libc::_exit(code) };
        }
        ForkResult::Parent { child } => {
            for fd in &fds {
                // SAFETY: the parent's copies of the ns fds, each closed exactly once
                // (the child closes its own via `OwnedFd`). A leaked fd pins the ns.
                unsafe { libc::close(*fd) };
            }
            // The child bounds itself with socket timeouts; the parent's deadline
            // is the backstop (+1s so the child's own timeout fires first and
            // returns a real verdict rather than a kill).
            Ok(wait_grandchild_deadline(
                child,
                Some(timeout_secs.saturating_add(1)),
            ))
        }
    }
}

/// The actual loopback probe, run by the child of [`health_probe_net`] AFTER it
/// has joined the container's net namespace. `None` path → a bare TCP connect
/// (healthy iff the handshake completes); `Some(path)` → an HTTP `GET`, healthy
/// on a 2xx/3xx. Returns 0 (healthy) or 1 (unhealthy). All syscalls so it is
/// safe in the forked child; the one allocation is the request string.
fn probe_loopback(port: u16, http_path: Option<&str>, timeout_secs: u64) -> i32 {
    let secs = timeout_secs.min(3600);
    // SAFETY: a sequence of socket syscalls on a loopback address; `fd` is owned
    // here and closed on every path, and the structs are stack-local.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return 1;
        }
        let mut addr: libc::sockaddr_in = std::mem::zeroed();
        addr.sin_family = libc::AF_INET as libc::sa_family_t;
        addr.sin_port = port.to_be();
        addr.sin_addr.s_addr = 0x7f00_0001u32.to_be(); // 127.0.0.1, network order
        let addr_len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        // Non-blocking connect + poll: a blocking connect to a firewalled port
        // could hang past the deadline, which the whole feature exists to bound.
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        let rc = libc::connect(fd, std::ptr::addr_of!(addr).cast(), addr_len);
        if rc != 0 {
            if *libc::__errno_location() != libc::EINPROGRESS {
                libc::close(fd);
                return 1;
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            if libc::poll(&mut pfd, 1, (secs * 1000) as libc::c_int) <= 0 {
                libc::close(fd); // timeout or error
                return 1;
            }
            let mut so_err: libc::c_int = 0;
            let mut l = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                std::ptr::addr_of_mut!(so_err).cast(),
                &mut l,
            );
            if so_err != 0 {
                libc::close(fd);
                return 1;
            }
        }
        // Connected. A bare TCP probe is already satisfied.
        let Some(path) = http_path else {
            libc::close(fd);
            return 0;
        };
        // Blocking again, now with a send/recv timeout for the HTTP exchange.
        libc::fcntl(fd, libc::F_SETFL, flags);
        let tv = libc::timeval {
            tv_sec: secs as libc::time_t,
            tv_usec: 0,
        };
        let tvp = std::ptr::addr_of!(tv).cast();
        let tvl = std::mem::size_of::<libc::timeval>() as libc::socklen_t;
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDTIMEO, tvp, tvl);
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVTIMEO, tvp, tvl);
        // HTTP/1.0 + `Connection: close`: no keep-alive to unwind, the server
        // closes after one response, and the status line is all a probe reads.
        let req = format!(
            "GET {path} HTTP/1.0\r\nHost: localhost\r\nUser-Agent: delonix-health\r\nConnection: close\r\n\r\n"
        );
        let bytes = req.as_bytes();
        let mut off = 0usize;
        while off < bytes.len() {
            let n = libc::write(fd, bytes[off..].as_ptr().cast(), bytes.len() - off);
            if n <= 0 {
                libc::close(fd);
                return 1;
            }
            off += n as usize;
        }
        let mut buf = [0u8; 256];
        let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
        libc::close(fd);
        if n <= 0 {
            return 1;
        }
        let got = &buf[..n as usize];
        let end = got
            .iter()
            .position(|&b| b == b'\r' || b == b'\n')
            .unwrap_or(got.len());
        i32::from(!http_status_healthy(&got[..end]))
    }
}

/// Whether an HTTP status line (`HTTP/1.1 200 OK`) is a healthy probe response:
/// any 2xx or 3xx, the range `curl -f` treats as success. PURE.
fn http_status_healthy(status_line: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(status_line) else {
        return false;
    };
    matches!(
        s.split_whitespace().nth(1).and_then(|c| c.parse::<u16>().ok()),
        Some(c) if (200..400).contains(&c)
    )
}

// ----------------------------------------------------------------------------
// Volume hot-plug (zero-downtime): mount/unmount in a RUNNING container
// ----------------------------------------------------------------------------
//
// The kernel's new mount API (open_tree/move_mount, Linux 5.2+; mount_setattr
// 5.12+) allows mounting in a live container without stopping it. The key problem is the
// ROOTLESS model: after the `pivot_root` the source (host path) is NO longer
// visible inside the container's mnt ns, and the container's userns does not command the
// host's mnt ns. Solution (works in rootless AND root):
//   1. setns(user) → enter the container's userns (gain CAP_SYS_ADMIN there)
//   2. unshare(CLONE_NEWNS) → new mnt ns, a COPY of the host's (source visible),
//      but OWNED by the container's userns
//   3. open_tree(CLONE) → clone the source subtree into a DETACHED mount (fd)
//   4. setns(mnt) → enter the container's REAL mnt ns (root = container root)
//   5. move_mount(fd, target) → attach the mount; the same userns owns source and
//      destination, so the kernel authorizes it
// All in the child of a fork (single-threaded, requirement of setns(user)).

const OPEN_TREE_CLONE: libc::c_uint = 1;
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x0000_0004;
const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;
const MOUNT_ATTR_NODEV: u64 = 0x0000_0004;

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

/// `open_tree(AT_FDCWD, src, OPEN_TREE_CLONE [|AT_RECURSIVE])` → fd of a detached mount
/// (copy of the subtree covering `src`). Error if the kernel does not support it.
fn open_tree_clone(src: &str, recursive: bool) -> nix::Result<OwnedFd> {
    let c = CString::new(src).map_err(|_| nix::errno::Errno::EINVAL)?;
    let mut flags = OPEN_TREE_CLONE | (OFlag::O_CLOEXEC.bits() as libc::c_uint);
    if recursive {
        flags |= libc::AT_RECURSIVE as libc::c_uint;
    }
    // SAFETY: syscall with a valid path (NUL-terminated CString) and valid flags.
    let fd = unsafe { libc::syscall(libc::SYS_open_tree, libc::AT_FDCWD, c.as_ptr(), flags) };
    if fd < 0 {
        return Err(nix::errno::Errno::last());
    }
    // SAFETY: fd >= 0 returned by the kernel, with ownership transferred to the OwnedFd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// `move_mount(dfd, "", AT_FDCWD, target, MOVE_MOUNT_F_EMPTY_PATH)` → attaches the
/// detached mount `dfd` at `target` (resolved against the current root).
fn move_mount_to(dfd: RawFd, target: &str) -> nix::Result<()> {
    let empty = CString::new("").unwrap();
    let c = CString::new(target).map_err(|_| nix::errno::Errno::EINVAL)?;
    // SAFETY: valid dfd, NUL-terminated paths, valid flag.
    let r = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            dfd,
            empty.as_ptr(),
            libc::AT_FDCWD,
            c.as_ptr(),
            MOVE_MOUNT_F_EMPTY_PATH,
        )
    };
    if r < 0 {
        return Err(nix::errno::Errno::last());
    }
    Ok(())
}

/// `mount_setattr(dfd, "", AT_EMPTY_PATH|AT_RECURSIVE, &attr)` — fixes attributes
/// (nosuid/nodev always, rdonly optional) on the detached mount before attaching it.
fn mount_setattr_fd(dfd: RawFd, attr_set: u64) -> nix::Result<()> {
    let empty = CString::new("").unwrap();
    let attr = MountAttr {
        attr_set,
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    // SAFETY: valid dfd, struct of the declared size, valid flags.
    let r = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            dfd,
            empty.as_ptr(),
            (libc::AT_EMPTY_PATH | libc::AT_RECURSIVE) as libc::c_uint,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    if r < 0 {
        return Err(nix::errno::Errno::last());
    }
    Ok(())
}

/// Opens the fd of a container namespace, skipping it if we ALREADY share it (same
/// inode) — joining it afterward would give EPERM. Returns `Ok(None)` if already shared.
fn open_container_ns(pid: i32, ns: &str) -> Result<Option<OwnedFd>> {
    use std::os::unix::fs::MetadataExt;
    let target = format!("/proc/{pid}/ns/{ns}");
    let mine = format!("/proc/{}/ns/{ns}", std::process::id());
    if let (Ok(a), Ok(b)) = (std::fs::metadata(&target), std::fs::metadata(&mine)) {
        if a.ino() == b.ino() {
            return Ok(None);
        }
    }
    let fd = open(
        target.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(syserr("open ns"))?;
    // SAFETY: fd >= 0 from the kernel; ownership transferred to the OwnedFd.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// What [`mount_live`] actually did — which decides whether there is anything
/// for [`unmount_live`] to undo.
///
/// Without this distinction a caller records a volume it never stacked, and the
/// matching hot-UNPLUG then detaches the mount the ENGINE put there: a
/// `--volume-add /sys/fs/bpf:/sys/fs/bpf` followed by `--volume-rm` would leave
/// a privileged container with no `/sys/fs/bpf` at all, destroying something
/// the caller never added. So the outcome is returned rather than swallowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveMount {
    /// A new mount was attached at the target. `unmount_live` undoes exactly it.
    Attached,
    /// The target ALREADY carried this exact object, so nothing was stacked —
    /// only the caller's `readonly`/`propagation` were applied. There is
    /// nothing for `unmount_live` to undo, and the caller must not record it.
    AlreadyPresent,
}

/// The child's `_exit` code for [`LiveMount::AlreadyPresent`]. Outside the
/// band the failure codes use (120–125), so a new failure cannot collide with
/// it by accident.
const MOUNT_LIVE_ALREADY_PRESENT: i32 = 10;

/// Mounts a bind-volume in a RUNNING container, without stopping it (hot-plug). See the
/// module comment for the setns/unshare/open_tree/move_mount sequence.
///
/// Like [`bind_sys_mounts`] on the start-up path, this REFUSES to stack a
/// second mount on a point that already carries the very same object — and for
/// the same measured reason. `setup_rootfs` hands a privileged container its
/// `/sys` (a recursive bind of the host's, when the user ns does not own the
/// netns) and its own `cgroup2`, and neither is in `container.mounts`; the only
/// collision check on the way here is `container update`'s, which compares
/// against that RECORDED list and so never sees them. Measured on this host,
/// hot-plugging onto what the engine itself delivered:
///
/// ```text
/// $ delonix container update <c> --volume-add /sys/fs/bpf:/sys/fs/bpf
/// 4944 4939 / /sys/fs/bpf bpf rw,mode=700     <- the engine's, via /sys
/// 4960 4944 / /sys/fs/bpf bpf                 <- the hot-plug, stacked on it
/// => 2 entries at /sys/fs/bpf
/// ```
///
/// Two entries at one point: exactly the condition the Cilium agent refuses to
/// start on (`multiple mount points detected at /sys/fs/bpf`) and exactly what
/// the `/sys` fix exists to prevent — reachable again through a shipped CLI
/// surface, because that fix only ordered the START-UP path. `/sys/fs/cgroup`
/// measured the same way, and there the stacked mount also arrives WITHOUT the
/// `nsdelegate` the engine set, so the delegation a privileged container's
/// systemd depends on ends up shadowed by a plainer mount.
///
/// A caller asking for a DIFFERENT source at such a path still gets their mount
/// stacked on top — authoritative for every lookup, which is what they asked
/// for, and the documented limit `bind_sys_mounts` already carries: `umount2`
/// of a mount inherited from another namespace is `EINVAL` (measured), so there
/// is no detach-then-bind available for the inherited ones.
pub fn mount_live(container: &Container, m: &Mount) -> Result<LiveMount> {
    if !mount_target_safe(&m.target) {
        return Err(Error::UnsafeMountPath(format!(
            "unsafe mount target: {}",
            m.target
        )));
    }
    let pid = container
        .pid
        .filter(|p| safe_to_signal(*p, container.pid_starttime))
        .ok_or_else(|| Error::NotRunning(container.short_id().to_string()))?;
    require_mounted(container)?;
    let src_meta = std::fs::metadata(&m.source).map_err(|_| {
        Error::MountSourceMissing(format!("mount source does not exist: {}", m.source))
    })?;
    let src_is_dir = src_meta.is_dir();
    // Taken HERE, in the host context, to be compared against the target as
    // the CONTAINER sees it (by the child, once it is in the container's mnt
    // ns). `dev`+`ino` identify an inode across mount namespaces, so the two
    // stats are comparable even though no single process sees both paths.
    let src_id = {
        use std::os::unix::fs::MetadataExt;
        (src_meta.dev(), src_meta.ino())
    };
    // Whether anything is mounted at the target ALREADY, in the container's own
    // mount table — read here, in the parent, because the child cannot (see
    // `mount_entries_at_pid`). Inherited by the fork.
    let target_is_mounted = mount_entries_at_pid(pid, &m.target) > 0;

    // namespace fds (opened in the PARENT, in the host context; inherited by the fork).
    //
    // The `user` is ALWAYS opened, regardless of `container.userns` — `open_container_ns`
    // already returns `None` by inode comparison when the ns is the same as ours.
    // The `userns` field only says whether the container CREATED its own; the rootless ingress ones
    // INHERIT the holder's and end up with `userns=false` despite being in a userns
    // different from ours. Trusting the field, the `setns(user)` was skipped and the
    // following `unshare(NEWNS)` gave EPERM (without CAP_SYS_ADMIN in our userns) —
    // exactly the same bug that `exec` already had and fixed the same way
    // (see the `ns_list` comment in `exec`).
    let user_fd = open_container_ns(pid, "user")?;
    let mnt_fd = open_container_ns(pid, "mnt")?.ok_or_else(|| {
        Error::SharesHostMountNamespace(
            "container shares the host mnt ns — nothing to mount".into(),
        )
    })?;

    let mut attr = MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV;
    if m.readonly {
        attr |= MOUNT_ATTR_RDONLY;
    }
    let source = m.source.clone();
    let target = m.target.clone();
    // The child applies the caller's flags itself in the already-mounted case,
    // and `reflag_existing_mount` works off the whole `Mount`.
    let m_for_child = m.clone();

    // fork: the child stays single-threaded (requirement of setns(user)).
    // SAFETY: the child only does simple syscalls and `_exit`, without running destructors.
    match unsafe { fork() }.map_err(syserr("fork"))? {
        ForkResult::Child => {
            let fail = |code: i32, msg: &str| -> ! {
                eprintln!("delonix: mount_live: {msg}");
                // SAFETY: `_exit` in the forked child: it must not run the parent's destructors
                // or atexit handlers, and it never returns.
                unsafe { libc::_exit(code) }
            };
            // 1) enter the container's userns (gain CAP_SYS_ADMIN there).
            if let Some(u) = user_fd {
                if setns(u, CloneFlags::empty()).is_err() {
                    fail(125, "setns(user)");
                }
                // SAFETY: we have CAP_SETUID in the container's userns.
                unsafe {
                    libc::setgid(0);
                    libc::setuid(0);
                }
            }
            // 2) new mnt ns (copy of the host's) owned by the container's userns.
            if unshare(CloneFlags::CLONE_NEWNS).is_err() {
                fail(124, "unshare(NEWNS)");
            }
            // 3) clone the source subtree (visible: we still see the host's tree).
            let dfd = match open_tree_clone(&source, true) {
                Ok(f) => f,
                Err(e) => fail(
                    123,
                    &format!("open_tree: {e} (does the kernel support the new mount API?)"),
                ),
            };
            if mount_setattr_fd(dfd.as_raw_fd(), attr).is_err() {
                fail(122, "mount_setattr");
            }
            // 4) enter the container's REAL mnt ns (the root becomes the container's).
            if setns(mnt_fd, CloneFlags::CLONE_NEWNS).is_err() {
                fail(121, "setns(mnt)");
            }
            // 5) Is the engine's own mount already AT this point, delivering
            // this very object? Both conditions are required: a mount must
            // actually be at the point (established in the parent, inherited
            // here) so an ordinary bind onto an empty directory is never
            // mistaken for one, AND the target must be the same inode as the
            // source — which can only be stat'd here, now that this process is
            // in the container's mnt ns. `bind_sys_mounts` decides the
            // identical case the identical way at start-up.
            if target_is_mounted && same_object_as(&target, src_id) {
                // Nothing to stack, but the caller's `readonly`/`propagation`
                // must still take effect — a dropped `readonly` would be a
                // silent loss and a dropped `rshared` is what made the mount
                // measured in `bind_sys_mounts` useless.
                if reflag_existing_mount(&m_for_child).is_err() {
                    fail(
                        119,
                        "already mounted there, but its flags could not be applied",
                    );
                }
                // SAFETY: `_exit` in the forked child: it must not run the parent's
                // destructors or atexit handlers, and it never returns.
                unsafe { libc::_exit(MOUNT_LIVE_ALREADY_PRESENT) }
            }
            // 6) create the mount point (resolves against the root = container root).
            if src_is_dir {
                let _ = std::fs::create_dir_all(&target);
            } else {
                if let Some(p) = std::path::Path::new(&target).parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                let _ = std::fs::File::create(&target);
            }
            // 7) attach the detached mount at the target.
            if move_mount_to(dfd.as_raw_fd(), &target).is_err() {
                fail(120, "move_mount");
            }
            // SAFETY: `_exit` in the forked child: it must not run the parent's destructors or
            // atexit handlers, and it never returns.
            unsafe { libc::_exit(0) }
        }
        ForkResult::Parent { child } => {
            let status = waitpid(child, None).map_err(syserr("waitpid"))?;
            match status {
                WaitStatus::Exited(_, 0) => Ok(LiveMount::Attached),
                WaitStatus::Exited(_, MOUNT_LIVE_ALREADY_PRESENT) => Ok(LiveMount::AlreadyPresent),
                WaitStatus::Exited(_, code) => Err(Error::LiveMountFailed(format!(
                    "failed to mount {} → {} in the live container (code {code})",
                    m.source, m.target
                ))),
                _ => Err(Error::LiveMountFailed("live mount interrupted".into())),
            }
        }
    }
}

/// Unmounts a bind-volume from a RUNNING container (hot-unplug). Enters the container's
/// mnt ns and does `umount2(target, MNT_DETACH)` (lazy: does not fail if busy).
pub fn unmount_live(container: &Container, target: &str) -> Result<()> {
    if !mount_target_safe(target) {
        return Err(Error::UnsafeMountPath(format!(
            "unsafe unmount target: {target}"
        )));
    }
    let pid = container
        .pid
        .filter(|p| safe_to_signal(*p, container.pid_starttime))
        .ok_or_else(|| Error::NotRunning(container.short_id().to_string()))?;
    require_mounted(container)?;
    // Always the `user` (skip-by-inode in `open_container_ns`) — see the extensive
    // note in `mount_live`: `container.userns` is not the same as "is in a
    // userns different from mine".
    let user_fd = open_container_ns(pid, "user")?;
    let mnt_fd = open_container_ns(pid, "mnt")?.ok_or_else(|| {
        Error::SharesHostMountNamespace("container shares the host mnt ns".into())
    })?;
    let target = target.to_string();

    // SAFETY: the child only does simple syscalls and `_exit`.
    match unsafe { fork() }.map_err(syserr("fork"))? {
        ForkResult::Child => {
            if let Some(u) = user_fd {
                if setns(u, CloneFlags::empty()).is_err() {
                    // SAFETY: `_exit` in the forked child: it must not run the parent's
                    // destructors or atexit handlers, and it never returns.
                    unsafe { libc::_exit(125) };
                }
                // SAFETY: integer syscalls; after `setns(user)` this process holds
                // CAP_SETUID/CAP_SETGID in the container's user namespace.
                unsafe {
                    libc::setgid(0);
                    libc::setuid(0);
                }
            }
            if setns(mnt_fd, CloneFlags::CLONE_NEWNS).is_err() {
                // SAFETY: `_exit` in the forked child: it must not run the parent's destructors
                // or atexit handlers, and it never returns.
                unsafe { libc::_exit(121) };
            }
            match umount2(target.as_str(), MntFlags::MNT_DETACH) {
                // SAFETY: `_exit` in the forked child: it must not run the parent's destructors
                // or atexit handlers, and it never returns.
                Ok(()) => unsafe { libc::_exit(0) },
                // SAFETY: `_exit` in the forked child: it must not run the parent's destructors
                // or atexit handlers, and it never returns.
                Err(_) => unsafe { libc::_exit(119) },
            }
        }
        ForkResult::Parent { child } => {
            let status = waitpid(child, None).map_err(syserr("waitpid"))?;
            match status {
                WaitStatus::Exited(_, 0) => Ok(()),
                _ => Err(Error::LiveUnmountFailed(format!(
                    "failed to unmount {target} in the live container"
                ))),
            }
        }
    }
}

// ----------------------------------------------------------------------------
// CPU priority (nice/renice) — QoS #6
// ----------------------------------------------------------------------------

/// Gathers a container's (host) PIDs: first via `cgroup.procs` (precise);
/// if missing (rootless without cgroup delegation), does a BFS over the process tree
/// from the init's `pid`, reading the `ppid` (field 4 of `/proc/<pid>/stat`).
fn container_pids(container: &Container) -> Vec<i32> {
    if let Ok(procs) = std::fs::read_to_string(format!("{}/cgroup.procs", container.cgroup())) {
        let v: Vec<i32> = procs
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect();
        if !v.is_empty() {
            return v;
        }
    }
    let Some(root) = container.pid else {
        return Vec::new();
    };
    // ppid→[children] map from /proc, then BFS from the init.
    let mut children: std::collections::HashMap<i32, Vec<i32>> = std::collections::HashMap::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                // field 4 (ppid) comes AFTER the `comm` in parentheses — slice after ')'.
                if let Some(rest) = stat.rsplit(')').next() {
                    let f: Vec<&str> = rest.split_whitespace().collect();
                    if let Some(ppid) = f.get(1).and_then(|s| s.parse::<i32>().ok()) {
                        children.entry(ppid).or_default().push(pid);
                    }
                }
            }
        }
    }
    let mut out = vec![root];
    let mut queue = vec![root];
    while let Some(p) = queue.pop() {
        if let Some(kids) = children.get(&p) {
            for &k in kids {
                out.push(k);
                queue.push(k);
            }
        }
    }
    out
}

/// Applies a CPU priority (`nice`) to the WHOLE process tree of a
/// RUNNING container (live renice). Best-effort: lowering priority (positive nice)
/// works without privilege; raising (negative) requires `CAP_SYS_NICE`/root,
/// so individual failures do not abort. Returns `(applied, total)`.
pub fn set_priority(container: &Container, nice: i32) -> Result<(usize, usize)> {
    let nice = nice.clamp(-20, 19);
    let pid = container
        .pid
        .filter(|p| safe_to_signal(*p, container.pid_starttime))
        .ok_or_else(|| Error::NotRunning(container.short_id().to_string()))?;
    let _ = pid;
    let pids = container_pids(container);
    if pids.is_empty() {
        return Err(Error::NoProcesses("no processes in the container".into()));
    }
    let mut applied = 0usize;
    for p in &pids {
        // SAFETY: setpriority with PRIO_PROCESS and a valid pid; no memory effects.
        let r = unsafe { libc::setpriority(libc::PRIO_PROCESS, *p as libc::id_t, nice) };
        if r == 0 {
            applied += 1;
        }
    }
    Ok((applied, pids.len()))
}

// ----------------------------------------------------------------------------
// Lifecycle: stop / remove
// ----------------------------------------------------------------------------

/// Stops a container: `SIGTERM`, waits up to `timeout_secs`, then `SIGKILL`.
/// How long [`stop`] waits, in 100 ms ticks, for a SIGKILLed process to actually
/// exit before it records the stop anyway.
const KILL_EXIT_WAIT_TICKS: u64 = 300;

/// `true` once `pid` is no longer this container's process: gone, recycled by
/// another process, or a zombie. A zombie has finished exiting — all that is left
/// is its parent's `waitpid`, and waiting on it from here could last as long as
/// that parent does.
fn process_gone(pid: i32, starttime: Option<u64>) -> bool {
    if !safe_to_signal(pid, starttime) {
        return true;
    }
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rfind(')')
                .and_then(|i| s[i + 1..].split_whitespace().next().map(|f| f == "Z"))
        })
        .unwrap_or(true)
}

/// Polls [`process_gone`] every 100 ms, up to `ticks` times. `true` once the
/// process is gone; `false` when the budget ran out with it still there.
fn wait_until_gone(pid: i32, starttime: Option<u64>, ticks: u64) -> bool {
    let mut waited = 0u64;
    while !process_gone(pid, starttime) && waited < ticks {
        std::thread::sleep(Duration::from_millis(100));
        waited += 1;
    }
    process_gone(pid, starttime)
}

/// What a process that outlived its SIGKILL is doing, for the error that says
/// so: its state letter and the kernel function it sleeps in (`/proc/<pid>/wchan`),
/// e.g. `state D in wb_wait_for_completion`. Empty when `/proc` has no answer.
fn exit_blocker(pid: i32) -> String {
    let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rfind(')')
                .and_then(|i| s[i + 1..].split_whitespace().next().map(str::to_string))
        });
    let wchan = std::fs::read_to_string(format!("/proc/{pid}/wchan"))
        .ok()
        .filter(|w| !w.is_empty() && w != "0");
    match (state, wchan) {
        (Some(st), Some(w)) => format!(" (state {st} in {w})"),
        (Some(st), None) => format!(" (state {st})"),
        _ => String::new(),
    }
}

/// Stops a running container: SIGTERM, `timeout_secs` for it to exit, then
/// SIGKILL.
///
/// **It returns once the process has EXITED, and past the bound it keeps the
/// record.** SIGKILL is delivered at once; the exit is not — the init is PID 1
/// of its own pid namespace, and its exit flushes the overlay's upper
/// filesystem to disk (`wb_wait_for_completion`, state `D`), for seconds on a
/// busy disk and minutes on a saturated one (measured 2026-09-29: SIGKILLed
/// `sleep` workloads still in D 3 to 4½ min after they were started, with
/// `/proc/pressure/io` at full 53 %).
///
/// It used to give up after the bound and record `Stopped` with no pid anyway.
/// The process was still there, and nothing named it: `rm -f` found a record
/// with no pid to signal, and a `restart` went on to start a second incarnation
/// next to the dying one — whose supervisor, reaping it at last, then wrote its
/// update over the new incarnation's record (the lost update #570 closed on the
/// store side; this closes the precondition). Now the record keeps the pid and
/// the error says so ([`Error::StillExiting`], DX-8101), the same answer `rm -f`
/// gives since #562; a retried `stop` finishes the job once the process is gone,
/// and the supervisor records the `Stopped` itself when it reaps it.
pub fn stop(
    store: &impl StateRepository<Container>,
    container: &mut Container,
    timeout_secs: u64,
) -> Result<()> {
    stop_waiting(
        store,
        container,
        timeout_secs,
        Signal::SIGTERM,
        Signal::SIGKILL,
        KILL_EXIT_WAIT_TICKS,
    )
}

/// Like [`stop`], but sends the signal with this number first instead of
/// `SIGTERM` (Docker `--stop-signal`). `SIGKILL` is still the escalation after
/// the grace period. Takes a raw signal number so the CLI need not depend on
/// `nix`; an unrecognized value falls back to `SIGTERM`.
pub fn stop_with_signal(
    store: &impl StateRepository<Container>,
    container: &mut Container,
    timeout_secs: u64,
    term_signal_num: i32,
) -> Result<()> {
    let term = Signal::try_from(term_signal_num).unwrap_or(Signal::SIGTERM);
    stop_waiting(
        store,
        container,
        timeout_secs,
        term,
        Signal::SIGKILL,
        KILL_EXIT_WAIT_TICKS,
    )
}

/// [`stop`] with the final signal and the exit-wait budget (100 ms ticks) as
/// parameters — the tests need a process that outlives its signal, and no
/// process outlives a SIGKILL on demand.
fn stop_waiting(
    store: &impl StateRepository<Container>,
    container: &mut Container,
    timeout_secs: u64,
    term_signal: Signal,
    kill_signal: Signal,
    exit_ticks: u64,
) -> Result<()> {
    let pid = container
        .pid
        .ok_or_else(|| Error::NotRunning(container.short_id().to_string()))?;
    let st = container.pid_starttime;
    // PID reuse protection: if the PID is no longer our process
    // (the kernel recycled it), we do NOT send signals — we only clean up the state.
    if !safe_to_signal(pid, st) {
        container.status = Status::Stopped;
        container.pid = None;
        persist_stop(store, container, pid, st)?;
        remove_container_cgroup(container);
        return Ok(());
    }
    let target = Pid::from_raw(pid);

    let _ = kill(target, term_signal);
    if !wait_until_gone(pid, st, timeout_secs * 10) {
        let _ = kill(target, kill_signal);
        // SIGKILL is delivered at once; the EXIT is not. `stop` returning while
        // the process still exists is what let a `start` run a second incarnation
        // next to a dying first one (measured 2026-09-17, pod member `sh` +
        // `nc -l`: the child in `D`, `wb_wait_for_completion`, for 1.5 to 6.8 s
        // after the SIGKILL). Docker's `stop` also returns only once the container
        // is gone. Bounded, so a process stuck in the kernel for good cannot hang
        // the CLI — and past the bound the record keeps the process (see [`stop`]).
        if !wait_until_gone(pid, st, exit_ticks) {
            return Err(Error::StillExiting(format!(
                "container {}: {kill_signal} sent, but pid {pid} is still exiting after {}s{} — \
                 it stays recorded as running; run `stop` again once it is gone",
                container.short_id(),
                exit_ticks / 10,
                exit_blocker(pid)
            )));
        }
    }
    // INTENTIONAL stop (by the user) → always Stopped, even if SIGKILL was
    // needed (it is not a crash: it was a requested stop).
    container.status = Status::Stopped;
    container.pid = None;
    persist_stop(store, container, pid, st)?;
    remove_container_cgroup(container);
    Ok(())
}

/// Writes a stop's outcome with `update` and never `save`.
///
/// **`save` writes the WHOLE record this process loaded, so it silently undoes
/// whatever another writer put there in the meantime** — and there is always
/// another writer here: `cmd_stop` marks `stopped_by_user = true` (via `update`)
/// immediately before calling [`stop`], on the very record this function then
/// wrote back from a copy read BEFORE that mark. The flag went back to `false`
/// every single time.
///
/// Measured, 2026-09-10, `run -d --restart always alpine sleep 600` followed by
/// `stop -t 1`: `stopped_by_user` read `false` right after the stop, and four
/// seconds later the container was `Running` again — the supervisor consults
/// that same flag to decide whether to resurrect, so **`stop` did not stop it**.
/// The doc comment on `cmd_stop` had already measured this exact failure once
/// ("6 incarnations after a `stop`") and the flag is what was added to prevent
/// it; a `save` on the way out was quietly cancelling it.
///
/// The second victim was the recorded status: with the flag gone, the
/// supervisor's `wait_and_record` classified an intentional SIGKILL as
/// `Crashed`, so `ps -a` said `Dead` and `dash` counted a PROBLEM for a
/// container the operator had asked to stop.
fn persist_stop(
    store: &impl StateRepository<Container>,
    container: &Container,
    stopped_pid: i32,
    stopped_starttime: Option<u64>,
) -> Result<()> {
    let status = container.status.clone();
    store.update(&container.id, |cur| {
        // Only the incarnation this stop signalled. A `start` that ran while the
        // stop waited saved a newer process; writing `pid = None` over it lost
        // that process from the record — measured: the stop resumed, the record
        // said `Stopped` with no pid while the new process ran, and it survived
        // `rm -f`. Same guard as the supervisor's `wait_and_record`.
        if !describes_incarnation(cur, stopped_pid, stopped_starttime) {
            return false;
        }
        cur.status = status.clone();
        cur.pid = None;
        true
    })?;
    Ok(())
}

/// Sends an arbitrary signal to a running container's init process — `docker
/// kill -s <signal>` semantics. Unlike [`stop`], this does NOT wait for exit
/// or force a `Stopped` status: the container's recorded state is left for
/// `reconcile_status` to pick up on the next observation, same as any other
/// unexpected death (a `SIGKILL`'d container surfaces as `Crashed`, which is
/// accurate — from the child's perspective it really was killed, not stopped).
/// `signal` is a plain signal number (not `nix::sys::signal::Signal`) so
/// callers outside this crate (the CLI) don't need `nix` as a direct
/// dependency just to send a signal — `libc`'s already everywhere.
pub fn send_signal(container: &Container, signal: i32) -> Result<()> {
    let pid = container
        .pid
        .ok_or_else(|| Error::NotRunning(container.short_id().to_string()))?;
    // KRN-0002: open a pidfd FIRST — it pins the PROCESS, not the number, so the
    // signal below can never reach a PID recycled between the identity check and
    // the send. The `(pid, starttime)` check still runs (and still rejects a
    // reused pid cheaply), but the hard guarantee is now the pidfd itself.
    let pidfd = pidfd_open(pid);
    if !safe_to_signal(pid, container.pid_starttime) {
        return Err(Error::NotRunning(container.short_id().to_string()));
    }
    let rc = match &pidfd {
        Some(fd) => {
            use std::os::fd::AsRawFd as _;
            // SAFETY: `fd` is a live pidfd; a null siginfo lets the kernel
            // synthesize it; `signal` is a plain signal number.
            let r = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            r as i32
        }
        // Kernel < 5.3 (no pidfd_open): fall back to the historical path. `pid`
        // was just confirmed alive and ours — the same guarantee as before.
        // SAFETY: plain `kill` with a validated pid and signal number.
        None => unsafe { libc::kill(pid, signal) },
    };
    if rc != 0 {
        return Err(Error::Syscall {
            context: if pidfd.is_some() {
                "pidfd_send_signal"
            } else {
                "kill"
            },
            message: std::io::Error::last_os_error().to_string(),
        });
    }
    Ok(())
}

/// `pidfd_open(2)` — a file descriptor that pins the PROCESS rather than its
/// number, so a signal sent through it reaches that exact process or fails with
/// `ESRCH`, never a recycled PID. `None` on a kernel < 5.3 (the syscall returns
/// `-1`/`ENOSYS`) or if the process is already gone — the caller then falls back
/// to `kill(pid)`. Same molde as `delonix-cri`'s `child_handle`, here for the
/// container init's signal path (KRN-0002). The three `pidfd_*` syscalls are
/// already in the seccomp allowlist.
fn pidfd_open(pid: i32) -> Option<std::os::fd::OwnedFd> {
    // SAFETY: pidfd_open reads no memory from us — it takes the pid and flags and
    // returns a fresh owned fd (or -1).
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if raw < 0 {
        None
    } else {
        use std::os::fd::FromRawFd as _;
        // SAFETY: `raw` is a fresh, owned fd returned by `pidfd_open`.
        Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as i32) })
    }
}

/// Removes a container's cgroup, waiting for it to empty. After `SIGKILL` the
/// process may take a few ms to be reaped by the init → `rmdir` would give `EBUSY`;
/// so we retry briefly (avoids leaking empty cgroups — robustness).
fn remove_cgroup(cgroup: &str) {
    for _ in 0..100 {
        if !std::path::Path::new(cgroup).exists() || std::fs::remove_dir(cgroup).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// [`remove_cgroup`], but children first — a plain `remove_dir` is a SINGLE
/// level and silently no-ops (best-effort) the moment the cgroup has ANY
/// subdirectory left inside it, which for a KIND node's leaf
/// (`setup_node_cgroup_ns`'s `dlx-<id>`) is the normal case, not the
/// exception: systemd (this node's PID 1) builds a full
/// `init.scope`/`system.slice`/`kubelet.slice`/… tree under "/" while
/// booting, and the kernel only empties `cgroup.procs` when those processes
/// exit — it never rmdir's the now-empty directories on its own. Nothing
/// else ever did either, so the leaf silently survived every `container
/// stop` full of the previous boot's leftover slices.
///
/// Measured live: a `cluster stop` + `cluster start` of a kind-mode node
/// reused that same leaf (keyed by container id, on purpose, for exactly
/// this reuse) still full of the FIRST boot's cgroup tree — the second
/// systemd never got the empty `cgroup-ns` root it needs, and
/// `kubelet.service`'s own cgroup-v2 setup script (which requires `/`'s
/// `cgroup.procs` to read back empty) never got past `activating`. No
/// error anywhere an operator would see — the node just never became
/// `Ready` again.
fn remove_cgroup_tree(cgroup: &str) {
    if let Ok(entries) = std::fs::read_dir(cgroup) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                remove_cgroup_tree(&entry.path().to_string_lossy());
            }
        }
    }
    remove_cgroup(cgroup);
}

/// Path of the marker [`setup_node_cgroup_ns`] leaves behind recording the
/// EXACT leaf it created for a Kind node — `<temp>/delonix-node-cgroup-<id>`,
/// same convention as `delonix_sdn::slirp_container_sock` (a small file keyed
/// by id, for a LATER, possibly different process to read once). See
/// `remove_container_cgroup` for why guessing the path instead does not work.
fn node_cgroup_leaf_marker(cid: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("delonix-node-cgroup-{cid}"))
}

// ---------------------------------------------------------------------------
// The kubelet's cgroup hierarchy (ADR 0038)
// ---------------------------------------------------------------------------

/// The resource values for a container placed in the kubelet's hierarchy, already in the
/// units the kernel and systemd take. `None` = not specified = no limit: under a kubelet
/// parent the node is protected by Node Allocatable and eviction, not by a runtime default.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct KubeLimits {
    memory_bytes: Option<u64>,
    /// CFS quota per second of wall time, in microseconds (0.5 core = 500 000).
    cpu_quota_usec: Option<u64>,
    cpu_weight: Option<u64>,
    cpuset: Option<String>,
    io_weight: Option<u64>,
    /// ADR 0038 item 3, CRI `cpuset_mems` — no CLI flag sets this.
    cpuset_mems: Option<String>,
    /// ADR 0038 item 3, CRI `hugepage_limits` — `(page_size, limit_bytes)`.
    hugepage_limits: Vec<(String, u64)>,
    /// ADR 0038 item 3, CRI `unified` — raw `(cgroup file, value)` pairs.
    unified: Vec<(String, String)>,
}

/// PURE. `memory_max` of `"max"`/empty means unlimited (`None`) here — shared
/// by [`kube_limits`] (create) and [`unit_properties_for_update`] (ADR 0038
/// item 4), the two places that turn a size string into what systemd's own
/// `MemoryMax` property (a bare `t`, no `"max"` sentinel) can take.
fn memory_bytes_or_unlimited(memory_max: &str) -> Result<Option<u64>> {
    match mem_limit_write_value(memory_max).as_deref() {
        None => Err(Error::InvalidMemoryLimit(format!(
            "--memory {memory_max}: not a size"
        ))),
        Some("max") => Ok(None),
        Some(bytes) => Ok(Some(bytes.parse::<u64>().map_err(|_| {
            Error::InvalidMemoryLimit(format!("--memory {memory_max}: not a size"))
        })?)),
    }
}

/// PURE. `cpus` (a core count, e.g. `0.5`) of `"max"`/empty means unlimited
/// (`None`) here — the `CPUQuotaPerSecUSec` sibling of
/// [`memory_bytes_or_unlimited`], shared the same way.
fn cpu_quota_usec_or_unlimited(cpus: &str) -> Result<Option<u64>> {
    let cpus = cpus.trim();
    if cpus.is_empty() || cpus.eq_ignore_ascii_case("max") {
        return Ok(None);
    }
    let cores: f64 = cpus
        .parse()
        .ok()
        .filter(|v: &f64| v.is_finite() && *v > 0.0)
        .ok_or_else(|| Error::InvalidCpuLimit(format!("--cpus {cpus}: not a number of cores")))?;
    Ok(Some(((cores * 1_000_000.0).round() as u64).max(10_000)))
}

/// PURE. A cgroup weight string (`cpu.weight`/`io.weight`, 1–10000) — the same
/// range `parse_cgroup_weight` enforces on the CLI side, shared here with
/// [`unit_properties_for_update`] (ADR 0038 item 4).
fn cgroup_weight_value(w: &str, what: &str) -> Result<u64> {
    w.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| (1..=10_000).contains(n))
        .ok_or_else(|| Error::InvalidCgroupWeight(format!("--{what} {w}: weight must be 1–10000")))
}

/// PURE. `memory_max`/`cpus` of `"max"` or empty mean unlimited here.
fn kube_limits(c: &Container) -> Result<KubeLimits> {
    let memory_bytes = memory_bytes_or_unlimited(&c.memory_max)?;
    let cpu_quota_usec = cpu_quota_usec_or_unlimited(&c.cpus)?;
    let weight = |v: &Option<String>, what: &str| -> Result<Option<u64>> {
        v.as_deref()
            .map(|w| cgroup_weight_value(w, what))
            .transpose()
    };
    Ok(KubeLimits {
        memory_bytes,
        cpu_quota_usec,
        cpu_weight: weight(&c.cpu_weight, "cpu-weight")?,
        cpuset: c.cpuset.clone().filter(|s| !s.trim().is_empty()),
        io_weight: weight(&c.io_weight, "io-weight")?,
        cpuset_mems: c.cpuset_mems.clone().filter(|s| !s.trim().is_empty()),
        hugepage_limits: c.hugepage_limits.clone(),
        unified: c.unified.clone(),
    })
}

/// PURE. A `cpuset.cpus` list (`0-3,6`) as systemd's `AllowedCPUs` bitmask: byte `i`, bit
/// `j` = CPU `8i + j`. `None` for anything that is not a CPU list.
fn cpuset_to_mask(list: &str) -> Option<Vec<u8>> {
    let mut cpus: Vec<usize> = Vec::new();
    for part in list.trim().split(',') {
        let part = part.trim();
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (
                a.trim().parse::<usize>().ok()?,
                b.trim().parse::<usize>().ok()?,
            ),
            None => {
                let n = part.parse::<usize>().ok()?;
                (n, n)
            }
        };
        if a > b || b >= 4096 {
            return None;
        }
        cpus.extend(a..=b);
    }
    let max = *cpus.iter().max()?;
    let mut mask = vec![0u8; max / 8 + 1];
    for cpu in cpus {
        mask[cpu / 8] |= 1 << (cpu % 8);
    }
    Some(mask)
}

/// PURE. The `busctl call … StartTransientUnit` argv for a container's scope.
///
/// `pids` carries the container's init AND the process that waits on it (the supervisor):
/// systemd removes a scope's cgroup the moment it empties, so without the waiter inside,
/// `memory.events` — the only record of an OOM kill — is gone before `waitpid` returns
/// (measured in the ADR 0038 spike). `TasksMax` is lifted: systemd's default task ceiling
/// would be a limit nobody specified, and the pod's pids limit is the kubelet's.
fn transient_scope_argv(
    unit: &str,
    slice: &str,
    pids: &[u32],
    l: &KubeLimits,
) -> Result<Vec<String>> {
    let mut props: Vec<Vec<String>> = Vec::new();
    let mut pid_prop = vec!["PIDs".to_string(), "au".to_string(), pids.len().to_string()];
    pid_prop.extend(pids.iter().map(u32::to_string));
    props.push(pid_prop);
    props.push(vec!["Slice".into(), "s".into(), slice.to_string()]);
    props.push(vec!["Delegate".into(), "b".into(), "true".into()]);
    props.push(vec!["TasksMax".into(), "t".into(), u64::MAX.to_string()]);
    if let Some(m) = l.memory_bytes {
        props.push(vec!["MemoryMax".into(), "t".into(), m.to_string()]);
        // No swap beyond the memory limit — otherwise the ceiling is walked around.
        props.push(vec!["MemorySwapMax".into(), "t".into(), "0".into()]);
    }
    if let Some(q) = l.cpu_quota_usec {
        props.push(vec!["CPUQuotaPerSecUSec".into(), "t".into(), q.to_string()]);
    }
    if let Some(w) = l.cpu_weight {
        props.push(vec!["CPUWeight".into(), "t".into(), w.to_string()]);
    }
    if let Some(w) = l.io_weight {
        props.push(vec!["IOWeight".into(), "t".into(), w.to_string()]);
    }
    if let Some(set) = &l.cpuset {
        let mask = cpuset_to_mask(set)
            .ok_or_else(|| Error::InvalidCpuset(format!("--cpuset {set}: not a CPU list")))?;
        let mut p = vec![
            "AllowedCPUs".to_string(),
            "ay".to_string(),
            mask.len().to_string(),
        ];
        p.extend(mask.iter().map(u8::to_string));
        props.push(p);
    }
    // ADR 0038 item 3, CRI `cpuset_mems`: the same bitmask property systemd
    // offers for `cpuset.mems` as `AllowedCPUs` offers for `cpuset.cpus` —
    // `cpuset_to_mask` is a list-of-numbers → bitmask, not a CPU-specific one.
    if let Some(set) = &l.cpuset_mems {
        let mask = cpuset_to_mask(set).ok_or_else(|| {
            Error::InvalidCpuset(format!("cpuset_mems {set}: not a memory-node list"))
        })?;
        let mut p = vec![
            "AllowedMemoryNodes".to_string(),
            "ay".to_string(),
            mask.len().to_string(),
        ];
        p.extend(mask.iter().map(u8::to_string));
        props.push(p);
    }
    let mut argv: Vec<String> = [
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    argv.push(unit.to_string());
    argv.push("fail".to_string());
    argv.push(props.len().to_string());
    for p in props {
        argv.extend(p);
    }
    argv.push("0".to_string());
    Ok(argv)
}

/// PURE. The wanted controllers the parent actually offers, in the order asked.
fn controllers_to_enable(available: &str, wanted: &[&str]) -> Vec<String> {
    let have: Vec<&str> = available.split_whitespace().collect();
    wanted
        .iter()
        .filter(|w| have.contains(w))
        .map(|w| w.to_string())
        .collect()
}

/// Places a container in the kubelet's hierarchy — ADR 0038.
fn setup_kube_cgroup(c: &Container, k: &KubeCgroupParent, pid: i32) -> Result<()> {
    if is_rootless() || in_userns() {
        return Err(Error::KubeCgroupNeedsRoot(format!(
            "cgroup parent {}: placing a container in the kubelet's cgroup hierarchy needs the root runtime",
            k.parent
        )));
    }
    let limits = kube_limits(c)?;
    match k.driver {
        KubeCgroupDriver::Systemd => {
            // The container's pid in the unit name: a restart policy calls `create_with`
            // again from the same supervisor while the previous scope still holds it, and a
            // fixed name would collide with the unit that is being emptied.
            let unit = format!("delonix-{}-{}.scope", c.id, pid);
            let argv =
                transient_scope_argv(&unit, &k.parent, &[pid as u32, std::process::id()], &limits)?;
            let out = std::process::Command::new("busctl")
                .args(&argv)
                .output()
                .map_err(|e| Error::Syscall {
                    context: "cgroup",
                    message: format!("busctl (needed for the systemd cgroup driver): {e}"),
                })?;
            if !out.status.success() {
                return Err(Error::Syscall {
                    context: "cgroup",
                    message: format!(
                        "systemd refused scope {unit} under {}: {}",
                        k.parent,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                });
            }
            // The call returns a queued job, not a finished one. Nothing is enforced until
            // the pid is actually inside the scope, so wait for the kernel to say so.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let now_in = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
                    .map(|s| s.contains(&unit))
                    .unwrap_or(false);
                if now_in {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    return Err(Error::Syscall {
                        context: "cgroup",
                        message: format!(
                            "container {pid} never entered scope {unit} under {}",
                            k.parent
                        ),
                    });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let scope_dir = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("0::"))
                        .map(|r| format!("/sys/fs/cgroup{}", r.trim()))
                })
                .unwrap_or_else(|| live_cgroup(c));
            if !attach_device_filter(&scope_dir) {
                eprintln!(
                    "delonix: warning — device cgroup (eBPF) not applied on {}; block devices rely on caps/seccomp only",
                    c.name
                );
            }
            // ADR 0038 item 3, `hugepage_limits`/`unified`: systemd has no unit
            // property for either (unlike `cpuset.mems`'s `AllowedMemoryNodes`,
            // set above as a scope property), so they land on the scope's own
            // cgroup directory directly, best-effort for the same reason the
            // Cgroupfs branch's writes are hard-fail: `delonix-cri`'s
            // `refuse_unenforceable_resources` has already refused the request
            // before `StartContainer` can answer success when the controller
            // is missing, so a write failing here means that probe and the
            // kernel disagreed, not that nobody checked.
            for (size, limit) in &limits.hugepage_limits {
                let _ = std::fs::write(
                    format!("{scope_dir}/hugetlb.{size}.limit_in_bytes"),
                    limit.to_string(),
                );
            }
            for (key, value) in &limits.unified {
                let _ = std::fs::write(format!("{scope_dir}/{key}"), value);
            }
            Ok(())
        }
        KubeCgroupDriver::Cgroupfs => {
            let parent = k.path();
            if !std::path::Path::new(&parent).is_dir() {
                // The kubelet creates the pod cgroup before it asks for containers; one
                // that is missing is a kubelet/runtime disagreement to surface, not a
                // directory to invent outside its hierarchy.
                return Err(Error::Syscall {
                    context: "cgroup",
                    message: format!("cgroup parent {} does not exist ({parent})", k.parent),
                });
            }
            let leaf = format!("{parent}/delonix-{}", c.id);
            std::fs::create_dir_all(&leaf).map_err(|e| Error::Syscall {
                context: "cgroup",
                message: format!("could not create {leaf}: {e}"),
            })?;
            // One controller per write, and only those the parent has: the kernel refuses a
            // whole line if ONE controller in it is unavailable, which left a kubelet pod
            // cgroup with `cpu memory pids` enabling nothing at all.
            let available =
                std::fs::read_to_string(format!("{parent}/cgroup.controllers")).unwrap_or_default();
            for ctl in controllers_to_enable(
                &available,
                &["cpu", "memory", "pids", "cpuset", "io", "hugetlb"],
            ) {
                let _ = std::fs::write(
                    format!("{parent}/cgroup.subtree_control"),
                    format!("+{ctl}"),
                );
            }
            write_limit(
                &leaf,
                "memory.max",
                &limits
                    .memory_bytes
                    .map_or("max".to_string(), |b| b.to_string()),
            )?;
            if limits.memory_bytes.is_some() {
                let _ = std::fs::write(format!("{leaf}/memory.swap.max"), "0");
            }
            write_limit(
                &leaf,
                "cpu.max",
                &limits.cpu_quota_usec.map_or("max 100000".to_string(), |q| {
                    format!("{} 100000", (q / 10).max(1000))
                }),
            )?;
            let _ = std::fs::write(format!("{leaf}/pids.max"), "max");
            if let Some(w) = limits.cpu_weight {
                write_limit(&leaf, "cpu.weight", &w.to_string())?;
            }
            if let Some(set) = &limits.cpuset {
                write_limit(&leaf, "cpuset.cpus", set)?;
            }
            // ADR 0038 item 3, `cpuset_mems`/`hugepage_limits`/`unified`: the
            // same hard-fail discipline as `cpuset.cpus` above — these only
            // ever come from the CRI (no `container run` flag sets them), and
            // the refusal that prevents a request the leaf cannot enforce from
            // ever reaching here lives in `delonix-cri`
            // (`refuse_unenforceable_resources`), before `StartContainer`
            // answers success. A write failing here means that probe and the
            // kernel disagreed, not that nobody checked.
            if let Some(mems) = &limits.cpuset_mems {
                write_limit(&leaf, "cpuset.mems", mems)?;
            }
            for (size, limit) in &limits.hugepage_limits {
                write_limit(
                    &leaf,
                    &format!("hugetlb.{size}.limit_in_bytes"),
                    &limit.to_string(),
                )?;
            }
            for (key, value) in &limits.unified {
                write_limit(&leaf, key, value)?;
            }
            if let Some(w) = limits.io_weight {
                write_limit(&leaf, "io.weight", &w.to_string())?;
            }
            if !attach_device_filter(&leaf) {
                eprintln!(
                    "delonix: warning — device cgroup (eBPF) not applied on {}; block devices rely on caps/seccomp only",
                    c.name
                );
            }
            std::fs::write(format!("{leaf}/cgroup.procs"), pid.to_string())?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod cmsg_alignment_tests {
    use super::*;

    /// DA-1: the SCM_RIGHTS control buffer must carry `cmsghdr`'s alignment, or the
    /// `*cmsghdr` that `CMSG_FIRSTHDR` returns into it is misaligned and reading its
    /// fields is UB. A bare `[u8; 64]` (alignment 1) would fail this; the `CmsgBuf`
    /// union borrows `cmsghdr`'s alignment. Offline and deterministic — the live
    /// fd round-trip stays for the VM/privileged suite.
    #[test]
    fn cmsg_buffer_carries_cmsghdr_alignment() {
        assert!(
            std::mem::align_of::<CmsgBuf>() >= std::mem::align_of::<libc::cmsghdr>(),
            "the control buffer must be aligned for cmsghdr (DA-1)"
        );
        assert!(
            std::mem::size_of::<CmsgBuf>() >= 64,
            "the control buffer must keep room for the SCM_RIGHTS payload"
        );
    }

    /// The pure control-buffer round-trip: the exact pointer arithmetic
    /// `send_fd`/`recv_fd` perform on the `cmsghdr` — fill `cmsg_level`/`cmsg_type`/
    /// `cmsg_len` and copy the fd in through `CMSG_FIRSTHDR`/`CMSG_DATA`, then read
    /// them back — with the `sendmsg`/`recvmsg` syscalls removed so it is pure and
    /// Miri can run it. This is the operation DA-1 is about: on a misaligned buffer
    /// those `(*cmsghdr).field` accesses are UB; on the `cmsghdr`-aligned `CmsgBuf`
    /// they are sound, which Miri verifies.
    unsafe fn cmsg_fd_roundtrip(fd: libc::c_int) -> Option<libc::c_int> {
        let mut cmsgbuf = CmsgBuf { bytes: [0u8; 64] };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_control = cmsgbuf.bytes.as_mut_ptr().cast::<libc::c_void>();
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) as _;

        // Write side — identical to `send_fd` minus `sendmsg`.
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        assert!(
            !cmsg.is_null(),
            "CMSG_FIRSTHDR must find room in the buffer"
        );
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        std::ptr::copy_nonoverlapping(&fd, libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), 1);

        // Read side — identical to `recv_fd` minus `recvmsg`.
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null()
            || (*cmsg).cmsg_level != libc::SOL_SOCKET
            || (*cmsg).cmsg_type != libc::SCM_RIGHTS
        {
            return None;
        }
        let mut got: libc::c_int = -1;
        std::ptr::copy_nonoverlapping(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), &mut got, 1);
        Some(got)
    }

    /// DA-1 under Miri: the `cmsghdr` reads and writes `send_fd`/`recv_fd` do, on the
    /// aligned `CmsgBuf`, round-trip an fd value with **no misaligned access and no
    /// UB**. Run with `cargo +nightly miri test -p delonix-linux
    /// cmsg_fd_value_round_trips_with_no_misaligned_access`; a bare `[u8; 64]` would
    /// make Miri flag the `*cmsghdr` field accesses. (The live socket round-trip
    /// stays for the VM/privileged suite.)
    #[test]
    fn cmsg_fd_value_round_trips_with_no_misaligned_access() {
        // SAFETY: no syscalls; every pointer targets `cmsgbuf`, which outlives the
        // call, and `CMSG_SPACE(c_int)` ≤ 64 keeps each access inside the buffer.
        let got = unsafe { cmsg_fd_roundtrip(0x4242) };
        assert_eq!(
            got,
            Some(0x4242),
            "the fd value survives the cmsg round-trip"
        );
    }
}

#[cfg(test)]
mod df1_clone3_prefilter_tests {
    use super::*;

    /// Clears CAP_SYS_ADMIN from the EFFECTIVE set only (permitted left intact), so
    /// that `install_filter_privileged`'s `seccomp(SET_MODE_FILTER)` without
    /// NO_NEW_PRIVS fails — it needs effective CAP_SYS_ADMIN — which is exactly what
    /// forces the DF-1 fallback. Any block on the `clone3(CLONE_NEWUSER)` below is
    /// then attributable to seccomp, not to a missing capability (creating an
    /// *unprivileged* user namespace needs no CAP_SYS_ADMIN).
    unsafe fn drop_effective_cap_sys_admin() -> bool {
        #[repr(C)]
        struct H {
            version: u32,
            pid: i32,
        }
        #[repr(C)]
        #[derive(Clone, Copy)]
        #[allow(dead_code)] // `perm`/`inh` are part of the v3 cap layout; only `eff` is edited
        struct D {
            eff: u32,
            perm: u32,
            inh: u32,
        }
        const CAP_SYS_ADMIN: u32 = 21; // in the low 32-bit word (caps 0..31)
        let h = H {
            version: 0x2008_0522, // _LINUX_CAPABILITY_VERSION_3
            pid: 0,
        };
        let mut d = [D {
            eff: 0,
            perm: 0,
            inh: 0,
        }; 2];
        if libc::syscall(libc::SYS_capget, &h as *const H, d.as_mut_ptr()) != 0 {
            return false;
        }
        d[0].eff &= !(1u32 << CAP_SYS_ADMIN);
        libc::syscall(libc::SYS_capset, &h as *const H, d.as_ptr()) == 0
    }

    /// Raw `clone3(CLONE_NEWUSER)`. Returns the syscall result (-1 on error, with
    /// `errno` set; 0 in the new child; >0 the new child's pid in the caller). The
    /// clone3 pre-filter answers this ENOSYS *before* the kernel validates the
    /// struct, so a zeroed `clone_args` with the flag is enough to probe it.
    unsafe fn clone3_newuser() -> i64 {
        #[repr(C)]
        #[allow(dead_code)] // the kernel reads the whole `clone_args`; only `flags`/`exit_signal` are set
        struct CloneArgs {
            flags: u64,
            pidfd: u64,
            child_tid: u64,
            parent_tid: u64,
            exit_signal: u64,
            stack: u64,
            stack_size: u64,
            tls: u64,
            set_tid: u64,
            set_tid_size: u64,
            cgroup: u64,
        }
        let mut a: CloneArgs = std::mem::zeroed();
        a.flags = libc::CLONE_NEWUSER as u64;
        a.exit_signal = libc::SIGCHLD as u64;
        libc::syscall(
            libc::SYS_clone3,
            &mut a as *mut CloneArgs,
            std::mem::size_of::<CloneArgs>(),
        ) as i64
    }

    /// Runs `f` in a forked child (which is expected to `_exit`) and returns the
    /// child's exit code (-1 if it did not exit normally). The per-thread seccomp
    /// filter is irreversible, so it has to be installed in a throwaway child, never
    /// the test process itself.
    fn run_child<F: FnOnce()>(f: F) -> i32 {
        // SAFETY: `fork`; the child only runs `f` (raw syscalls + `_exit`) and never
        // returns. Run under `--test-threads=1` so the harness is not allocating on
        // another thread at fork time.
        match unsafe { libc::fork() } {
            0 => {
                f();
                // SAFETY: `f` is expected to `_exit`; this ends the child if it did not.
                unsafe { libc::_exit(127) } // 127 flags a fall-through
            }
            -1 => panic!("fork failed: {}", std::io::Error::last_os_error()),
            pid => {
                let mut st = 0;
                // SAFETY: reaping our own child; `st` is a live local.
                unsafe { libc::waitpid(pid, &mut st, 0) };
                if libc::WIFEXITED(st) {
                    libc::WEXITSTATUS(st)
                } else {
                    -1
                }
            }
        }
    }

    /// DF-1 (privileged/live): in the NNP-off seccomp path WITHOUT CAP_SYS_ADMIN —
    /// the exact case where `install_filter_privileged` fails — the clone3
    /// pre-filter must STILL be installed through the fallback, so
    /// `clone3(CLONE_NEWUSER)` is answered **ENOSYS** (glibc then retries the
    /// filtered `clone`, which the main allowlist blocks). Before the fix the
    /// pre-filter was discarded on this path (`let _ = install_filter_privileged`),
    /// and a `no_new_privs:false` container lacking CAP_SYS_ADMIN could
    /// `clone3(CLONE_NEWUSER)` to escape via a nested user namespace.
    ///
    /// Phase 1 is a control: the SAME cap-drop with NO filter must let
    /// `clone3(CLONE_NEWUSER)` succeed, proving user namespaces are available here
    /// so that the ENOSYS in phase 2 is the pre-filter's doing and not a
    /// userns-disabled kernel (which would answer EPERM, not ENOSYS, anyway).
    ///
    /// Root-only: skipped (passes) when not run as root. Run it with
    /// `cargo test -p delonix-linux --lib
    /// clone3_newuser_blocked_in_nnp_off_fallback -- --test-threads=1 --nocapture`.
    #[test]
    fn clone3_newuser_blocked_in_nnp_off_fallback() {
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            // Root-only: skip silently (documented above); no library print.
            return;
        }

        // Phase 1 — control: cap-drop, NO seccomp. clone3(CLONE_NEWUSER) must work.
        let control = run_child(|| {
            // SAFETY: async-signal-safe raw syscalls in a forked child, each path
            // ending in `_exit`. An unprivileged userns needs no capability.
            unsafe {
                if !drop_effective_cap_sys_admin() {
                    libc::_exit(10);
                }
                // rc==0: we ARE the new child inside the fresh userns — exit it.
                // rc>0: userns created, `rc` is its pid. rc<0: userns unavailable.
                let rc = clone3_newuser();
                libc::_exit(if rc >= 0 { 0 } else { 30 });
            }
        });

        // Phase 2 — the fix: cap-drop + the REAL apply_seccomp(keep_privs=true),
        // which must take the fallback and still block clone3(CLONE_NEWUSER).
        let test = run_child(|| {
            // SAFETY: async-signal-safe raw syscalls / errno read in a forked child,
            // each path ending in `_exit`; `apply_seccomp` installs the real filter.
            unsafe {
                if !drop_effective_cap_sys_admin() {
                    libc::_exit(10);
                }
                apply_seccomp(false, false, true, None);
                let rc = clone3_newuser();
                let errno = *libc::__errno_location();
                // 2 = escaped, wrong errno, or clone3 returned a child (rc==0).
                libc::_exit(if rc == -1 && errno == libc::ENOSYS {
                    0
                } else {
                    2
                });
            }
        });

        assert_eq!(
            control, 0,
            "control: clone3(CLONE_NEWUSER) should succeed WITHOUT the filter \
             (exit {control}; 10=cap-drop-failed, 30=userns-unavailable → inconclusive)"
        );
        assert_eq!(
            test, 0,
            "DF-1: clone3(CLONE_NEWUSER) must be ENOSYS-blocked in the NNP-off \
             fallback (exit {test}; 2=NOT blocked/wrong errno, 10=cap-drop-failed)"
        );
    }
}

#[cfg(test)]
mod kube_cgroup_tests {
    use super::*;

    fn ctr(mem: &str, cpus: &str) -> Container {
        let mut c = Container::new("abc".into(), "n".into(), "img".into(), vec![], mem.into());
        c.cpus = cpus.into();
        c
    }

    #[test]
    fn unspecified_is_unlimited_and_specified_is_converted() {
        let none = kube_limits(&ctr("max", "")).unwrap();
        assert_eq!(none, KubeLimits::default());
        let mut c = ctr("64Mi", "0.5");
        c.cpu_weight = Some("20".into());
        c.cpuset = Some("0-1".into());
        let l = kube_limits(&c).unwrap();
        assert_eq!(l.memory_bytes, Some(67_108_864));
        assert_eq!(l.cpu_quota_usec, Some(500_000));
        assert_eq!(l.cpu_weight, Some(20));
        assert_eq!(l.cpuset.as_deref(), Some("0-1"));
    }

    #[test]
    fn unreadable_limits_are_refused_not_dropped() {
        assert!(kube_limits(&ctr("lots", "")).is_err());
        assert!(kube_limits(&ctr("max", "500m")).is_err());
        let mut c = ctr("max", "");
        c.cpu_weight = Some("0".into());
        assert!(kube_limits(&c).is_err());
    }

    #[test]
    fn only_available_controllers_are_enabled() {
        assert_eq!(
            controllers_to_enable(
                "cpu memory pids",
                &["cpu", "memory", "pids", "cpuset", "io"]
            ),
            vec!["cpu", "memory", "pids"]
        );
        assert!(controllers_to_enable("", &["cpu"]).is_empty());
    }

    #[test]
    fn cpuset_becomes_systemds_bitmask() {
        assert_eq!(cpuset_to_mask("0"), Some(vec![1]));
        assert_eq!(cpuset_to_mask("0-1"), Some(vec![3]));
        assert_eq!(cpuset_to_mask("0,9"), Some(vec![1, 2]));
        assert_eq!(cpuset_to_mask("3-1"), None);
        assert_eq!(cpuset_to_mask("x"), None);
    }

    /// The argv that the spike proved against systemd 259, shape for shape.
    #[test]
    fn scope_argv_matches_the_spike() {
        let l = KubeLimits {
            memory_bytes: Some(67_108_864),
            cpu_quota_usec: Some(500_000),
            cpu_weight: Some(20),
            ..Default::default()
        };
        let a = transient_scope_argv(
            "delonix-x-1.scope",
            "kubepods-burstable-podx.slice",
            &[10, 20],
            &l,
        )
        .unwrap();
        let joined = a.join(" ");
        assert!(joined.starts_with("call org.freedesktop.systemd1 /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager StartTransientUnit ssa(sv)a(sa(sv)) delonix-x-1.scope fail 8 "), "{joined}");
        assert!(
            joined.contains("PIDs au 2 10 20 "),
            "the waiter must be in the scope: {joined}"
        );
        assert!(joined.contains("Slice s kubepods-burstable-podx.slice Delegate b true"));
        assert!(joined.contains("MemoryMax t 67108864 MemorySwapMax t 0"));
        assert!(joined.contains("CPUQuotaPerSecUSec t 500000 CPUWeight t 20"));
        assert!(joined.ends_with(" 0"));
        let unlimited = transient_scope_argv("u.scope", "s.slice", &[1], &KubeLimits::default())
            .unwrap()
            .join(" ");
        assert!(
            !unlimited.contains("MemoryMax") && !unlimited.contains("CPUQuota"),
            "{unlimited}"
        );
    }
}

/// Removes the container's cgroup in ALL possible locations: the
/// root-mode path (`Container::cgroup()`) and the rootless delegated leaves — the
/// current base (dedicated scope) and the escape-base `dlx-containers` under the `user@`.
/// Best-effort; only removes empty dirs (the `remove_cgroup` retries) — recursively,
/// see [`remove_cgroup_tree`].
///
/// A KIND node's leaf is a FOURTH location, and the only one read precisely
/// instead of guessed: `setup_node_cgroup_ns` places it at `<scope>/dlx-<id>`,
/// where `<scope>` is the parent of whatever cgroup the CREATING process
/// happened to be in at fork time (typically a transient `systemd-run --scope`
/// unit under `app.slice`) — a path that has no fixed relationship to the
/// cgroup THIS process (the one calling `stop`/`destroy`, often a different
/// invocation entirely) is currently in. Measured live: none of the three
/// guessed candidates above ever matched a real kind node's leaf
/// (`app.slice/dlx-<id>`), so it was NEVER removed by `stop` or `destroy` —
/// confirmed reproducible in 5/5 clusters. Reading the marker `setup_node_cgroup_ns`
/// left behind removes the guess entirely for this case.
fn remove_container_cgroup(container: &Container) {
    // The kubelet's hierarchy: a cgroupfs leaf is ours to remove; a systemd scope is removed
    // by systemd itself when its last process — the supervisor — leaves.
    if let Some(k) = &container.kube_cgroup {
        if k.driver == KubeCgroupDriver::Cgroupfs {
            remove_cgroup_tree(&format!("{}/delonix-{}", k.path(), container.id));
        }
    }
    remove_cgroup_tree(&container.cgroup());
    if let Some(cur) = current_cgroup_v2() {
        // A `--cgroup-parent` leaf lives at `<root>/<group>/dlx-<id>` (see
        // `try_delegated_base`), so the plain `<root>/dlx-<id>` guess missed it
        // and `rm` left the leaf — and its now-empty `<group>` dir — behind
        // (#812). Rebuild the guess with the SAME safe segment and reap the
        // group dir too (`remove_dir` is a no-op while a sibling still holds it).
        let group = container
            .cgroup_parent
            .as_ref()
            .and_then(|g| delonix_compute::safe_cgroup_segment(&g.name).map(|n| n.to_string()));
        for root in [Some(cur.clone()), user_service_base(&cur)]
            .into_iter()
            .flatten()
        {
            remove_cgroup_tree(&format!("{root}/dlx-{}", container.id));
            if let Some(g) = &group {
                remove_cgroup_tree(&format!("{root}/{g}/dlx-{}", container.id));
                let _ = std::fs::remove_dir(format!("{root}/{g}"));
            }
        }
    }
    let marker = node_cgroup_leaf_marker(&container.id);
    if let Ok(leaf) = std::fs::read_to_string(&marker) {
        remove_cgroup_tree(leaf.trim());
    }
    let _ = std::fs::remove_file(&marker);
}

/// The container's REAL cgroup v2 (read from the init's `/proc/<pid>/cgroup`) — covers
/// the rootless delegated leaf (`.../dlx-<id>`), where `Container::cgroup()` (the
/// static root-mode path) does not point. Fallback: `cgroup()`.
pub fn live_cgroup(container: &Container) -> String {
    container
        .pid
        .and_then(cgroup_of_pid)
        .unwrap_or_else(|| container.cgroup())
}

/// The cgroup v2 directory a process is in, from `/proc/<pid>/cgroup`.
fn cgroup_of_pid(pid: i32) -> Option<String> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let rel = s.lines().find_map(|l| l.strip_prefix("0::"))?;
    Some(format!("/sys/fs/cgroup{}", rel.trim()))
}

/// Whether the kernel enforces this container's recorded limits
/// (`memory_max`, `cpus`, `pids`): `Some(true)` when its init runs in a cgroup
/// leaf of its own, or below one, `Some(false)` when it stayed in the caller's
/// cgroup, `None` when it is not running (nothing to ask the kernel).
///
/// BUG FIXED HERE: without cgroup delegation `run` warns once that the limits
/// are NOT enforced and goes on, and the record keeps the requested values,
/// so `container inspect` showed `memory_max: "1686M"` and `cpus: "0.85"` for
/// a process in the session's own scope that the kernel caps at nothing. The
/// requested values stay in the record (the next start in a delegated session
/// applies them); this is the field that says whether they hold NOW.
pub fn limits_enforced(container: &Container) -> Option<bool> {
    if !container.is_live() {
        return None;
    }
    Some(limits_enforced_at(&live_cgroup(container), &container.id))
}

/// The path half of [`limits_enforced`], pure so it can be tested without a
/// kernel: whether `live` (the init's cgroup) is this container's own leaf or
/// sits below it.
///
/// The knobs are written on the leaf, and cgroup v2 limits are hierarchical:
/// `memory.max`, `cpu.max` and `pids.max` on `…/dlx-<id>` hold every process
/// in its subtree. So the question is the one [`accounting_cgroup`] already
/// answers, not «is the init's own cgroup the leaf».
///
/// BUG FIXED HERE: the check asked [`is_own_leaf`] of the init's cgroup, and a
/// container running systemd — `kind` nodes, this engine's `SystemContainer` —
/// moves its init into `…/dlx-<id>/init.scope`, so `container inspect` said
/// `limits_enforced: false` for a container the kernel was capping. Same root
/// cause as the 0,25 % CPU reading of ADR-0129 F1.
fn limits_enforced_at(live: &str, id: &str) -> bool {
    is_own_leaf(&accounting_cgroup_path(live, id), id)
}

/// The leaf names the engine gives a container's cgroup: `delonix-<id>` (root
/// mode, with or without a group), `dlx-<id>` (rootless, delegated) and the
/// CRI transient scope `delonix-<id>-<pid>.scope`.
fn is_own_leaf(cgroup: &str, id: &str) -> bool {
    let last = cgroup.rsplit('/').next().unwrap_or("");
    last == format!("delonix-{id}")
        || last == format!("dlx-{id}")
        || (last.starts_with(&format!("delonix-{id}-")) && last.ends_with(".scope"))
}

/// Per-container resource usage read directly from its live cgroup v2 leaf —
/// three cheap file reads (`memory.current`/`cpu.stat`/`io.stat`), no
/// subprocess. Safe to call every dashboard tick for every container, unlike
/// network bytes (`delonix_sdn::infra::container_net_bytes`, one `nsenter`+
/// `cat` per container — see `cmd/dash.rs`'s slow background refresh).
///
/// `cpu_usage_usec` is the RAW monotonic counter from `cpu.stat`
/// (`usage_usec`), not a percentage — the caller must keep the previous
/// sample and divide the delta by elapsed wall-clock time (the TUI does this
/// per-tick; a one-shot snapshot has no previous sample to diff against).
///
/// `io_read_bytes`/`io_write_bytes` are `None` (never `0`) when `io.stat`
/// doesn't exist at all — a rootless delegated leaf commonly does NOT have
/// the `io` controller delegated (see this repo's cgroup-delegation notes),
/// and a real "hasn't read/written yet" would be `Some(0)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContainerUsage {
    pub cpu_usage_usec: Option<u64>,
    pub mem_bytes: Option<u64>,
    pub io_read_bytes: Option<u64>,
    pub io_write_bytes: Option<u64>,
}

/// The cgroup a container's CONSUMPTION is read from, which is not always the
/// cgroup its init process sits in.
///
/// [`live_cgroup`] answers «where is the init», and that is the right question
/// whenever something has to reach the PROCESS: a freeze, a signal, an exec.
/// It is the wrong question for accounting as soon as the container runs a
/// cgroup manager of its own — and, for the same reason, the wrong question
/// for a hierarchical cgroup KNOB, which governs the subtree it is written on
/// and therefore belongs on the container's own leaf (see `regulate::sample`). systemd moves its init into `init.scope` and puts every
/// unit in sibling cgroups, so `cpu.stat` read at the init's own cgroup counts
/// pid 1 and nothing else — and `kind` nodes, and this engine's own
/// `SystemContainer`, are exactly that shape.
///
/// BUG FIXED HERE (measured 2026-12-13, this node's `kindest/node:v1.37.0`):
/// `…/dlx-<id>/init.scope/cpu.stat` said 6 s of CPU and 18 MiB of memory where
/// the container's own leaf `…/dlx-<id>` said 2 474 s and 920 MiB — **0,25 %
/// of the CPU and 2 % of the memory**. A meter that wrong is worse than no
/// meter, because a ceiling would be set from it. cgroup v2 aggregates a whole
/// subtree into its root, so reading the container's OWN leaf is both correct
/// and recursive: it is the init's cgroup for a plain container (nothing to
/// walk) and the parent of `init.scope` for a systemd one.
pub fn accounting_cgroup(container: &Container) -> String {
    accounting_cgroup_path(&live_cgroup(container), &container.id)
}

/// The path half of [`accounting_cgroup`], pure so it can be tested without a
/// kernel: walks up from `live` to the nearest ancestor that is this
/// container's own leaf, and returns `live` unchanged when there is none (a
/// container that never got a leaf is measured where it actually runs, which
/// is the honest reading and the one [`limits_enforced`] reports as `false`).
fn accounting_cgroup_path(live: &str, id: &str) -> String {
    let mut path = live;
    // Bounded: a delegated leaf is one or two levels above the init at most,
    // and an unbounded walk would climb out to `/sys/fs/cgroup` itself.
    for _ in 0..8 {
        if is_own_leaf(path, id) {
            return path.to_string();
        }
        match path.rsplit_once('/') {
            Some((parent, _)) if !parent.is_empty() => path = parent,
            _ => break,
        }
    }
    live.to_string()
}

/// Collects [`ContainerUsage`] for one container from its live cgroup.
/// Best-effort per field: a stopped container (dead/missing cgroup) simply
/// reads back all-`None`, never a fabricated zero.
pub fn container_usage(container: &Container) -> ContainerUsage {
    let base = accounting_cgroup(container);
    let mem_bytes = std::fs::read_to_string(format!("{base}/memory.current"))
        .ok()
        .and_then(|s| s.trim().parse().ok());
    let cpu_usage_usec = std::fs::read_to_string(format!("{base}/cpu.stat"))
        .ok()
        .and_then(|s| parse_cpu_stat_usage_usec(&s));
    let (io_read_bytes, io_write_bytes) = std::fs::read_to_string(format!("{base}/io.stat"))
        .ok()
        .map(|s| parse_io_stat_totals(&s))
        .map(|(r, w)| (Some(r), Some(w)))
        .unwrap_or((None, None));
    ContainerUsage {
        cpu_usage_usec,
        mem_bytes,
        io_read_bytes,
        io_write_bytes,
    }
}

/// Extracts `usage_usec` from a `cpu.stat` blob (`key value` lines).
fn parse_cpu_stat_usage_usec(s: &str) -> Option<u64> {
    s.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())
}

/// Sums `rbytes`/`wbytes` across every device line of `io.stat`. Format:
/// `<major:minor> rbytes=<n> wbytes=<n> rios=<n> wios=<n> ...` — one line per
/// block device the cgroup has touched. A container normally touches only
/// its overlay's backing device, but summing every line is correct either way.
fn parse_io_stat_totals(s: &str) -> (u64, u64) {
    let mut r = 0u64;
    let mut w = 0u64;
    for line in s.lines() {
        for field in line.split_whitespace() {
            if let Some(v) = field.strip_prefix("rbytes=") {
                r += v.parse::<u64>().unwrap_or(0);
            } else if let Some(v) = field.strip_prefix("wbytes=") {
                w += v.parse::<u64>().unwrap_or(0);
            }
        }
    }
    (r, w)
}

#[cfg(test)]
mod container_usage_tests {
    use super::*;

    /// The measured defect: a systemd container's init sits in `init.scope`,
    /// whose `cpu.stat` counts pid 1 alone. Accounting has to climb to the
    /// container's own leaf, which cgroup v2 reports for the whole subtree.
    #[test]
    fn accounting_climbs_out_of_the_init_scope_of_a_systemd_container() {
        let id = "0df0ec3f035cbc58";
        let live = format!("/sys/fs/cgroup/user.slice/app.slice/dlx-{id}/init.scope");
        assert_eq!(
            accounting_cgroup_path(&live, id),
            format!("/sys/fs/cgroup/user.slice/app.slice/dlx-{id}")
        );
    }

    /// And deeper nesting than one level, because a unit of that systemd is
    /// one more level down again.
    #[test]
    fn accounting_climbs_out_of_a_nested_unit_too() {
        let id = "0df0ec3f035cbc58";
        let live = format!("/sys/fs/cgroup/app.slice/dlx-{id}/kubelet.slice/kubelet.service");
        assert_eq!(
            accounting_cgroup_path(&live, id),
            format!("/sys/fs/cgroup/app.slice/dlx-{id}")
        );
    }

    /// A plain container's init IS in the leaf: the walk must be a no-op, or
    /// the fix would start measuring the whole `dlx-containers` slice — every
    /// container on the node — as if it were this one.
    #[test]
    fn accounting_leaves_a_plain_container_where_it_is() {
        let id = "2475904bff219b82";
        let live = format!("/sys/fs/cgroup/user.slice/dlx-containers/dlx-{id}");
        assert_eq!(accounting_cgroup_path(&live, id), live);
    }

    /// The CRI transient scope is a leaf of its own, under a kubelet parent.
    #[test]
    fn accounting_accepts_the_cri_transient_scope_as_the_leaf() {
        let id = "abc123";
        let live = format!("/sys/fs/cgroup/kubepods.slice/delonix-{id}-4242.scope");
        assert_eq!(accounting_cgroup_path(&live, id), live);
    }

    /// No leaf anywhere above: the container stayed in the caller's cgroup and
    /// is measured there. Climbing on would bill it for the whole session.
    #[test]
    fn accounting_without_a_leaf_measures_where_the_process_actually_is() {
        let live = "/sys/fs/cgroup/user.slice/user-1000.slice/session-3.scope";
        assert_eq!(accounting_cgroup_path(live, "deadbeef"), live);
    }

    /// The defect `limits_enforced` carried after the accounting fix: a
    /// systemd container's init sits in `init.scope`, one level below the leaf
    /// that holds `memory.max`/`cpu.max`/`pids.max`, and the old check judged
    /// `init.scope` — `false` for a container the kernel was capping.
    #[test]
    fn limits_hold_for_a_systemd_container_whose_init_is_below_its_leaf() {
        let id = "0df0ec3f035cbc58";
        assert!(limits_enforced_at(
            &format!("/sys/fs/cgroup/user.slice/app.slice/dlx-{id}/init.scope"),
            id
        ));
        assert!(limits_enforced_at(
            &format!("/sys/fs/cgroup/app.slice/dlx-{id}/kubelet.slice/kubelet.service"),
            id
        ));
        assert!(limits_enforced_at(
            &format!("/sys/fs/cgroup/delonix.slice/web/delonix-{id}/init.scope"),
            id
        ));
    }

    /// And the fix must not turn the honest `false` into a `true`: a plain
    /// container and the CRI scope are their own leaf, and a process left in
    /// the session's scope — or in ANOTHER container's leaf — is capped by
    /// nothing of this container's.
    #[test]
    fn limits_enforced_still_says_false_without_a_leaf_of_this_container() {
        let id = "2475904bff219b82";
        assert!(limits_enforced_at(
            &format!("/sys/fs/cgroup/user.slice/dlx-containers/dlx-{id}"),
            id
        ));
        assert!(limits_enforced_at(
            &format!("/sys/fs/cgroup/kubepods.slice/delonix-{id}-4242.scope"),
            id
        ));
        assert!(!limits_enforced_at(
            "/sys/fs/cgroup/user.slice/user-1000.slice/session-3.scope",
            id
        ));
        assert!(!limits_enforced_at(
            &format!("/sys/fs/cgroup/delonix.slice/dlx-{id}ff/init.scope"),
            id
        ));
    }

    #[test]
    fn parse_cpu_stat_usage_usec_reads_the_right_field() {
        let s = "usage_usec 123456\nuser_usec 100000\nsystem_usec 23456\n";
        assert_eq!(parse_cpu_stat_usage_usec(s), Some(123456));
    }

    #[test]
    fn parse_cpu_stat_usage_usec_returns_none_without_the_field() {
        assert_eq!(parse_cpu_stat_usage_usec("nr_periods 0\n"), None);
        assert_eq!(parse_cpu_stat_usage_usec(""), None);
    }

    #[test]
    fn parse_io_stat_totals_sums_all_devices() {
        let s =
            "8:0 rbytes=1000 wbytes=2000 rios=1 wios=1\n8:16 rbytes=500 wbytes=0 rios=1 wios=0\n";
        assert_eq!(parse_io_stat_totals(s), (1500, 2000));
    }

    #[test]
    fn parse_io_stat_totals_empty_gives_zero() {
        assert_eq!(parse_io_stat_totals(""), (0, 0));
    }
}

/// Suspends (`pause`) or resumes (`unpause`) a container using the cgroup v2
/// *freezer* (`cgroup.freeze`): `1` freezes all processes, `0` resumes. Unlike
/// `SIGSTOP`, it is atomic for the whole tree and invisible to the
/// process (cannot be caught/ignored).
pub fn set_frozen(container: &Container, frozen: bool) -> Result<()> {
    if !container
        .pid
        .map(|p| safe_to_signal(p, container.pid_starttime))
        .unwrap_or(false)
    {
        return Err(Error::NotRunning(container.short_id().to_string()));
    }
    let path = format!("{}/cgroup.freeze", live_cgroup(container));
    std::fs::write(&path, if frozen { "1" } else { "0" }).map_err(|e| Error::Syscall {
        context: "cgroup.freeze",
        message: format!("{path}: {e}"),
    })?;
    Ok(())
}

/// `true` if the container is frozen (`cgroup.freeze` == 1).
pub fn is_frozen(container: &Container) -> bool {
    std::fs::read_to_string(format!("{}/cgroup.freeze", live_cgroup(container)))
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

/// Reconciles a container's `status` against the kernel reality (without
/// saving it — the caller saves if it returns `true`). Centralizes the 6-state
/// logic in the listings (`ps`, API, Console):
///   * Running + dead pid  → **Crashed** (unexpected death; a clean stop would already have
///     set Stopped). pid = None.
///   * Running + frozen     → **Paused** (cgroup freezer active).
///   * Paused + thawed      → **Running** (resumed externally).
///   * Paused + dead pid    → **Crashed**.
///
/// Terminal states (Stopped/Failed/Crashed) and Created are not touched.
pub fn reconcile_status(c: &mut Container) -> bool {
    // `safe_to_signal` (not raw `is_alive`) to close the PID-reuse window:
    // if the init died and the kernel recycled the PID for a process belonging to the
    // host, `is_alive` would give `true` and the container would be stuck in Running
    // pointing to a PID that is not its own. The recorded `starttime` breaks the tie.
    match c.status {
        Status::Running => match c.pid {
            Some(pid) if !safe_to_signal(pid, c.pid_starttime) => {
                c.status = Status::Crashed;
                c.crash_reason = Some(crash_reason_of(pid, c.pid_starttime).to_string());
                c.crashed_at = Some(now_unix());
                c.pid = None;
                true
            }
            Some(_) if is_frozen(c) => {
                c.status = Status::Paused;
                true
            }
            _ => false,
        },
        Status::Paused => match c.pid {
            Some(pid) if !safe_to_signal(pid, c.pid_starttime) => {
                c.status = Status::Crashed;
                c.crash_reason = Some(crash_reason_of(pid, c.pid_starttime).to_string());
                c.crashed_at = Some(now_unix());
                c.pid = None;
                true
            }
            Some(_) if !is_frozen(c) => {
                c.status = Status::Running;
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// What actually happened to an `update_limits` — and it is THREE things, not two.
///
/// The previous version returned `Result<()>` and exited with `Ok(())` when the
/// cgroup did not exist, merging two opposite cases into one answer. The caller
/// printed «resource limits updated» for both and persisted the value, so the
/// record started disagreeing with the kernel and `describe` confirmed a limit
/// that did not exist.
///
/// The missing distinction is not cosmetic: a STOPPED container without a cgroup
/// is correct — the limit applies on the next `start`, which rebuilds the cgroup
/// from the record. A RUNNING container without one is the opposite: the write did
/// not happen, will not happen, and what the user asked for is not in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitUpdate {
    /// Written to the live cgroup: in force now, without the PID changing.
    Applied,
    /// Stopped container — only the record changes, and the next `start` applies it.
    ///
    /// **Not reachable through the CLI's `container update`**, which refuses before
    /// getting here («the hot update acts on the LIVE process»); measured, not
    /// deduced. It exists because `update_limits` is public engine API and a direct
    /// caller can be in this situation — and because the alternative was returning
    /// `NotEnforced` for a stopped container, which would say «not in force, and the
    /// remedy is environmental» when the remedy is simply to start it.
    Deferred,
    /// **Running container whose cgroup DOES NOT EXIST at the expected path.** The
    /// request is not in force and will not become so on its own.
    ///
    /// **Measured, and not what it looked like.** The obvious hypothesis —
    /// «rootless without delegation» — is WRONG: in an SSH session without
    /// delegation the container lands in the session's own scope, which DOES exist,
    /// so the write is attempted and fails loudly with `Permission denied`
    /// (confirmed in a VM, `session-5.scope`, root:root). That path was already
    /// honest and stays so.
    ///
    /// What reaches here is the cgroup having disappeared between resolving the
    /// container and writing — typically a container in the act of dying, where
    /// `live_cgroup` can no longer read `/proc/<pid>/cgroup` and falls back to the
    /// static `delonix.slice/delonix-<id>`, which does not exist in rootless. Rare,
    /// and it was precisely by being rare that it passed as «updated» unnoticed.
    NotEnforced,
}

/// The smallest memory ceiling a container may be given (Docker's own floor).
/// Below it the init is killed before it can run anything.
pub const MIN_MEMORY_BYTES: u64 = 6 * 1024 * 1024;

/// Refuses a `--memory` below [`MIN_MEMORY_BYTES`]. A value that is not a size is
/// left to the parser that names it. PURE.
pub fn check_memory_floor(memory: &str) -> Result<()> {
    match try_mem_bytes(memory) {
        Some(b) if b < MIN_MEMORY_BYTES => Err(Error::InvalidMemoryLimit(format!(
            "--memory {memory}: the minimum is 6M (a bare number is bytes)"
        ))),
        _ => Ok(()),
    }
}

/// Refuses a live ceiling the container is already past. The kernel accepts it
/// and kills what does not fit, so the update reported success over a dead
/// container. Only `anon` is counted: the page cache is reclaimed. PURE.
fn refuse_limit_below_usage(memory: &str, memory_stat: &str) -> Result<()> {
    let anon = memory_stat
        .lines()
        .find_map(|l| l.strip_prefix("anon "))
        .and_then(|v| v.trim().parse::<u64>().ok());
    match (try_mem_bytes(memory), anon) {
        (Some(limit), Some(used)) if used >= limit => Err(Error::InvalidMemoryLimit(format!(
            "--memory {memory}: the container's processes hold {used} bytes right now, so the \
             kernel would kill them — pick a higher limit, or stop the container first"
        ))),
        _ => Ok(()),
    }
}

/// Rewrites, LIVE, a container's cgroup limits (`docker update`).
///
/// Returns which of the three cases happened — see `LimitUpdate`. The caller MUST
/// distinguish them: saying "updated" about a `NotEnforced` is exactly the
/// dishonest reporting this engine hunts down everywhere else.
pub fn update_limits(
    container: &Container,
    memory: Option<&str>,
    cpus: Option<&str>,
) -> Result<LimitUpdate> {
    let cg = live_cgroup(container);
    if !std::path::Path::new(&cg).exists() {
        // The question that separates the two cases is "is this container ALIVE?", and the
        // honest answer uses the same `safe_to_signal` as the rest of the engine (the
        // pid+starttime pair, so a recycled PID is not mistaken for alive).
        let alive = container
            .pid
            .is_some_and(|p| safe_to_signal(p, container.pid_starttime));
        return Ok(if alive {
            LimitUpdate::NotEnforced
        } else {
            LimitUpdate::Deferred
        });
    }
    if let Some(m) = memory {
        let stat = std::fs::read_to_string(format!("{cg}/memory.stat")).unwrap_or_default();
        refuse_limit_below_usage(m, &stat)?;
        write_limit(&cg, "memory.max", m)?;
    }
    if let Some(c) = cpus {
        write_limit(&cg, "cpu.max", &cpu_max_value(c))?;
    }
    Ok(LimitUpdate::Applied)
}

/// A partial resource update — ADR 0038 item 4's
/// [`update_kube_resources`] input, built from a CRI `UpdateContainerResources`.
///
/// Each field follows [`update_limits`]'s own convention: `None`/an empty
/// slice means "leave this one as it is", never "clear it". The CRI wire
/// format has no way to ask for the second thing on this RPC — an update is a
/// PARTIAL request (a kubelet in-place resize, or `crictl update`, only ever
/// sets what changed) — unlike `CreateContainer`'s OWN "not specified" for
/// the identical proto fields, which means "no limit": the same zero, two
/// different RPCs, two different questions, because one establishes a NEW
/// state with nothing to inherit and the other mutates one that already
/// exists.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResourceUpdate<'a> {
    pub memory: Option<&'a str>,
    pub cpus: Option<&'a str>,
    pub cpu_weight: Option<&'a str>,
    pub cpuset: Option<&'a str>,
    pub cpuset_mems: Option<&'a str>,
    pub hugepage_limits: &'a [(String, u64)],
    pub unified: &'a [(String, String)],
    pub oom_score_adj: Option<i32>,
}

/// PURE. The `(sv)` properties [`set_unit_properties`] sends for a LIVE
/// update — only what `u` actually gives becomes a property; everything
/// systemd was not told about keeps whatever it already had, which is what
/// `SetUnitProperties(runtime=false, …)` means by design. Same shapes as
/// `transient_scope_argv`'s own properties (same types, same
/// `cpuset_to_mask`) — the two write the SAME properties of the SAME kind of
/// unit; only the call around them differs (`StartTransientUnit` creates one,
/// this mutates one already running).
fn unit_properties_for_update(u: &ResourceUpdate) -> Result<Vec<Vec<String>>> {
    let mut props: Vec<Vec<String>> = Vec::new();
    if let Some(m) = u.memory {
        match memory_bytes_or_unlimited(m)? {
            Some(b) => {
                props.push(vec!["MemoryMax".into(), "t".into(), b.to_string()]);
                props.push(vec!["MemorySwapMax".into(), "t".into(), "0".into()]);
            }
            None => {
                props.push(vec!["MemoryMax".into(), "t".into(), u64::MAX.to_string()]);
                props.push(vec![
                    "MemorySwapMax".into(),
                    "t".into(),
                    u64::MAX.to_string(),
                ]);
            }
        }
    }
    if let Some(c) = u.cpus {
        let q = cpu_quota_usec_or_unlimited(c)?.unwrap_or(u64::MAX);
        props.push(vec!["CPUQuotaPerSecUSec".into(), "t".into(), q.to_string()]);
    }
    if let Some(w) = u.cpu_weight {
        let w = cgroup_weight_value(w, "cpu-weight")?;
        props.push(vec!["CPUWeight".into(), "t".into(), w.to_string()]);
    }
    if let Some(set) = u.cpuset {
        let mask = cpuset_to_mask(set)
            .ok_or_else(|| Error::InvalidCpuset(format!("--cpuset {set}: not a CPU list")))?;
        let mut p = vec![
            "AllowedCPUs".to_string(),
            "ay".to_string(),
            mask.len().to_string(),
        ];
        p.extend(mask.iter().map(u8::to_string));
        props.push(p);
    }
    if let Some(mems) = u.cpuset_mems {
        let mask = cpuset_to_mask(mems).ok_or_else(|| {
            Error::InvalidCpuset(format!("cpuset_mems {mems}: not a memory-node list"))
        })?;
        let mut p = vec![
            "AllowedMemoryNodes".to_string(),
            "ay".to_string(),
            mask.len().to_string(),
        ];
        p.extend(mask.iter().map(u8::to_string));
        props.push(p);
    }
    Ok(props)
}

/// Calls `busctl … SetUnitProperties` against an already-running scope —
/// ADR 0038 item 4's live-update mechanism, proved in the item 1 spike
/// ("SetUnitProperties live → … with the SAME PID"). `runtime=false`: the
/// change is meant to survive past this boot, same as the properties
/// `transient_scope_argv` sets at creation.
fn set_unit_properties(unit: &str, u: &ResourceUpdate) -> Result<()> {
    let props = unit_properties_for_update(u)?;
    if props.is_empty() {
        return Ok(());
    }
    let mut argv: Vec<String> = [
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "SetUnitProperties",
        "sba(sv)",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    argv.push(unit.to_string());
    argv.push("false".to_string());
    argv.push(props.len().to_string());
    for p in props {
        argv.extend(p);
    }
    let out = std::process::Command::new("busctl")
        .args(&argv)
        .output()
        .map_err(|e| Error::Syscall {
            context: "cgroup",
            message: format!("busctl (needed for the systemd cgroup driver): {e}"),
        })?;
    if !out.status.success() {
        return Err(Error::Syscall {
            context: "cgroup",
            message: format!(
                "systemd refused to update {unit}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        });
    }
    Ok(())
}

/// [`apply_oom_score_adj`]'s sibling for a LIVE update from OUTSIDE the
/// container (the CRI server, not the container's own init writing to
/// `/proc/self/`) — targets the recorded pid's own file. Best-effort, same
/// reason as `update_limits`'s own writes: a pid that just exited is a race,
/// not a bug, and `update_kube_resources` has already judged liveness before
/// calling this.
fn apply_oom_score_adj_external(pid: i32, adj: i32) {
    let _ = std::fs::write(
        format!("/proc/{pid}/oom_score_adj"),
        adj.clamp(-1000, 1000).to_string(),
    );
}

/// `update_limits` widened to every field ADR 0038 item 3 added, and
/// PLACEMENT-AWARE (ADR 0038 item 4): a container the kubelet placed in a
/// SYSTEMD scope (item 1) updates through [`set_unit_properties`], so
/// `systemctl show`/`status` keep telling the truth about it instead of a
/// raw write the unit's own bookkeeping never hears about.
/// `hugepage_limits`/`unified` have no systemd property either way and are
/// written straight to the scope's own cgroup, exactly as creation does.
/// Everything else (no kubelet parent, or the cgroupfs driver) writes
/// directly to the live leaf — [`update_limits`]'s own path, widened in place.
pub fn update_kube_resources(container: &Container, u: &ResourceUpdate) -> Result<LimitUpdate> {
    let cg = live_cgroup(container);
    if !std::path::Path::new(&cg).exists() {
        let alive = container
            .pid
            .is_some_and(|p| safe_to_signal(p, container.pid_starttime));
        return Ok(if alive {
            LimitUpdate::NotEnforced
        } else {
            LimitUpdate::Deferred
        });
    }
    match container.kube_cgroup.as_ref() {
        Some(k) if k.driver == KubeCgroupDriver::Systemd => {
            let unit = format!(
                "delonix-{}-{}.scope",
                container.id,
                container.pid.unwrap_or(0)
            );
            set_unit_properties(&unit, u)?;
        }
        _ => {
            if let Some(m) = u.memory {
                write_limit(&cg, "memory.max", m)?;
            }
            if let Some(c) = u.cpus {
                write_limit(&cg, "cpu.max", &cpu_max_value(c))?;
            }
            if let Some(w) = u.cpu_weight {
                let _ = std::fs::write(format!("{cg}/cpu.weight"), w);
            }
            if let Some(set) = u.cpuset {
                let _ = std::fs::write(format!("{cg}/cpuset.cpus"), set);
            }
            if let Some(mems) = u.cpuset_mems {
                let _ = std::fs::write(format!("{cg}/cpuset.mems"), mems);
            }
        }
    }
    // Neither systemd property above covers hugetlb/unified; both write
    // straight to the scope/leaf's own cgroup regardless of placement.
    for (size, limit) in u.hugepage_limits {
        let _ = std::fs::write(
            format!("{cg}/hugetlb.{size}.limit_in_bytes"),
            limit.to_string(),
        );
    }
    for (key, value) in u.unified {
        let _ = std::fs::write(format!("{cg}/{key}"), value);
    }
    if let (Some(adj), Some(pid)) = (u.oom_score_adj, container.pid) {
        apply_oom_score_adj_external(pid, adj);
    }
    Ok(LimitUpdate::Applied)
}

/// Removes a container. If it is running, requires `force` (and kills it).
///
/// **With `force`, it returns only once the process has EXITED, not once it was
/// signalled** — the same wait [`stop`] already had. SIGKILL is delivered at
/// once; the exit is not: the init is PID 1 of its own pid namespace, and its
/// exit tears down its mount namespace, whose overlay flushes the upper
/// filesystem to disk (`wb_wait_for_completion`, state `D`). Measured
/// 2026-09-28 on a pod member (`sleep 300`): 0.4 s with a quiet disk, 20 s with
/// a build writing to the same filesystem — and at load ~111 the members of five
/// pods were still there after the chaos harness had deleted its whole sandbox.
/// Returning at the signal made `rm -f` report success, and `ps -a` stop
/// listing the container, while its process, its supervisor (the `netns run`
/// that reaps it) and its log shim (a zombie by then) were all still on the host;
/// the caller went on to purge the directory the overlay was still flushing, and
/// `delete pod` to detach the netns under it.
///
/// Waiting on PID 1 covers the whole pid namespace: the kernel kills and reaps
/// every other process in it before PID 1 becomes a zombie. The supervisor then
/// reaps it and exits on its own.
///
/// Bounded like [`stop`]. Past the bound the record is KEPT and the error says
/// so ([`Error::StillExiting`]): dropping it would leave a live process that no
/// listing shows and no later `rm` can find.
pub fn remove(
    store: &impl StateRepository<Container>,
    container: &Container,
    force: bool,
) -> Result<()> {
    remove_waiting(
        store,
        container,
        force,
        Signal::SIGKILL,
        KILL_EXIT_WAIT_TICKS,
    )
}

/// [`remove`] with the signal and the exit-wait budget (100 ms ticks) as
/// parameters — the tests need a process that outlives its signal, and no
/// process outlives a SIGKILL on demand.
fn remove_waiting(
    store: &impl StateRepository<Container>,
    container: &Container,
    force: bool,
    signal: Signal,
    exit_ticks: u64,
) -> Result<()> {
    // The record is removed under its lock, and only if it names no live
    // process ([`StateRepository::remove_unless`]). `container` was read before
    // the signal and the wait; a `start` in flight can publish its incarnation in
    // that interval, and removing the record then — what a bare `remove` did —
    // left the new process running with nothing naming it. When that happened,
    // the incarnation it names is the next one to stop. A few rounds, because
    // each one stops a start that had already begun: a new one cannot begin
    // once the record is gone (`publish_incarnation` refuses it).
    let mut cur = container.clone();
    let mut signalled = false;
    for _ in 0..REMOVE_ROUNDS {
        if let Some(pid) = cur.pid {
            let st = cur.pid_starttime;
            if safe_to_signal(pid, st) {
                if !force {
                    return Err(Error::AlreadyRunning(format!(
                        "container {} is running (use --force)",
                        cur.short_id()
                    )));
                }
                // The intent goes into the record BEFORE the signal, as `stop`'s
                // does: past the wait below the record is kept, and its
                // supervisor reads it when the process exits at last.
                record_removal_intent(store, &cur.id)?;
                let _ = kill(Pid::from_raw(pid), signal);
                signalled = true;
                if !wait_until_gone(pid, st, exit_ticks) {
                    return Err(Error::StillExiting(format!(
                        "container {}: {signal} sent, but pid {pid} is still exiting after {}s{} — \
                         the container is kept; run `rm -f` again once it is gone",
                        cur.short_id(),
                        exit_ticks / 10,
                        exit_blocker(pid)
                    )));
                }
            }
        }
        // «Still running» as the wait above measures it: a zombie is gone.
        // `is_live` counts one as alive, and the process just killed is a zombie
        // until its supervisor reaps it — measured: the removal kept finding it.
        let running = |r: &Container| r.pid.is_some_and(|p| !process_gone(p, r.pid_starttime));
        let removed = match store.remove_unless(&cur.id, running) {
            // The supervisor of a `--rm` removes the record the moment the process
            // we signalled dies: it is gone, which is what was asked (#1801).
            Err(e) if signalled && e.is_not_found() => None,
            r => r?,
        };
        match removed {
            None => {
                remove_container_cgroup(&cur);
                return Ok(());
            }
            Some(newer) => cur = newer,
        }
    }
    Err(Error::AlreadyRunning(format!(
        "container {} was started again {REMOVE_ROUNDS} times while it was being removed — \
         the container is kept",
        cur.short_id()
    )))
}

/// Marks the container as one its operator wants gone, before a forced removal
/// signals it: `stopped_by_user`, the desired state a `--restart` supervisor
/// consults before it restarts.
///
/// **A removal that gives up is still a removal that was asked for.** `rm -f`
/// keeps the record when the exit outlives its wait ([`Error::StillExiting`]),
/// and the record said nothing about why the process had died: its supervisor
/// read a dead container nobody had stopped and restarted it (measured twice on
/// 2026-10-02, `--restart always` on a saturated disk: DX-8101, then `Up` with
/// RESTARTS 1 once the exit came). With the mark the supervisor records
/// `Stopped` and leaves; the container stays, stopped, for the `rm` the error
/// asks for — or for a `start`, which clears the mark like after any `stop`.
///
/// A record already gone is the removal's own business a few lines below; any
/// other failure stops the removal before anything was signalled.
fn record_removal_intent(store: &impl StateRepository<Container>, id: &str) -> Result<()> {
    let marked = store.update(id, |cur| {
        if cur.stopped_by_user {
            return false;
        }
        cur.stopped_by_user = true;
        true
    });
    match marked {
        Err(e) if !e.is_not_found() => Err(e.into()),
        _ => Ok(()),
    }
}

/// How many incarnations one `rm -f` stops before it gives up — see
/// [`remove_waiting`]. Each round is a start that was already past its checks
/// when the removal began; one is the realistic case.
const REMOVE_ROUNDS: usize = 3;

#[cfg(test)]
mod record_exit_tests {
    use super::*;

    fn running(pid: i32, starttime: u64) -> Container {
        let mut c = Container::new(
            "b".repeat(16),
            "inc".into(),
            "/tmp/nonexistent".into(),
            vec!["/bin/true".into()],
            "64M".into(),
        );
        c.pid = Some(pid);
        c.pid_starttime = Some(starttime);
        c.status = Status::Running;
        c
    }

    /// A reader that looked between the death and this write recorded «the process
    /// is gone, cause unknown». The cause is known now, a signal included.
    #[test]
    fn a_readers_guess_gives_way_to_the_exit_that_was_waited_on() {
        for (status, code) in [(Status::Failed(7), 7), (Status::Crashed, 137)] {
            let mut c = running(100, 5);
            c.pid = None;
            c.status = Status::Crashed;
            c.crash_reason = Some("process_gone".into());
            c.crashed_at = Some(1);
            assert!(record_exit(&mut c, 100, Some(5), &status, false));
            assert_eq!(c.status.exit_code(), code);
            assert_eq!((c.crash_reason, c.crashed_at), (None, None));
        }
    }

    /// **The end of one incarnation is never written over the next one.**
    ///
    /// The defect measured on 2026-09-17: `stop -t 0` + `start` of a pod member
    /// left it `Crashed` with `pid: null` in 7 of 10 runs, because the old
    /// supervisor only finished its `waitpid` after `start` had saved the new process.
    #[test]
    fn a_record_of_another_incarnation_is_left_untouched() {
        let mut c = running(200, 7);
        assert!(!record_exit(&mut c, 100, Some(5), &Status::Crashed, false));
        assert_eq!(c.status, Status::Running);
        assert_eq!(c.pid, Some(200));
    }

    /// The same pid number, recycled by the new incarnation, is not the old one.
    #[test]
    fn a_recycled_pid_is_not_the_same_incarnation() {
        let mut c = running(100, 9);
        assert!(!record_exit(&mut c, 100, Some(5), &Status::Crashed, true));
        assert_eq!(c.status, Status::Running);
        assert_eq!(c.crash_reason, None);
    }

    /// The death of the incarnation that was waited on is still recorded, as it was.
    #[test]
    fn the_own_incarnation_records_the_real_status() {
        let mut c = running(100, 5);
        assert!(record_exit(&mut c, 100, Some(5), &Status::Failed(3), false));
        assert_eq!(c.status, Status::Failed(3));
        assert_eq!(c.pid, None);
    }

    /// A `stop` already recorded wins over the SIGKILL, even when the `start` that
    /// followed has already cleared `stopped_by_user` — the window in which the
    /// flag alone let a requested stop read as a crash.
    #[test]
    fn a_recorded_stop_does_not_become_a_crash() {
        let mut c = running(100, 5);
        c.pid = None;
        c.status = Status::Stopped;
        c.stopped_by_user = false;
        assert!(record_exit(&mut c, 100, Some(5), &Status::Crashed, true));
        assert_eq!(c.status, Status::Stopped);
        assert_eq!(c.crash_reason, None, "a requested stop is not an OOM");
    }

    /// With no stop at all, a SIGKILL is a crash — the guard must not hide it.
    #[test]
    fn a_crash_without_a_stop_is_still_a_crash() {
        let mut c = running(100, 5);
        assert!(record_exit(&mut c, 100, Some(5), &Status::Crashed, true));
        assert_eq!(c.status, Status::Crashed);
        assert_eq!(c.crash_reason.as_deref(), Some(OOM_KILLED));
    }
}

#[cfg(test)]
mod remove_tests {
    use super::*;
    use std::cell::RefCell;

    /// A one-record store: all `remove` needs, and it says whether the record
    /// is still there afterwards.
    struct OneRecord(RefCell<Option<Container>>);

    impl StateRepository<Container> for OneRecord {
        fn get(&self, _id: &str) -> delonix_model::Result<Container> {
            self.0
                .borrow()
                .clone()
                .ok_or_else(|| delonix_model::Error::NotFound("container".into()))
        }
        fn list(&self) -> delonix_model::Result<Vec<Container>> {
            Ok(self.0.borrow().iter().cloned().collect())
        }
        fn set(&self, _id: &str, value: &Container) -> delonix_model::Result<()> {
            *self.0.borrow_mut() = Some(value.clone());
            Ok(())
        }
        fn update<F>(&self, id: &str, f: F) -> delonix_model::Result<Container>
        where
            F: FnOnce(&mut Container) -> bool,
        {
            let mut c = self.get(id)?;
            if f(&mut c) {
                self.set(id, &c)?;
            }
            Ok(c)
        }
        fn remove(&self, _id: &str) -> delonix_model::Result<()> {
            *self.0.borrow_mut() = None;
            Ok(())
        }
    }

    /// A running container whose init is `child` — a real process of this test.
    fn record_of(child: &std::process::Child) -> Container {
        let pid = child.id() as i32;
        let mut c = Container::new(
            format!("rmwait{:010}", child.id()),
            "rmwait".into(),
            "/tmp/nonexistent".into(),
            vec!["sleep".into()],
            "64M".into(),
        );
        c.pid = Some(pid);
        c.pid_starttime = proc_starttime(pid);
        c.status = Status::Running;
        c
    }

    /// **`rm -f` returns once the process has exited, not once it was signalled.**
    /// Returning at the signal is what let pod members outlive `delete pod
    /// --force` under load (measured 2026-09-28; see [`remove`]).
    ///
    /// The process here exits a full second AFTER its signal — the shape of an
    /// init whose exit is stuck flushing its overlay. A plain `sleep` would not
    /// do: it dies at once on SIGKILL, and the test passed with the wait removed.
    #[test]
    fn a_forced_remove_returns_after_the_process_exited() {
        let mut child = std::process::Command::new("sh")
            .args([
                "-c",
                "trap 'sleep 1; exit 0' TERM; while :; do sleep 0.1; done",
            ])
            .spawn()
            .expect("sh");
        // The trap must be installed before the signal, or `sh` dies at once.
        std::thread::sleep(Duration::from_millis(300));
        let c = record_of(&child);
        let store = OneRecord(RefCell::new(Some(c.clone())));
        let t0 = std::time::Instant::now();
        let r = remove_waiting(&store, &c, true, Signal::SIGTERM, KILL_EXIT_WAIT_TICKS);
        let took = t0.elapsed();
        let gone = process_gone(c.pid.unwrap(), c.pid_starttime);
        let _ = child.kill();
        let _ = child.wait();
        r.expect("rm -f");
        assert!(
            gone,
            "rm -f returned after {took:?} with the process still there"
        );
        assert!(took >= Duration::from_millis(800), "it waited: {took:?}");
        assert!(store.0.borrow().is_none(), "the record is removed");
    }

    /// **Past the budget, the record is KEPT and the error says why.** Dropping
    /// it left a live process that no listing showed and no later `rm` could find.
    /// SIGWINCH stands in for a SIGKILL whose exit never comes: `sleep` ignores it.
    #[test]
    fn a_process_that_outlives_the_wait_keeps_its_record() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let c = record_of(&child);
        let store = OneRecord(RefCell::new(Some(c.clone())));
        let err = remove_waiting(&store, &c, true, Signal::SIGWINCH, 2).unwrap_err();
        let alive = !process_gone(c.pid.unwrap(), c.pid_starttime);
        let _ = child.kill();
        let _ = child.wait();
        assert!(alive, "the stand-in signal must not have ended the process");
        assert!(matches!(err, Error::StillExiting(_)), "{err}");
        assert_eq!(err.number(), 8101);
        let msg = err.to_string();
        assert!(msg.contains("still exiting"), "{msg}");
        assert!(
            msg.contains("(state S"),
            "names what the process is doing: {msg}"
        );
        assert!(store.0.borrow().is_some(), "the record must survive: {msg}");
    }

    /// **A forced removal that gave up is still a removal the operator asked for.**
    ///
    /// Measured twice on 2026-10-02, `run -d --restart always` then `rm -f` on a
    /// saturated disk: the SIGKILL was sent, the exit took minutes, `rm -f`
    /// answered DX-8101 and kept the record — and when the process exited at
    /// last its supervisor restarted it (`Up`, RESTARTS 1). The record said
    /// nothing about the removal, so the supervisor read a dead container nobody
    /// had stopped. `stop` records its intent before it signals; `rm -f` did not.
    ///
    /// This test is the supervisor: the parent of the process, running the same
    /// `wait_and_record` and asking the same `resume_restart`. SIGWINCH stands in
    /// for the SIGKILL whose exit outlives the budget.
    #[test]
    fn a_forced_remove_that_gave_up_is_not_restarted_by_the_supervisor() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let mut c = record_of(&child);
        c.restart_policy = Some("always".into());
        let store = OneRecord(RefCell::new(Some(c.clone())));
        let err = remove_waiting(&store, &c, true, Signal::SIGWINCH, 2).unwrap_err();
        assert!(matches!(err, Error::StillExiting(_)), "{err}");

        // The exit comes at last, and the supervisor reaps and records it.
        let _ = child.kill();
        let status = wait_and_record(&store, &mut c).expect("the supervisor's wait");
        // `wait_and_record` reaped it: `child` must not be waited on again.
        std::mem::forget(child);
        assert!(
            delonix_compute::launch::should_restart("always", &status, 0),
            "the policy alone would restart it ({status:?}) — the record has to say no"
        );
        let rec = store.0.borrow().clone().expect("the record is kept");
        assert!(
            !crate::supervise::resume_restart(Some(&rec)),
            "the supervisor would restart a container `rm -f` was asked to remove"
        );
        assert_eq!(
            rec.status,
            Status::Stopped,
            "a kill the operator asked for is not a crash"
        );
        assert_eq!(rec.pid, None);
    }

    /// **The supervisor's `die` event names the container as it is NOW.** Its
    /// copy of the record was read at start; a `container rename` while the
    /// process ran left `die` (and `system events`) with the old name, which no
    /// longer matches anything. docker's `die` carries the new name.
    #[test]
    fn the_supervisor_learns_a_rename_made_while_it_waited() {
        let child = std::process::Command::new("true").spawn().expect("true");
        let mut c = record_of(&child);
        let mut renamed = c.clone();
        renamed.name = "renamed-while-running".into();
        let store = OneRecord(RefCell::new(Some(renamed)));
        wait_and_record(&store, &mut c).expect("the supervisor's wait");
        std::mem::forget(child);
        assert_eq!(c.name, "renamed-while-running");
    }

    /// **A start that fails after the `clone` reaps its child before it returns.**
    /// Stopping at the SIGKILL left the process in its cgroup while it exited, so
    /// the cgroup could not be removed, and left a zombie behind in a caller that
    /// lives on (see [`discard_child`]). Here the child is ours, as in `spawn`: gone
    /// from `/proc` — not a zombie — the moment the call returns.
    #[test]
    fn a_discarded_child_is_reaped_not_left_a_zombie() {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let c = record_of(&child);
        let pid = c.pid.unwrap();
        discard_child(&c, Pid::from_raw(pid));
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "pid {pid} is still in /proc after discard_child (state {:?})",
            std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
        );
        // `child` is not waited on again: `discard_child` already reaped it.
        std::mem::forget(child);
    }

    /// **Nobody reads a crash between the exit and the record of it.** The lock is
    /// held while the child exits, so the supervisor has its status and cannot
    /// write it yet: the window a reader used to fall into, made long.
    #[test]
    fn a_reader_never_sees_a_crash_before_the_real_exit_code_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("containers")).unwrap();
        let child = std::process::Command::new("sh")
            .args(["-c", "sleep 0.3; exit 7"])
            .spawn()
            .expect("sh");
        let mut c = record_of(&child);
        let pid = child.id();
        // `wait_and_record` reaps it.
        std::mem::forget(child);
        store.save(&c).unwrap();
        let id = c.id.clone();
        std::thread::scope(|s| {
            let (held_tx, held_rx) = std::sync::mpsc::channel();
            let (store, id) = (&store, &id);
            s.spawn(move || {
                store
                    .update(id, |_| {
                        held_tx.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(1200));
                        false
                    })
                    .unwrap();
            });
            held_rx.recv().unwrap();
            let waiter = s.spawn(|| wait_and_record(store, &mut c).unwrap());
            std::thread::sleep(Duration::from_millis(800));
            let mut read = store.load(id).unwrap();
            assert!(
                !reconcile_status(&mut read),
                "a reader concluded {:?} while the exit was being recorded",
                read.status
            );
            assert_eq!(waiter.join().unwrap(), Status::Failed(7));
        });
        let rec = store.load(&id).unwrap();
        assert_eq!((rec.status, rec.pid), (Status::Failed(7), None));
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the exited process was never reaped"
        );
    }

    /// **A `stop` that outlives its budget keeps the process in the record.**
    ///
    /// It used to record `Stopped` with no pid after the bound, over a process
    /// still exiting: `rm -f` then had no pid to signal, and a `restart` started
    /// a second incarnation beside the dying one (see [`stop`]). SIGWINCH stands
    /// in for a SIGKILL whose exit never comes, and SIGTERM is ignored: the
    /// shell sets it to SIG_IGN, and `exec` hands that to `sleep`.
    #[test]
    fn a_stop_past_its_budget_keeps_the_process_recorded() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "trap '' TERM; exec sleep 30"])
            .spawn()
            .expect("sh");
        // The disposition must be in place before the SIGTERM, or it dies at once.
        std::thread::sleep(Duration::from_millis(300));
        let mut c = record_of(&child);
        let store = OneRecord(RefCell::new(Some(c.clone())));
        let err =
            stop_waiting(&store, &mut c, 0, Signal::SIGTERM, Signal::SIGWINCH, 2).unwrap_err();
        let alive = !process_gone(c.pid.unwrap(), c.pid_starttime);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            alive,
            "the stand-in signals must not have ended the process"
        );
        assert!(matches!(err, Error::StillExiting(_)), "{err}");
        assert_eq!(err.number(), 8101);
        assert!(err.to_string().contains("still exiting"), "{err}");
        let rec = store.0.borrow().clone().expect("the record");
        assert_eq!(
            (rec.status, rec.pid),
            (Status::Running, Some(child.id() as i32)),
            "the record must still name the process that has not exited"
        );
        assert!(c.pid.is_some(), "the caller's copy is not cleared either");
    }

    /// And a process that does exit is recorded `Stopped`, with no pid — the
    /// ordinary stop is unchanged.
    #[test]
    fn a_stop_that_ends_the_process_records_it_stopped() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let mut c = record_of(&child);
        let store = OneRecord(RefCell::new(Some(c.clone())));
        let r = stop_waiting(
            &store,
            &mut c,
            5,
            Signal::SIGTERM,
            Signal::SIGKILL,
            KILL_EXIT_WAIT_TICKS,
        );
        let _ = child.kill();
        let _ = child.wait();
        r.expect("stop");
        let rec = store.0.borrow().clone().expect("the record");
        assert_eq!((rec.status, rec.pid), (Status::Stopped, None));
    }

    /// Without `--force`, a running container is refused and nothing is signalled.
    #[test]
    fn remove_without_force_refuses_and_leaves_the_process_alone() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let c = record_of(&child);
        let store = OneRecord(RefCell::new(Some(c.clone())));
        let err = remove(&store, &c, false).unwrap_err();
        let alive = !process_gone(c.pid.unwrap(), c.pid_starttime);
        let _ = child.kill();
        let _ = child.wait();
        assert!(matches!(err, Error::AlreadyRunning(_)), "{err}");
        assert!(alive);
        assert!(store.0.borrow().is_some());
    }
}

#[cfg(test)]
mod limit_update_tests {
    use super::*;

    fn stopped() -> Container {
        Container::new(
            "a".repeat(16),
            "lim".into(),
            "/tmp/doesnotexist".into(),
            vec!["/bin/true".into()],
            "64M".into(),
        )
    }

    /// **A STOPPED container with no cgroup is not a failure — it is the normal case.**
    ///
    /// This is the side of `update_limits` that was always right and that the fix
    /// could not break: with no process there is no cgroup to write to, the record
    /// changes, and the next `start` rebuilds the cgroup from it. What was
    /// wrong was merging THIS with the opposite case (container ALIVE and with no cgroup, where
    /// the write did not happen and never will) and calling both "updated".
    #[test]
    fn a_stopped_container_defers_instead_of_lying() {
        let c = stopped();
        assert_eq!(c.pid, None, "the test container must be stopped");
        assert_eq!(
            update_limits(&c, Some("128M"), None).unwrap(),
            LimitUpdate::Deferred,
            "with no process, the limit applies on the next start — never \"updated\""
        );
    }

    /// A PID that no longer exists counts as stopped, not as alive-without-cgroup.
    ///
    /// The difference matters because the two messages are opposites: one says "applies
    /// on the next start" and the other says "not in force, and the remedy is the
    /// environment's". A record with a stale PID — what is left of a container
    /// killed abruptly — must fall into the first. It uses the same `safe_to_signal`
    /// (pid+starttime pair) as the rest of the engine, so a PID RECYCLED by some other
    /// process is not mistaken for alive.
    #[test]
    fn a_stale_pid_does_not_count_as_alive() {
        let mut c = stopped();
        c.pid = Some(0x7FFF_FFFE); // out of range of any real pid_max
        c.pid_starttime = Some(1);
        assert_eq!(
            update_limits(&c, Some("128M"), None).unwrap(),
            LimitUpdate::Deferred
        );
    }

    /// ADR 0038 item 4: `update_kube_resources` has the exact same two cases
    /// as `update_limits` for a dead/stopped container — it widens the FIELDS,
    /// not the liveness decision, which stays shared via `live_cgroup`.
    #[test]
    fn update_kube_resources_defers_on_a_stopped_container() {
        let c = stopped();
        let u = ResourceUpdate {
            memory: Some("128M"),
            ..Default::default()
        };
        assert_eq!(
            update_kube_resources(&c, &u).unwrap(),
            LimitUpdate::Deferred
        );
    }

    #[test]
    fn update_kube_resources_does_not_mistake_a_stale_pid_for_alive() {
        let mut c = stopped();
        c.pid = Some(0x7FFF_FFFE);
        c.pid_starttime = Some(1);
        let u = ResourceUpdate {
            memory: Some("128M"),
            ..Default::default()
        };
        assert_eq!(
            update_kube_resources(&c, &u).unwrap(),
            LimitUpdate::Deferred
        );
    }

    /// PURE. Only the properties `u` actually gives become `(sv)` entries —
    /// the whole point of a PARTIAL update (`SetUnitProperties` leaves
    /// anything not listed untouched).
    #[test]
    fn unit_properties_for_update_sends_only_what_was_asked() {
        let empty = unit_properties_for_update(&ResourceUpdate::default()).unwrap();
        assert!(
            empty.is_empty(),
            "nothing asked, nothing to send: {empty:?}"
        );

        let mem_only = unit_properties_for_update(&ResourceUpdate {
            memory: Some("128M"),
            ..Default::default()
        })
        .unwrap();
        let names: Vec<&str> = mem_only.iter().map(|p| p[0].as_str()).collect();
        assert_eq!(names, ["MemoryMax", "MemorySwapMax"], "{mem_only:?}");
        assert_eq!(mem_only[0][2], (128 * 1024 * 1024).to_string());
    }

    /// `memory: Some("max")` is a REQUEST to go unlimited, not "nothing
    /// asked" — it pushes systemd's own infinity sentinel (`UINT64_MAX`)
    /// explicitly, because omitting the property would leave the OLD
    /// ceiling in force, the opposite of what the caller said.
    #[test]
    fn unit_properties_for_update_can_ask_for_unlimited_explicitly() {
        let props = unit_properties_for_update(&ResourceUpdate {
            memory: Some("max"),
            cpus: Some("max"),
            ..Default::default()
        })
        .unwrap();
        let by_name = |n: &str| props.iter().find(|p| p[0] == n).map(|p| p[2].clone());
        assert_eq!(by_name("MemoryMax"), Some(u64::MAX.to_string()));
        assert_eq!(by_name("CPUQuotaPerSecUSec"), Some(u64::MAX.to_string()));
    }

    #[test]
    fn unit_properties_for_update_covers_cpuset_and_weight() {
        let props = unit_properties_for_update(&ResourceUpdate {
            cpu_weight: Some("500"),
            cpuset: Some("0-1"),
            cpuset_mems: Some("0"),
            ..Default::default()
        })
        .unwrap();
        let names: Vec<&str> = props.iter().map(|p| p[0].as_str()).collect();
        assert_eq!(names, ["CPUWeight", "AllowedCPUs", "AllowedMemoryNodes"]);
    }

    #[test]
    fn unit_properties_for_update_refuses_what_update_limits_also_refuses() {
        assert!(unit_properties_for_update(&ResourceUpdate {
            cpu_weight: Some("0"),
            ..Default::default()
        })
        .is_err());
        assert!(unit_properties_for_update(&ResourceUpdate {
            cpuset: Some("not a cpu list"),
            ..Default::default()
        })
        .is_err());
    }
}

#[cfg(test)]
mod tests {
    /// `exec` without `-i`: the command reads `/dev/null`, so data waiting on
    /// the caller's stdin never reaches it. The control half is the same `cat`
    /// without the redirect, which prints what it was given.
    #[test]
    fn a_child_whose_stdin_is_pointed_at_dev_null_reads_nothing() {
        use std::io::Write;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let run = |redirect: bool| {
            let mut cmd = Command::new("cat");
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
            if redirect {
                // SAFETY: `stdin_to_devnull` only opens, dup2s and closes, all
                // async-signal-safe after fork.
                unsafe {
                    cmd.pre_exec(|| {
                        super::stdin_to_devnull();
                        Ok(())
                    });
                }
            }
            let mut child = cmd.spawn().unwrap();
            // With the redirect `cat` may have exited before this write, and
            // the pipe then has no reader (EPIPE) — which is the point.
            let _ = child.stdin.take().unwrap().write_all(b"hello");
            String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
        };
        assert_eq!(run(false), "hello", "the control: cat reads its stdin");
        assert_eq!(run(true), "", "pointed at /dev/null, it reads nothing");
    }

    /// A policy restart takes the record's mounts, not the first start's.
    #[test]
    fn a_policy_restart_starts_with_the_records_mounts() {
        let m = |s: &str| -> Mount {
            serde_json::from_value(
                serde_json::json!({"source": s, "target": "/d", "readonly": false}),
            )
            .unwrap()
        };
        let first = vec![m("/v/old")];
        let now = vec![m("/v/new")];
        assert_eq!(
            super::restart_mounts(true, &first, &now)[0].source,
            "/v/new"
        );
        assert!(
            super::restart_mounts(true, &first, &[]).is_empty(),
            "the last one removed"
        );
        assert_eq!(
            super::restart_mounts(false, &first, &now)[0].source,
            "/v/old"
        );
    }

    /// REGRESSION: a kind node's cgroup leaf isn't a flat directory — systemd
    /// (its PID 1) builds a real tree under it (`init.scope`, `system.slice`,
    /// `kubelet.slice`, deeper still once pods land). A single-level
    /// `remove_dir` silently no-ops the moment ANY of that exists — which is
    /// the normal case, not the exception — leaving the whole tree behind
    /// for the next `container start` to boot a second systemd into. This
    /// builds exactly that shape with plain directories (cgroup semantics
    /// aside, `remove_cgroup_tree` only cares about the directory tree) and
    /// asserts nothing survives.
    #[test]
    fn remove_cgroup_tree_catches_a_tree_with_several_levels() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cgroup");
        std::fs::create_dir_all(root.join("system.slice/some.service")).unwrap();
        std::fs::create_dir_all(root.join("kubelet.slice/kubelet.service")).unwrap();
        std::fs::create_dir_all(root.join("init.scope")).unwrap();
        // A real cgroupfs directory also carries virtual control files
        // (cgroup.procs, cgroup.controllers, …) alongside subdirectories,
        // but the KERNEL never counts those as blocking `rmdir` — only
        // child CGROUP directories do. Plain files on a real filesystem
        // (this test's tmpfs) are not equivalent (they DO block a plain
        // `remove_dir`), so this test models only what actually gates
        // removal: the directory tree.

        super::remove_cgroup_tree(&root.to_string_lossy());

        assert!(
            !root.exists(),
            "the whole tree must disappear, not just the top level"
        );
    }

    /// REGRESSION (H1 Sonobuoy, non-root client-go): `HOME` must come from the
    /// container-user's `/etc/passwd` entry and default to `/` for a uid with no
    /// entry — never the old hardcoded `/root`, a 0700 dir a non-root process
    /// cannot write, which made `~/.kube/config` resolution die with EACCES.
    #[test]
    fn parse_passwd_home_honours_the_entry_and_defaults_to_root_dir() {
        let passwd = "root:x:0:0:root:/root:/bin/sh\n\
                      daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin\n\
                      app:x:1000:1000:app user:/home/app:/bin/sh\n";
        // A uid present in passwd → its home field.
        assert_eq!(
            super::parse_passwd_home(passwd, 0).as_deref(),
            Some("/root")
        );
        assert_eq!(
            super::parse_passwd_home(passwd, 1000).as_deref(),
            Some("/home/app")
        );
        // The bug's exact case: a non-root uid with NO passwd entry → None, so
        // the caller falls back to "/", not "/root".
        assert_eq!(super::parse_passwd_home(passwd, 65532), None);
        // No /etc/passwd at all (empty) → None → "/".
        assert_eq!(super::parse_passwd_home("", 1000), None);
        // Malformed lines (too few fields, non-numeric uid, empty home) are
        // skipped, not fatal, and do not match.
        let broken = "garbage\nbad:x:notanum:0:::\nx:x:1000:0:::\n";
        assert_eq!(super::parse_passwd_home(broken, 1000), None);
    }

    /// `write_secret_values` is the pure half of `write_secret_files` — no
    /// `mount(2)`, so it is directly testable on a plain temp directory
    /// (the tmpfs half needs `CAP_SYS_ADMIN` and mounts the real
    /// `/run/secrets`, so it is exercised live, not here — see the doc
    /// comment on `write_secret_files`).
    #[test]
    fn write_secret_values_writes_0600_files_with_the_exact_content() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_string_lossy().to_string();
        let pairs = vec![
            ("DB_PASSWORD".to_string(), "s3nha-secreta".to_string()),
            ("API_KEY".to_string(), "k-abc123".to_string()),
        ];
        super::write_secret_values(&dir, &pairs).expect("should write both values");
        for (k, v) in &pairs {
            let p = tmp.path().join(k);
            assert_eq!(std::fs::read_to_string(&p).unwrap(), *v);
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "secret file {k} must be 0600, got {mode:o}");
        }
    }

    /// An empty key or one containing `/` is skipped, not written — the
    /// defensive check against a key that could escape `dir` via a path
    /// component.
    #[test]
    fn write_secret_values_skips_unsafe_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_string_lossy().to_string();
        let pairs = vec![
            (String::new(), "ignored".to_string()),
            ("../escape".to_string(), "ignored".to_string()),
            ("OK".to_string(), "kept".to_string()),
        ];
        super::write_secret_values(&dir, &pairs).unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("OK")).unwrap(),
            "kept"
        );
        assert!(!tmp.path().parent().unwrap().join("escape").exists());
        let mut entries: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        entries.sort();
        assert_eq!(entries, vec![std::ffi::OsString::from("OK")]);
    }

    /// REGRESSION (CaaS security audit, 2026-10-08): the bug being fixed was
    /// that every failure in this path (`create_dir_all`, the `mount`, each
    /// `write`/`set_permissions`) was `let _ = ...`'d away, so a secret value
    /// silently fell through onto whatever `/run/secrets` already was —
    /// the container's own persistent overlay — instead of aborting. This
    /// proves the surviving half of that contract: a write failure (here, a
    /// directory that does not exist, so every `std::fs::write` fails with
    /// `NotFound`) is now a hard `Err`, not a silently-partial success. The
    /// `mount_secrets_tmpfs`/`write_secret_files` wiring above it propagates
    /// this with `?`, so the same failure aborts container start (`126`)
    /// instead of leaving secrets on disk — that half needs `CAP_SYS_ADMIN`
    /// and a mount namespace to exercise live, which this unit test cannot
    /// do; it is covered by reading the `?` chain, not by a mock mount.
    #[test]
    fn write_secret_values_fails_closed_instead_of_silently_dropping_values() {
        let missing = std::env::temp_dir().join(format!(
            "delonix-secretvalues-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&missing);
        let pairs = vec![("WOULD_LEAK".to_string(), "top-secret".to_string())];
        let err = super::write_secret_values(&missing.to_string_lossy(), &pairs)
            .expect_err("a write into a nonexistent directory must fail, not partially succeed");
        assert!(err.contains("WOULD_LEAK"), "{err}");
        assert!(
            !missing.exists(),
            "must not have created anything on the way"
        );
    }

    /// A leaf that never existed (the common case — most containers are not
    /// kind nodes and never get one) must be a silent no-op, not a panic.
    #[test]
    fn remove_cgroup_tree_tolerates_a_path_that_does_not_exist() {
        let missing =
            std::env::temp_dir().join(format!("delonix-cgtree-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        super::remove_cgroup_tree(&missing.to_string_lossy()); // must not panic
    }

    /// REGRESSION: a kind node's real leaf (`<scope>/dlx-<id>`) has no fixed
    /// relationship to the REMOVER's own current cgroup — `remove_container_cgroup`'s
    /// three guessed candidates (root-mode path, current-cgroup-relative,
    /// `user_service_base`-relative) never matched a real one, measured live
    /// (5/5 clusters left their leaf behind after `stop`/`destroy`). The marker
    /// `setup_node_cgroup_ns` leaves behind is what actually finds it.
    #[test]
    fn remove_container_cgroup_uses_the_marker_when_the_guesses_would_miss() {
        let cid = format!("cgmarker-{}", std::process::id());
        let tmp = tempfile::tempdir().unwrap();
        let leaf = tmp.path().join("leaf");
        // Shape a real kind node's leftover tree: nested, non-empty — exactly
        // what a single-level `remove_dir` (the pre-`remove_cgroup_tree` bug)
        // and a wrong-path guess (this bug) both fail to clear.
        std::fs::create_dir_all(leaf.join("kubelet.slice/kubelet.service")).unwrap();

        // Simulates what `setup_node_cgroup_ns` writes — a path nothing in
        // `remove_container_cgroup`'s own three guesses could derive, by
        // construction (it lives directly under the OS temp dir, not under
        // any `/sys/fs/cgroup/...` ancestor `current_cgroup_v2()`/
        // `user_service_base()` could compute).
        std::fs::write(
            super::node_cgroup_leaf_marker(&cid),
            leaf.to_string_lossy().as_bytes(),
        )
        .unwrap();

        let c = Container::new(
            cid.clone(),
            "n".into(),
            "kindest/node:v1.34.0".into(),
            vec![],
            "max".into(),
        );
        super::remove_container_cgroup(&c);

        assert!(
            !leaf.exists(),
            "the marker's leaf must be gone — the three blind guesses alone would have left it untouched"
        );
        assert!(
            !super::node_cgroup_leaf_marker(&cid).exists(),
            "the marker itself is consumed, not left behind for the next container reusing this id"
        );
    }

    /// The derived ceilings must COMPOSE: four workloads without declared limits
    /// fill the engine's budget exactly and no more. This is the whole point of
    /// taking a quarter of the SLICE rather than a quarter of the host — with the
    /// latter, four of them would be 100% of the machine and only the aggregate
    /// ceiling would catch it.
    #[test]
    fn four_workloads_without_limits_fill_the_budget_and_not_the_host() {
        let host_mib = 32 * 1024u64;
        let reserve = 85u64; // host_reserve_pct default
        let pct = 25u64; // default_workload_pct default
        let budget = host_mib / 100 * reserve;
        let share = budget / 100 * pct;
        // Never OVER the budget — that is the property that matters. Integer
        // division loses a little at each of the two steps (here 95 MiB of
        // 27795), so four shares land just under, never above.
        assert!(
            4 * share <= budget,
            "4 x {share} = {} exceeds the budget of {budget}",
            4 * share
        );
        assert!(
            budget - 4 * share < budget / 100,
            "rounding loss above 1% of the budget"
        );
        assert!(
            4 * share < host_mib,
            "four workloads can never add up to the whole host"
        );
    }

    /// The CPU rule may only ever TIGHTEN the historical `1.0`. A quarter-share
    /// on a big host is 6.8 cores; if `default_cpus` ever returned that, this
    /// "safety feature" would have widened the default sevenfold.
    /// A build's work container gets the whole slice, never less than what an
    /// undeclared workload gets: `build_cpus` is `default_cpus` without the
    /// quarter and without the 1.0 cap.
    #[test]
    fn a_build_gets_the_slice_and_never_less_than_a_workload() {
        let build: f64 = super::build_cpus().parse().unwrap();
        let workload: f64 = super::default_cpus().parse().unwrap();
        let slice = (super::host_ncpu() * super::host_reserve_pct()) as f64 / 100.0;
        assert!((build - slice).abs() < 0.01, "{build} vs the slice {slice}");
        assert!(build >= workload, "{build} < {workload}");
    }

    /// `elastic` is the slice, whichever door it came through, and always a
    /// number the cgroup writer accepts. Nothing else opens it.
    #[test]
    fn only_the_word_elastic_lifts_the_ceiling_to_the_slice() {
        let slice = super::build_cpus();
        assert_eq!(super::resolve_cpus(Some("elastic")), slice);
        assert_eq!(super::default_cpus_from(Some("elastic")), slice);
        assert!(super::try_cpu_max_value(&slice).is_some());

        let house = super::default_cpus_from(None);
        for typo in ["Elastic", "elastic ", "max", "8", ""] {
            assert_eq!(super::default_cpus_from(Some(typo)), house, "{typo:?}");
        }
        assert_eq!(super::resolve_cpus(Some("0.5")), "0.5");
        // A misspelt request is not elastic either: it stays as written, and the
        // spawn refuses it.
        assert!(super::try_cpu_max_value(&super::resolve_cpus(Some("Elastic"))).is_none());
    }

    #[test]
    fn cpu_default_never_loosens_the_historical_value() {
        let cores: f64 = super::default_cpus_from(None)
            .parse()
            .expect("parseable cpus");
        assert!(
            cores <= super::LEGACY_DEFAULT_CPUS,
            "default_cpus() = {cores} — loosened above the historical {}",
            super::LEGACY_DEFAULT_CPUS
        );
        assert!(
            cores >= super::MIN_DEFAULT_CPUS,
            "default_cpus() = {cores} — below the floor of {}",
            super::MIN_DEFAULT_CPUS
        );
    }

    /// A memory default of `max` is the bug this work removes. On any host whose
    /// `/proc/meminfo` is readable — every host that runs the tests — the derived
    /// value must be a real number, never cgroup-v2's word for "no ceiling".
    #[test]
    fn memory_default_is_never_max_on_a_readable_host() {
        let v = super::default_memory_max();
        assert_ne!(v, "max", "fell back to the ceilingless default");
        assert!(v.ends_with('M'), "unexpected format: {v}");
        let mib: u64 = v.trim_end_matches('M').parse().expect("parseable MiB");
        assert!(mib >= 64, "below the floor of 64 MiB: {v}");
        // And it must be a real fraction of the host, not the whole thing.
        assert!(
            super::parse_mem_bytes(&v) < super::host_mem_bytes(),
            "the default ({v}) cannot be the whole host"
        );
    }

    /// `DELONIX_DEFAULT_PCT` is clamped, so a typo cannot silently disable the
    /// ceiling — the exact failure mode the derived default exists to remove.
    #[test]
    fn invalid_percentage_falls_back_to_default_and_does_not_disable_the_ceiling() {
        for bad in ["0", "101", "-5", "twenty five", ""] {
            assert_eq!(
                super::workload_pct_from(Some(bad)),
                25,
                "{bad:?} should have fallen back to the default"
            );
        }
        assert_eq!(super::workload_pct_from(None), 25);
        assert_eq!(super::workload_pct_from(Some("40")), 40);
    }

    /// Audit finding (MEDIUM): the default list of masked/readonly paths was
    /// shorter than runc's — the engine masked only `sysrq-trigger`/`kcore`
    /// (host control) and let through the ones that leak host INFORMATION.
    /// Measured live before the fix: `/proc/interrupts` with 109 lines and
    /// `/sys/firmware` with 4 entries visible from inside the container.
    #[test]
    fn the_masked_paths_defaults_cover_runcs_list() {
        // The ones that leak kernel pointers (KASLR) and timing side-channels.
        for p in [
            "/proc/timer_list",
            "/proc/sched_debug",
            "/proc/interrupts",
            "/proc/keys",
            "/sys/firmware",
            "/proc/kcore",
        ] {
            assert!(
                super::DEFAULT_MASKED_PATHS.contains(&p),
                "{p} must be masked by default (runc masks it)"
            );
        }
        // Writing to these takes effect at the host level (IRQ affinity, PCI config).
        for p in ["/proc/irq", "/proc/bus", "/proc/sys"] {
            assert!(
                super::DEFAULT_READONLY_PATHS.contains(&p),
                "{p} must be read-only by default"
            );
        }
    }

    /// e2e 2026-12-08 (`semantics-masked-vs-readonly`): `inspect` listed
    /// `/proc/sysrq-trigger` under `readonly_paths`, but every container gets
    /// it bound to `/dev/null` (`mask_proc_paths`) and `apply_readonly_paths`
    /// skips a masked path — so it was never read-only, it was masked. The
    /// default lists now say what is applied: masked, and only masked.
    #[test]
    fn sysrq_trigger_is_listed_as_what_is_applied_to_it() {
        assert!(super::DEFAULT_MASKED_PATHS.contains(&"/proc/sysrq-trigger"));
        assert!(!super::DEFAULT_READONLY_PATHS.contains(&"/proc/sysrq-trigger"));
        // No path is in both defaults: one of the two would be a lie in
        // `inspect`, since masked wins in `apply_readonly_paths`.
        for p in super::DEFAULT_MASKED_PATHS {
            assert!(
                !super::DEFAULT_READONLY_PATHS.contains(p),
                "{p} is in both default lists"
            );
        }
    }

    /// kube-proxy writes `nf_conntrack_max` at start-up; with `/proc/sys`
    /// read-only in a privileged container it crash-looped on every kubeadm
    /// node. The non-privileged container keeps both read-only mechanisms.
    #[test]
    fn privileged_keeps_proc_sys_writable_unprivileged_does_not() {
        assert!(!super::proc_sys_read_only(true));
        assert!(super::proc_sys_read_only(false));
        assert!(super::DEFAULT_READONLY_PATHS.contains(&"/proc/sys"));
    }

    /// `--host-pid` makes `/proc` a recursive bind of the host's, so the engine's
    /// read-only remounts of `/proc/*` cannot succeed in a rootless user ns and
    /// must degrade to a warning (the userns already refuses the writes). Every
    /// other path, and the whole non-`--host-pid` case, stays fail-closed —
    /// otherwise a `--readonly-path /data` left writable would pass silently.
    #[test]
    fn host_pid_tolerates_only_proc_ro_failures() {
        // --host-pid: /proc/* failures are tolerable (the shared host /proc).
        assert!(super::ro_failure_is_tolerable(true, "/proc/sys"));
        assert!(super::ro_failure_is_tolerable(true, "/proc/bus"));
        // --host-pid but NOT a /proc path: still fail-closed.
        assert!(!super::ro_failure_is_tolerable(true, "/data"));
        assert!(!super::ro_failure_is_tolerable(true, "/proc")); // the mount itself, not a subtree
                                                                 // No --host-pid: /proc is our own fresh procfs, so never tolerate.
        assert!(!super::ro_failure_is_tolerable(false, "/proc/sys"));
        assert!(!super::ro_failure_is_tolerable(false, "/data"));
    }

    #[test]
    fn locked_flags_come_from_the_most_specific_mount() {
        const MI: &str = "\
23 28 0:22 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
25 28 0:6 / /dev rw,nosuid,relatime shared:2 - devtmpfs udev rw,size=15G
28 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw,errors=remount-ro
31 28 0:24 / /run rw,nosuid,nodev,noexec,relatime shared:5 - tmpfs tmpfs rw,mode=755
44 31 0:24 /user/1000 /run/user/1000 rw,nosuid,nodev,relatime shared:9 - tmpfs tmpfs rw
";
        // The one that broke `--gpus all`: /run is noexec+relatime, and a
        // remount that drops either is EPERM for an unprivileged caller.
        let run = locked_flags_from(MI, std::path::Path::new("/run/nvidia-persistenced/socket"));
        assert!(run.contains(MsFlags::MS_NOEXEC));
        assert!(run.contains(MsFlags::MS_RELATIME));
        assert!(run.contains(MsFlags::MS_NOSUID) && run.contains(MsFlags::MS_NODEV));
        assert!(!run.contains(MsFlags::MS_RDONLY));

        // Longest prefix wins: /run/user/1000 is NOT noexec even though /run is.
        let user = locked_flags_from(MI, std::path::Path::new("/run/user/1000/bus"));
        assert!(
            !user.contains(MsFlags::MS_NOEXEC),
            "apanhou as flags de /run"
        );
        assert!(user.contains(MsFlags::MS_RELATIME));

        // A plain path on / carries only what / carries.
        let root = locked_flags_from(MI, std::path::Path::new("/usr/bin/nvidia-smi"));
        assert_eq!(root, MsFlags::MS_RELATIME);

        // No mountinfo at all is not a reason to fail a mount.
        assert_eq!(
            locked_flags_from("", std::path::Path::new("/x")),
            MsFlags::empty()
        );
    }

    /// A named volume is `<name>/_data` with the store's `meta.json` beside it,
    /// and only an EMPTY one is handed to the container's user. A bind mount of
    /// a host directory is never one — not even an empty directory called
    /// `_data` — and a read-only mount is left alone.
    #[test]
    fn only_an_empty_named_volume_is_fresh() {
        let tmp = tempfile::tempdir().unwrap();
        let named = tmp.path().join("vol/_data");
        std::fs::create_dir_all(&named).unwrap();
        std::fs::write(tmp.path().join("vol/meta.json"), b"{}").unwrap();
        let bind = tmp.path().join("proj/_data");
        std::fs::create_dir_all(&bind).unwrap();
        let pooled = tmp.path().join("pool/db/_data");
        std::fs::create_dir_all(&pooled).unwrap();
        std::fs::write(tmp.path().join("pool/db/.delonix-volume.json"), b"{}").unwrap();
        assert!(is_empty_named_volume(&pooled));
        let mount = |src: &std::path::Path, target: &str, readonly: bool| Mount {
            source: src.to_string_lossy().into_owned(),
            target: target.into(),
            readonly,
            propagation: None,
            optional: false,
        };
        let mounts = [
            mount(&named, "/var/lib/app", false),
            mount(&bind, "/app", false),
            mount(&named, "/ro", true),
        ];
        assert_eq!(
            empty_named_volumes(&mounts),
            vec!["/var/lib/app".to_string()]
        );
        // Data in it: it is somebody's, and it is not touched.
        std::fs::write(named.join("f"), b"x").unwrap();
        assert!(empty_named_volumes(&mounts).is_empty());
    }

    /// An empty volume takes the image's owner of its mount point, and the
    /// container's user only when the image names none.
    #[test]
    fn a_fresh_volume_takes_the_images_owner_first() {
        let owners = vec![delonix_compute::owners::Owner {
            path: "var/lib/app".into(),
            uid: 70,
            gid: 71,
        }];
        assert_eq!(
            fresh_volume_owner("/var/lib/app", &owners, 99, 99),
            (70, 71)
        );
        assert_eq!(fresh_volume_owner("/data", &owners, 99, 98), (99, 98));
    }

    /// The owners are handed out once per container: the second start finds the
    /// marker and applies nothing, so an ownership change the container made
    /// itself is not undone. No index (a flat rootfs) is no owners.
    #[test]
    fn image_owners_are_pending_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let rootfs = tmp.path().join("merged");
        std::fs::create_dir_all(&rootfs).unwrap();
        let rootfs = rootfs.to_string_lossy().into_owned();
        assert!(
            pending_image_owners(&rootfs).is_empty(),
            "no index, no owners"
        );
        let owners = vec![delonix_compute::owners::Owner {
            path: "var/lib/app".into(),
            uid: 99,
            gid: 99,
        }];
        std::fs::write(
            tmp.path().join(delonix_compute::owners::OWNERS_FILE),
            delonix_compute::owners::encode(&owners),
        )
        .unwrap();
        // The earlier call found no index and must not have marked it applied.
        assert_eq!(pending_image_owners(&rootfs), owners);
        assert!(pending_image_owners(&rootfs).is_empty(), "second start");
    }

    /// An image's ownership is its container's whatever uid the first process
    /// has — only the FRESH VOLUMES are a non-root user's business.
    ///
    /// The regression this pins: the owners used to be read only for a non-root
    /// `run_uid`, so a container whose image says `USER root` got an empty list
    /// and a root filesystem flattened to `0:0` while the correct answer sat on
    /// disk beside its `merged/`. It read as a `build` defect because a
    /// Dockerfile's `USER root` is what closes the gate — see
    /// [`pending_owner_work`].
    #[test]
    fn a_root_container_gets_the_images_owners_too() {
        let owners = vec![delonix_compute::owners::Owner {
            path: "etc/nginx".into(),
            uid: 101,
            gid: 0,
        }];
        let index = delonix_compute::owners::encode(&owners);
        let prepared = || {
            let tmp = tempfile::tempdir().unwrap();
            let rootfs = tmp.path().join("merged");
            std::fs::create_dir_all(&rootfs).unwrap();
            std::fs::write(
                tmp.path().join(delonix_compute::owners::OWNERS_FILE),
                &index,
            )
            .unwrap();
            (tmp, rootfs.to_string_lossy().into_owned())
        };

        // The first process is root: the image's owners still arrive.
        let (_tmp, rootfs) = prepared();
        let work = pending_owner_work(&rootfs, None, &[]);
        assert_eq!(
            work.image, owners,
            "a root container must get the image's owners"
        );
        assert!(work.on_rootfs, "without the layer the init gives them back");
        assert!(work.fresh.is_empty(), "no mounts, no fresh volumes");

        // A non-root first process gets exactly the same owners.
        let (_tmp, rootfs) = prepared();
        let work = pending_owner_work(&rootfs, Some(101), &[]);
        assert_eq!(work.image, owners, "the uid must not change the owners");
    }

    /// ADR-0125: when the lower stack carries the owners as a layer, the init
    /// gives none back on the root filesystem — each `lchown` would copy the
    /// entry up into the container's write layer again — but it still reads
    /// the index, which decides who an empty named volume belongs to.
    #[test]
    fn a_layered_stack_skips_the_pass_and_keeps_the_index() {
        let owners = vec![delonix_compute::owners::Owner {
            path: "var/lib/rabbitmq".into(),
            uid: 100,
            gid: 101,
        }];
        let tmp = tempfile::tempdir().unwrap();
        let rootfs = tmp.path().join("merged");
        std::fs::create_dir_all(&rootfs).unwrap();
        std::fs::write(
            tmp.path().join(delonix_compute::owners::OWNERS_FILE),
            delonix_compute::owners::encode(&owners),
        )
        .unwrap();
        std::fs::write(tmp.path().join(delonix_compute::owners::LAYERED_FILE), b"").unwrap();
        let work = pending_owner_work(&rootfs.to_string_lossy(), Some(100), &[]);
        assert!(!work.on_rootfs, "the layer already holds them");
        assert_eq!(work.image, owners, "the volumes still need the index");
    }

    /// Host ids as the container sees them: the invoking id is root, a subid is
    /// its offset plus one, and anything else is left alone. Pinned on the pure
    /// `_with_base` so it does not depend on the test host's `/etc/subuid`.
    #[test]
    fn host_ids_map_back_to_the_containers() {
        let b = USERNS_UID_BASE;
        assert_eq!(container_id_of_with_base(1000, 1000, b), 0);
        assert_eq!(container_id_of_with_base(b, 1000, b), 1);
        assert_eq!(container_id_of_with_base(100_999, 1000, b), 1000);
        assert_eq!(container_id_of_with_base(100_098, 1000, b), 99);
        assert_eq!(
            container_id_of_with_base(b + USERNS_RANGE - 2, 1000, b),
            65_535
        );
        // Past the range, and an unrelated host user: not ours to rename.
        assert_eq!(
            container_id_of_with_base(b + USERNS_RANGE - 1, 1000, b),
            165_535
        );
        assert_eq!(container_id_of_with_base(33, 1000, b), 33);
    }

    /// R1 regression: the mapping tracks the user's REAL subid base, not a fixed
    /// 100000. A second tenant (base 165536) must map its first subid to container
    /// uid 1 — the fixed base made `newuidmap` refuse this and no USER≠0 container
    /// could start.
    #[test]
    fn host_ids_follow_a_non_default_subid_base() {
        let b = 165_536; // the base shadow-utils gives the second account
        assert_eq!(container_id_of_with_base(1000, 1000, b), 0);
        assert_eq!(container_id_of_with_base(b, 1000, b), 1);
        assert_eq!(container_id_of_with_base(b + 98, 1000, b), 99);
        // The OLD fixed-base window (100000..) is now "not ours", left alone.
        assert_eq!(
            container_id_of_with_base(USERNS_UID_BASE, 1000, b),
            USERNS_UID_BASE
        );
    }

    /// `subid_range_for` returns the real `(start, count)` the file delegates —
    /// the START the fixed-base code used to drop on the floor.
    /// The init stays quiet about a refused `setgroups()` only when the kernel
    /// refuses it by design (the single-uid map writes `deny`); `allow`, an
    /// empty body (unreadable file) or anything else still warns.
    #[test]
    fn only_a_denied_setgroups_is_expected_to_fail() {
        assert!(setgroups_denied("deny\n"));
        assert!(setgroups_denied("deny"));
        assert!(!setgroups_denied("allow\n"));
        assert!(!setgroups_denied(""));
        assert!(!setgroups_denied("denied\n"));
    }

    #[test]
    fn subid_range_reads_start_and_count() {
        let body = "alice:100000:65536\nbob:165536:65536\n";
        assert_eq!(
            subid_range_for(body, 0, Some("bob")),
            Some((165_536, 65_536))
        );
        assert_eq!(
            subid_range_for(body, 0, Some("alice")),
            Some((100_000, 65_536))
        );
        assert_eq!(subid_range_for(body, 0, Some("carol")), None);
        // A grant is wide enough regardless of where it starts.
        assert!(subid_file_grants(body, 0, Some("bob")));
    }

    /// S3: a requested SELinux context must be a silent no-op on a host where
    /// SELinux is NOT the active LSM (AppArmor/none — Debian/Ubuntu, this host),
    /// never an error that would block a container. The FATAL path (write failure
    /// on a SELinux host) is validated on a SELinux VM (tier-D), not here.
    #[test]
    fn selinux_context_is_a_noop_off_a_selinux_host() {
        if !selinux_active() {
            assert!(apply_selinux("system_u:system_r:container_t:s0").is_ok());
        }
    }

    /// A subordinate range counts only when it is this account's and wide
    /// enough for the engine's map; a comment, a short range or another user's
    /// line grants nothing.
    #[test]
    fn a_subid_file_grants_only_this_accounts_wide_range() {
        let body = "# comment\nother:100000:65536\nwalter:165536:65536\n";
        assert!(subid_file_grants(body, 1000, Some("walter")));
        assert!(subid_file_grants("1000:100000:65536\n", 1000, None));
        assert!(!subid_file_grants(body, 1001, Some("ana")));
        assert!(!subid_file_grants(
            "walter:100000:1000\n",
            1000,
            Some("walter")
        ));
        assert!(!subid_file_grants("", 1000, Some("walter")));
    }

    #[test]
    fn mount_point_follows_the_source_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let plain_file = dir.join("f");
        std::fs::write(&plain_file, b"x").unwrap();
        let directory = dir.join("d");
        std::fs::create_dir_all(&directory).unwrap();
        let socket = dir.join("s");
        let _l = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        assert!(
            mount_point_should_be_dir(&directory),
            "a directory source wants a directory mount point"
        );
        assert!(!mount_point_should_be_dir(&plain_file));
        // The one that mattered: `is_file()` said false here and the caller
        // created a directory, so binding /run/nvidia-persistenced/socket died
        // with ENOTDIR and took the whole `--gpus all` run with it.
        assert!(
            !mount_point_should_be_dir(&socket),
            "a socket needs a file-shaped mount point"
        );
        // A source that is not there at all keeps the historical behaviour.
        assert!(mount_point_should_be_dir(&dir.join("does-not-exist")));
    }

    /// Audit finding (MEDIUM): `bind_devices` built the destination by
    /// raw concatenation and created the mountpoint with `File::create` (which TRUNCATES).
    /// A `spec.devices` from an untrusted manifest — `/dev/null:/../../x` —
    /// escaped the rootfs and truncated a real host file. This test replicates
    /// the exploit: a "host" file with content, outside the rootfs, must
    /// stay INTACT. Without the fix, it would end up with 0 bytes.
    #[test]
    fn bind_devices_rejects_destination_that_escapes_the_rootfs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let rootfs = dir.join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        // The "host file" the attacker wants to destroy (outside the rootfs).
        let victim = dir.join("host_etc_crontab");
        std::fs::write(&victim, b"* * * * * root /usr/bin/legit\n").unwrap();
        let before = std::fs::read(&victim).unwrap();

        // `/dev/null:/../host_etc_crontab` → leaves the rootfs for the file above.
        super::bind_devices(
            "",
            rootfs.to_str().unwrap(),
            &["/dev/null:/../host_etc_crontab".to_string()],
        );

        let after = std::fs::read(&victim).unwrap();
        assert_eq!(
            before, after,
            "the host file OUTSIDE the rootfs was modified/truncated — traversal via --device"
        );
        assert!(!after.is_empty(), "the host file was truncated to 0 bytes");
    }

    /// The raw memory/port device nodes are never handed to a container.
    /// They are CHAR devices, so they pass the block-device filter — in root mode
    /// (the CRI/kubelet path) any one of them is a total compromise of the host.
    #[test]
    fn bind_devices_rejects_dev_mem_kmem_and_port() {
        for d in ["/dev/mem", "/dev/kmem", "/dev/port"] {
            assert!(
                super::is_forbidden_device(d),
                "{d} had to be rejected explicitly"
            );
        }
        // A legitimate char device stays allowed (this is not a blind denylist).
        assert!(!super::is_forbidden_device("/dev/null"));
        assert!(!super::is_forbidden_device("/dev/nvidia0"));
        assert!(!super::is_forbidden_device("/dev/dri/renderD128"));
    }

    /// `--add-host` must appear in the rootfs's `/etc/hosts`, AFTER the
    /// canonical entries, and without breaking the file when the entry is
    /// malformed (an invalid `/etc/hosts` breaks resolution ENTIRELY inside the
    /// container — losing one entry is preferable to losing the file).
    #[test]
    fn write_etc_files_writes_the_add_host_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join("etc")).unwrap();
        let rootfs = dir.to_str().unwrap();

        super::write_etc_files(
            rootfs,
            "app",
            Some("10.0.0.5"),
            None,
            None,
            // They arrive already validated by `parse_add_host` (see the tests there).
            &[
                "meet.kaeso.local:10.0.0.9".to_string(),
                "erp.local:10.0.0.10".to_string(),
            ],
        );

        let hosts = std::fs::read_to_string(dir.join("etc/hosts")).unwrap();
        assert!(hosts.contains("10.0.0.9\tmeet.kaeso.local\n"));
        assert!(hosts.contains("10.0.0.10\terp.local\n"));
        assert!(hosts.starts_with("127.0.0.1\tlocalhost\n"));
        // ORDER: the user's entries come BEFORE the canonical `<ip> <hostname>`.
        // libc returns the first match, so this is the order
        // that makes the override win — as in Docker and Podman. The previous
        // version had it the other way round and the entry had no effect at all.
        let pos_extra = hosts.find("meet.kaeso.local").unwrap();
        let pos_canonical = hosts.find("10.0.0.5\tapp").unwrap();
        assert!(
            pos_extra < pos_canonical,
            "the user's override must come first"
        );
    }

    use super::*;

    /// `lchown_tree` can NEVER follow symlinks: a symlink inside the tree to
    /// a file OUTSIDE the tree (e.g. malicious OCI image `usr/x -> /etc/shadow`)
    /// cannot make us touch that external file's ownership. It is proven without
    /// root privileges: any real call to chown(2)/lchown(2) updates the
    /// ctime of the targeted inode, even passing the already-current uid/gid — if the ctime of the
    /// symlink target changes, the function followed the link (bug); if only the ctime of the
    /// link ITSELF changes, `lchown` was used correctly.
    #[test]
    fn lchown_tree_does_not_follow_symlinks() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let tree = base.join("tree");
        let outside = base.join("outside");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let victim = outside.join("victim.txt");
        std::fs::write(&victim, b"do not touch").unwrap();
        let real_file = tree.join("sub").join("file.txt");
        std::fs::write(&real_file, b"part of the tree").unwrap();
        let link = tree.join("link_to_victim");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        // ctime "before" — sleeps 1s because the ctime resolution on some FS is 1s.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let victim_ctime_before = std::fs::metadata(&victim).unwrap().ctime();
        let link_ctime_before = std::fs::symlink_metadata(&link).unwrap().ctime();
        let file_ctime_before = std::fs::metadata(&real_file).unwrap().ctime();

        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        lchown_tree(&tree, uid, gid);

        let victim_ctime_after = std::fs::metadata(&victim).unwrap().ctime();
        let link_ctime_after = std::fs::symlink_metadata(&link).unwrap().ctime();
        let file_ctime_after = std::fs::metadata(&real_file).unwrap().ctime();

        assert_eq!(
            victim_ctime_before, victim_ctime_after,
            "lchown_tree TOUCHED the symlink target outside the tree — it followed the link (regression of the chown-vs-lchown bug)"
        );
        assert!(
            link_ctime_after >= link_ctime_before,
            "the link itself should have been processed (lchown on the link itself)"
        );
        assert!(
            file_ctime_after >= file_ctime_before,
            "a real file inside the tree should still be chown'd normally"
        );
    }

    /// A symlink on the way to a mount target is followed INSIDE the rootfs,
    /// never out of it: an absolute link restarts at the rootfs, `..` stops
    /// there, and a loop is refused.
    #[test]
    fn a_bind_target_through_a_symlink_stays_inside_the_rootfs() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let rootfs = base.join("rootfs");
        std::fs::create_dir_all(rootfs.join("run")).unwrap();
        std::fs::create_dir_all(rootfs.join("var")).unwrap();
        let root = rootfs.to_string_lossy().into_owned();
        let resolve = |t: &str| safe_bind_target(&root, t);

        // What Alpine and Debian ship, both spellings.
        std::os::unix::fs::symlink("/run", rootfs.join("var/run")).unwrap();
        assert_eq!(
            resolve("/var/run/secrets/token"),
            Some(rootfs.join("run/secrets/token"))
        );
        std::os::unix::fs::symlink("../run", rootfs.join("var/run2")).unwrap();
        assert_eq!(resolve("/var/run2/x"), Some(rootfs.join("run/x")));

        // A link to a real HOST path: the result is that path under the rootfs.
        let outside = base.join("outside-victim");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, rootfs.join("etc")).unwrap();
        let got = resolve("/etc/pwned").unwrap();
        assert!(got.starts_with(&rootfs), "{got:?} left the rootfs");
        assert!(!got.starts_with(&outside));

        // The final component itself a link, and `..` trying to climb out.
        std::os::unix::fs::symlink("../../../../etc/shadow", rootfs.join("data")).unwrap();
        let got = resolve("/data").unwrap();
        assert!(got.starts_with(&rootfs), "{got:?} left the rootfs");

        // No link at all resolves to itself; a loop is refused.
        assert_eq!(resolve("/srv/inside"), Some(rootfs.join("srv/inside")));
        std::os::unix::fs::symlink("loop", rootfs.join("loop")).unwrap();
        assert_eq!(resolve("/loop/x"), None);
    }

    #[test]
    fn psi_line_parses_the_some_row() {
        const PSI: &str = "\
some avg10=20.11 avg60=28.83 avg300=18.98 total=1894000689
full avg10=8.00 avg60=9.10 avg300=6.20 total=1000
";
        let p = parse_psi_some(PSI).unwrap();
        assert_eq!(p.avg10, 20.11);
        assert_eq!(p.avg60, 28.83);
        assert_eq!(p.avg300, 18.98);

        // `/proc/pressure/cpu` has no `full` row at all — the parser must not
        // depend on it being there.
        let only_some = parse_psi_some("some avg10=0.00 avg60=0.05 avg300=0.34 total=1\n").unwrap();
        assert_eq!(only_some.avg300, 0.34);

        // A kernel without CONFIG_PSI, or a truncated read, is not a panic.
        assert!(parse_psi_some("").is_none());
        assert!(parse_psi_some("full avg10=1.0 avg60=1.0 avg300=1.0 total=1").is_none());
        assert!(parse_psi_some("some avg10=x avg60=1.0 avg300=1.0 total=1").is_none());
    }

    #[test]
    fn bottleneck_needs_a_floor_not_just_a_maximum() {
        let psi = |v: f64| {
            Some(Psi {
                avg10: v,
                avg60: v,
                avg300: v,
            })
        };
        // Idle machine: three tiny numbers, no bottleneck to name.
        assert_eq!(
            bottleneck(&[("cpu", psi(0.00)), ("memory", psi(0.69)), ("io", psi(1.40))]),
            None
        );
        // The reading this host actually gave while a build ran.
        assert_eq!(
            bottleneck(&[
                ("cpu", psi(0.00)),
                ("memory", psi(0.69)),
                ("io", psi(20.11))
            ]),
            Some("io")
        );
        // Highest wins when several cross the floor.
        assert_eq!(
            bottleneck(&[("cpu", psi(30.0)), ("memory", psi(80.0)), ("io", psi(6.0))]),
            Some("memory")
        );
        // Exactly at the floor counts; a kernel without PSI is skipped, not
        // treated as zero pressure.
        assert_eq!(bottleneck(&[("io", psi(5.0))]), Some("io"));
        assert_eq!(bottleneck(&[("io", None), ("cpu", psi(9.0))]), Some("cpu"));
        assert_eq!(bottleneck(&[("io", None)]), None);
        assert_eq!(bottleneck(&[]), None);
    }

    #[test]
    fn controller_list_and_the_flags_each_one_makes_real() {
        assert_eq!(
            parse_controller_list("cpu memory pids\n"),
            vec!["cpu", "memory", "pids"]
        );
        assert!(parse_controller_list("\n").is_empty());
        assert!(parse_controller_list("").is_empty());

        // The point of the mapping: on a host delegated `cpu memory pids`, the
        // flags belonging to `cpuset` and `io` are the ones silently ignored.
        let delegated = parse_controller_list("cpu memory pids");
        let ignored: Vec<&str> = RESOURCE_CONTROLLERS
            .iter()
            .filter(|c| !delegated.iter().any(|d| d == *c))
            .flat_map(|c| flags_of_controller(c).iter().copied())
            .collect();
        assert_eq!(
            ignored,
            vec![
                "--cpuset",
                "--io-weight",
                "--device-read-bps",
                "--device-write-bps",
                "--device-read-iops",
                "--device-write-iops"
            ]
        );

        // `pids` is delegated on every host that delegates anything and now has
        // `--pids-limit` behind it (CLI-parity review); `memory` gained
        // `--memory-reservation` alongside `--memory`.
        assert_eq!(flags_of_controller("pids"), ["--pids-limit"]);
        assert_eq!(
            flags_of_controller("memory"),
            ["--memory", "--memory-reservation", "--memory-swap"]
        );
        for c in ["cpu", "memory", "cpuset", "io", "pids"] {
            assert!(!flags_of_controller(c).is_empty(), "{c} without flags");
        }
        assert!(flags_of_controller("hugetlb").is_empty());
    }

    #[test]
    fn the_aggregate_ceiling_lands_where_the_workloads_already_are() {
        // Root: the static slice, as it always was.
        assert_eq!(
            slice_path_from(false, Some("/sys/fs/cgroup/whatever")).as_deref(),
            Some("/sys/fs/cgroup/delonix.slice")
        );
        // Rootless: the delegated base the leaves are already created under.
        // Not a new path and not a new privilege — the same directory.
        assert_eq!(
            slice_path_from(
                true,
                Some(
                    "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/x.scope"
                )
            )
            .as_deref(),
            Some("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/dlx-containers")
        );
        // An SSH session scope is a SIBLING of `user@<uid>.service`: no
        // boundary, so no ceiling. `None` and not a guessed path — writing a
        // ceiling the engine can never move a container into would be worse
        // than having none.
        assert_eq!(
            slice_path_from(
                true,
                Some("/sys/fs/cgroup/user.slice/user-1000.slice/session-3.scope")
            ),
            None
        );
        // `/proc/self/cgroup` unreadable is the same answer.
        assert_eq!(slice_path_from(true, None), None);
    }

    #[test]
    fn user_service_base_encontra_a_fronteira_de_delegacao() {
        // normal case: user session → base under the user@<uid>.service.
        assert_eq!(
            user_service_base(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/app-x.scope"
            )
            .as_deref(),
            Some("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/dlx-containers")
        );
        // the user@ itself (end of the path) also serves as an anchor.
        assert_eq!(
            user_service_base("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service")
                .as_deref(),
            Some("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/dlx-containers")
        );
        // An SSH session scope is a SIBLING of `user@<uid>.service`
        // (`/user.slice/user-<uid>.slice/session-N.scope`), so there is no
        // boundary on the path and the answer is `None` — which is what makes
        // the engine WARN instead of silently building a cgroup it can never
        // move the container into. Measured in a clean VM: the migration is
        // refused by cgroup v2's common-ancestor rule (EACCES), so returning a
        // uid-derived base here would only create an unusable directory.
        assert_eq!(
            user_service_base("/sys/fs/cgroup/user.slice/user-1000.slice/session-40.scope"),
            None,
            "an SSH session has no reachable delegation boundary"
        );

        // outside the session tree (system service) → no escape.
        assert_eq!(
            user_service_base("/sys/fs/cgroup/system.slice/foo.service"),
            None
        );
        // a segment with "user@" without the ".service" suffix does not fool the parser.
        assert_eq!(
            user_service_base("/sys/fs/cgroup/system.slice/user@fake"),
            None
        );
    }

    /// BUG FIXED (docs/COMPARACAO-DOCKER-PODMAN.md 2b): `try_delegated_base`
    /// already activated `+cpuset +io` in `subtree_control`, but never wrote
    /// `cpuset.cpus`/`cpu.weight`/`io.weight` on the leaf — the values a
    /// caller passed via `--cpuset`/`--cpu-weight`/`--io-weight` were silently
    /// dropped in the rootless-delegated path (the common one), while the
    /// non-delegated (root) path applied them correctly. `try_delegated_base`
    /// only does plain `fs::write`/`fs::create_dir_all` against whatever
    /// `base` string it's given — no real cgroupfs needed to exercise it, a
    /// plain temp directory stands in fine.
    /// The default for `-m` is `max` (parity with Docker) and STAYS that way — what
    /// made it dangerous was the absence of an aggregate ceiling underneath. With that ceiling
    /// in place, what remains is to make VISIBLE the configurations where
    /// there is still no protection at all, instead of pretending they are fine.
    /// e2e `semantics-run-126`: a program that is there but cannot be executed
    /// is 126, only a missing one is 127 — the shell's split, and Docker's.
    #[test]
    fn a_failed_exec_says_126_unless_the_program_is_missing() {
        use nix::errno::Errno;
        assert_eq!(exec_failure_code(Errno::ENOENT), 127);
        for e in [Errno::EACCES, Errno::ENOEXEC, Errno::EISDIR, Errno::EPERM] {
            assert_eq!(exec_failure_code(e), 126, "{e}");
        }
        // And what the kernel really answers for `run IMG /etc`.
        let etc = std::ffi::CString::new("/etc").unwrap();
        let err = execvp(&etc, std::slice::from_ref(&etc)).unwrap_err();
        assert_eq!(exec_failure_code(err), 126, "execvp(/etc) gave {err}");
    }

    /// The no-delegation warning repeated its seven lines on every `run`/
    /// `start`/`restart`: full the first time on a boot, one line afterwards,
    /// full again on the next boot — and full whenever the marker cannot be
    /// kept, so the advice is never lost.
    #[test]
    fn the_delegation_warning_is_full_once_per_boot_then_one_line() {
        let tmp = tempfile::tempdir().unwrap();
        let m = tmp.path().join(CGROUP_WARN_MARKER);
        assert_eq!(
            cgroup_warning_form(Some(&m), Some("boot-a\n")),
            CgroupWarning::Full
        );
        assert_eq!(
            cgroup_warning_form(Some(&m), Some("boot-a")),
            CgroupWarning::Short
        );
        assert_eq!(
            cgroup_warning_form(Some(&m), Some("boot-a")),
            CgroupWarning::Short
        );
        assert_eq!(
            cgroup_warning_form(Some(&m), Some("boot-b")),
            CgroupWarning::Full
        );
        assert_eq!(
            cgroup_warning_form(Some(&m), Some("boot-b")),
            CgroupWarning::Short
        );

        assert_eq!(
            cgroup_warning_form(None, Some("boot-a")),
            CgroupWarning::Full
        );
        assert_eq!(cgroup_warning_form(Some(&m), None), CgroupWarning::Full);
        let nowhere = tmp.path().join("no/such/dir").join(CGROUP_WARN_MARKER);
        for _ in 0..2 {
            assert_eq!(
                cgroup_warning_form(Some(&nowhere), Some("boot-a")),
                CgroupWarning::Full
            );
        }
        assert!(NO_DELEGATION_WARNING.lines().count() > 1);
        assert_eq!(NO_DELEGATION_REMINDER.lines().count(), 1);
        assert!(NO_DELEGATION_REMINDER.contains("NOT enforced"));
    }

    #[test]
    fn only_warns_when_there_is_no_ceiling_at_any_level() {
        // No own limit AND no aggregate ceiling → this is the dangerous case.
        assert!(unprotected_memory("max", Some("max")));
        assert!(
            unprotected_memory("max", None),
            "an unreadable parent is not protection"
        );
        assert!(unprotected_memory("", Some("max")));
        assert!(unprotected_memory("MAX", Some("max")), "case-insensitive");

        // OWN limit → protected, regardless of the parent.
        assert!(!unprotected_memory("512M", Some("max")));
        assert!(!unprotected_memory("512M", None));
        // No own limit but WITH an aggregate ceiling → protected (this is the effect of
        // the fix in point 2; this was the case that previously slipped by unnoticed).
        assert!(!unprotected_memory("max", Some("8589934592")));
        // Spaces/newline from the cgroupfs `read_to_string` must not fool it.
        assert!(unprotected_memory(" max \n", Some(" max \n")));
        assert!(!unprotected_memory("max", Some(" 1073741824 \n")));
    }

    /// Creates a fake cgroup base (files only — no real cgroupfs needed).
    fn fake_base() -> tempfile::TempDir {
        let base = tempfile::tempdir().unwrap();
        std::fs::write(base.path().join("cgroup.subtree_control"), "").unwrap();
        base
    }

    /// REGRESSION: `memory.max` alone does NOT limit memory pressure on a host
    /// with swap — the container starts swapping at the limit instead of being
    /// reclaimed/killed, and the ceiling the operator asked for covers only the resident
    /// memory. And with `memory.oom.group = 0` (the kernel default) the OOM kills
    /// ONE process of the cgroup, leaving a half-dead container that keeps
    /// reporting itself Running.
    ///
    /// Measured live before the fix: `memory.swap.max = max` on a leaf of
    /// a container started with `-m 256M`. Removing either of the two
    /// writes in `try_delegated_base` makes this test fail.
    #[test]
    fn limits_are_enforced_only_inside_a_leaf_of_the_container() {
        let id = "a1b2c3";
        // The three leaves the engine creates for a container.
        assert!(is_own_leaf(
            "/sys/fs/cgroup/delonix.slice/delonix-a1b2c3",
            id
        ));
        assert!(is_own_leaf(
            "/sys/fs/cgroup/delonix.slice/web/delonix-a1b2c3",
            id
        ));
        assert!(is_own_leaf(
            "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/delonix.slice/dlx-a1b2c3",
            id
        ));
        assert!(is_own_leaf(
            "/sys/fs/cgroup/kubepods.slice/delonix-a1b2c3-4242.scope",
            id
        ));
        // No delegation: the process stays in the operator's session scope,
        // whose limits are not the container's.
        assert!(!is_own_leaf(
            "/sys/fs/cgroup/user.slice/user-1000.slice/session-3.scope",
            id
        ));
        // Another container's leaf, or a prefix of this id, is not this one.
        assert!(!is_own_leaf(
            "/sys/fs/cgroup/delonix.slice/delonix-a1b2c3d4",
            id
        ));
        assert!(!is_own_leaf("/sys/fs/cgroup/delonix.slice/dlx-zzz", id));
    }

    #[test]
    fn delegated_leaf_closes_swap_and_kills_the_whole_cgroup_on_oom() {
        let tmp = fake_base();
        let base = tmp.path();
        let c = Container::new(
            "swap01".into(),
            "t".into(),
            "img".into(),
            vec!["sh".into()],
            "64M".into(),
        );
        assert!(try_delegated_base(
            base.to_str().unwrap(),
            &c,
            std::process::id() as i32,
            false,
            None
        ));
        let leaf = base.join(format!("dlx-{}", c.id));
        assert_eq!(
            std::fs::read_to_string(leaf.join("memory.swap.max")).unwrap(),
            "0",
            "without this the memory limit covers only the resident memory"
        );
        assert_eq!(
            std::fs::read_to_string(leaf.join("memory.oom.group")).unwrap(),
            "1",
            "the OOM must kill the whole container, not one process of it"
        );
    }

    /// REGRESSION: a leaf that is created and NOT used must be removed.
    ///
    /// `try_delegated_base` creates `<base>/dlx-<id>` before knowing whether the base is
    /// delegable, and every `return false` after that left the empty cgroup
    /// behind — forever. Measured live: six orphaned `dlx-*` directories
    /// under a systemd scope where delegation had failed, one for each
    /// container ever attempted there.
    #[test]
    fn non_delegable_base_leaves_no_orphan_leaf() {
        // A base with NO truly writable `cgroup.subtree_control`: the
        // leaf's `create_dir_all` succeeds, but enabling controllers
        // fails — exactly the case of a populated scope (no-internal-processes).
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        // `subtree_control` exists (passes the initial gate) but is read-only, so
        // the `+ctrl` writes all fail and `any` stays false.
        std::fs::write(base.join("cgroup.subtree_control"), "").unwrap();
        let mut perm = std::fs::metadata(base.join("cgroup.subtree_control"))
            .unwrap()
            .permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(true);
        std::fs::set_permissions(base.join("cgroup.subtree_control"), perm).unwrap();

        let c = Container::new(
            "orphan01".into(),
            "t".into(),
            "img".into(),
            vec!["sh".into()],
            "64M".into(),
        );
        let ok = try_delegated_base(
            base.to_str().unwrap(),
            &c,
            std::process::id() as i32,
            false,
            None,
        );
        let leaf = base.join(format!("dlx-{}", c.id));
        if ok {
            // Root ignores the permission bits — declare it rather than pass by
            // accident.
            assert!(
                // SAFETY: `geteuid` takes no arguments and has no preconditions.
                unsafe { libc::geteuid() } == 0,
                "delegation should have failed on a read-only base"
            );
            eprintln!("warning: running as root — orphan-leaf assertion skipped");
        } else {
            assert!(
                !leaf.exists(),
                "the leaf was orphaned after delegation failed — this is the bug"
            );
        }
    }

    /// REGRESSION (host protection): the base that Delonix creates for itself must
    /// carry an AGGREGATE ceiling. Without it, N containers — which by default carry
    /// no `-m` at all — add up without limit and one leak takes the host, which is
    /// exactly what delegation exists to prevent.
    ///
    /// Measured live before the fix: `dlx-containers`, the parent of all the
    /// rootless containers on this host, had `memory.max=max`, `pids.max=max`,
    /// `cpu.max=max`.
    #[test]
    fn the_own_base_carries_an_aggregate_ceiling_sized_to_the_host() {
        let tmp = fake_base();
        let base = tmp.path();
        let bs = base.to_str().unwrap();
        apply_aggregate_ceiling(bs);

        let mem: u64 = std::fs::read_to_string(base.join("memory.max"))
            .expect("memory.max must be written")
            .trim()
            .parse()
            .expect("memory.max must be a number, not `max`");
        assert!(mem > 0, "the aggregate ceiling cannot be zero");
        assert!(
            mem < host_mem_bytes(),
            "the ceiling ({mem}) must reserve memory for the HOST (total {})",
            host_mem_bytes()
        );

        let pids: u64 = std::fs::read_to_string(base.join("pids.max"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pids > 0 && pids != u64::MAX);

        let cpu = std::fs::read_to_string(base.join("cpu.max")).unwrap();
        assert!(
            !cpu.starts_with("max"),
            "cpu.max stayed ceilingless: {cpu:?}"
        );
        assert_eq!(
            std::fs::read_to_string(base.join("memory.swap.max"))
                .unwrap()
                .trim(),
            "0"
        );
        // THE CEILING HAD THREE OF THE FOUR DIMENSIONS, and this test was complicit:
        // it checked memory, CPU and pids and never asked about the disk. Measured
        // live on 2026-08-19, `dlx-containers` was left with an empty `io.max` while
        // the other three were applied.
        //
        // `slice_io_device()` returns `None` on machines where the store sits on
        // overlay/tmpfs (`maj == 0`), and there not writing is the correct behavior —
        // so the assertion only tightens when there is a device.
        match aggregate_io_max_value() {
            Some(expected) => {
                let written = std::fs::read_to_string(base.join("io.max"))
                    .expect("io.max must be written when there is a device");
                assert_eq!(written, expected);
                let fields: Vec<&str> = written.split_whitespace().collect();
                assert_eq!(fields.len(), 3, "shape `MAJ:MIN rbps=N wbps=N`: {written}");
                assert!(
                    fields[0].split(':').count() == 2
                        && fields[0].split(':').all(|n| n.parse::<u32>().is_ok()),
                    "the first field must be MAJ:MIN, got `{}`",
                    fields[0]
                );
                assert!(fields[1].starts_with("rbps=") && fields[2].starts_with("wbps="));
            }
            None => assert!(
                !base.join("io.max").exists(),
                "with no usable device no io.max is written at all"
            ),
        }
    }

    /// The SHAPE of the value, which is what can be fooled with no kernel around.
    /// A malformed line is rejected by cgroupfs with `EINVAL` and the write's
    /// `let _ =` swallows it — it would give back a ceiling that does not exist.
    #[test]
    fn the_aggregate_io_ceiling_value_has_the_shape_cgroupfs_accepts() {
        // `if let` and not `match`: on a machine with no usable device there is
        // nothing to check — and that is exactly why the function returns
        // `Option` instead of fabricating a value.
        if let Some(v) = aggregate_io_max_value() {
            {
                let fields: Vec<&str> = v.split_whitespace().collect();
                assert_eq!(fields.len(), 3, "`MAJ:MIN rbps=N wbps=N`, got `{v}`");
                let (maj, min) = fields[0].split_once(':').expect("MAJ:MIN");
                assert!(maj.parse::<u32>().is_ok() && min.parse::<u32>().is_ok());
                assert_ne!(
                    maj, "0",
                    "maj 0 is a virtual device and is no use as a ceiling"
                );
                for (field, prefix) in [(fields[1], "rbps="), (fields[2], "wbps=")] {
                    let n = field.strip_prefix(prefix).expect(prefix);
                    assert!(
                        n.parse::<u64>().map(|v| v > 0).unwrap_or(false),
                        "`{field}` must carry a positive number"
                    );
                }
            }
        }
    }
    /// The delegation probe must separate the TWO cases this project has already
    /// measured on real hosts: a `Delegate=yes` scope (systemd chowns the
    /// control files to the user) and an SSH `session-N.scope`,
    /// whose files stay `root:root`. Creating a child is possible in both —
    /// only the write to `cgroup.subtree_control` tells them apart.
    #[test]
    fn delegated_base_usable_requires_writable_subtree_control() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();

        // No `cgroup.subtree_control` at all: not a delegable base.
        assert!(!delegated_base_usable(base));

        // With a writable one (the delegated scope): it works.
        let sc = base.join("cgroup.subtree_control");
        std::fs::write(&sc, "").unwrap();
        assert!(delegated_base_usable(base));

        // Read-only (SSH's `session-N.scope`, owned by root): does NOT work.
        std::fs::set_permissions(&sc, std::fs::Permissions::from_mode(0o444)).unwrap();
        let readonly_rejected = !delegated_base_usable(base);
        std::fs::set_permissions(&sc, std::fs::Permissions::from_mode(0o644)).unwrap();
        tmp.close().unwrap();
        assert!(
            readonly_rejected,
            "a non-writable subtree_control must be rejected — this is the SSH case"
        );
    }

    /// An anonymous device (major 0 — btrfs, overlayfs, tmpfs) has no disk for
    /// `io.max` to name, and neither does a partition whose parent is unknown:
    /// the partition's own `MAJ:MIN` is refused by the kernel with ENODEV.
    #[test]
    fn whole_disk_device_names_a_disk_or_nothing() {
        assert_eq!(whole_disk_device(0, 51, false, || None), None);
        assert_eq!(
            whole_disk_device(0, 51, true, || Some("8:0\n".into())),
            None
        );
        assert_eq!(whole_disk_device(8, 0, false, || None), Some("8:0".into()));
        assert_eq!(
            whole_disk_device(259, 1, true, || Some("259:0\n".into())),
            Some("259:0".into())
        );
        assert_eq!(whole_disk_device(259, 1, true, || None), None);
        assert_eq!(whole_disk_device(259, 1, true, || Some(" \n".into())), None);
    }

    /// The same answer from the real `stat`: procfs is anonymous everywhere,
    /// and a path that does not exist has no device at all.
    #[test]
    fn io_device_of_answers_none_for_an_anonymous_filesystem() {
        assert_eq!(io_device_of(std::path::Path::new("/proc")), None);
        assert_eq!(
            io_device_of(std::path::Path::new("/nonexistent/delonix-io-device")),
            None
        );
    }

    /// THE regression: `--device-*` with no device used to be skipped without
    /// a word. `NoDevice` is what makes `write_io_max` warn instead; reverting to
    /// «no device → nothing to do» turns this into `NotAsked` and fails.
    #[test]
    fn io_max_line_without_a_device_is_not_nothing_to_do() {
        assert_eq!(io_max_line(Some("wbps=5242880"), None), IoMaxLine::NoDevice);
        assert_eq!(
            io_max_line(Some("wbps=5242880"), Some("259:0")),
            IoMaxLine::Line("259:0 wbps=5242880".into())
        );
        assert_eq!(io_max_line(None, None), IoMaxLine::NotAsked);
        assert_eq!(io_max_line(None, Some("259:0")), IoMaxLine::NotAsked);
    }

    /// The leaf's `io.max` names the device the CALLER resolved from the
    /// container's rootfs — not whatever disk `/var/lib/delonix` is on, which
    /// is how a store on another disk got a cap that capped nothing.
    #[test]
    fn try_delegated_base_writes_io_max_on_the_device_it_is_given() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().to_path_buf();
        std::fs::write(base.join("cgroup.subtree_control"), "").unwrap();
        let mut c = Container::new(
            "iodev01".into(),
            "t".into(),
            "img".into(),
            vec!["sh".into()],
            "64M".into(),
        );
        c.io_max = Some("wbps=5242880".into());
        let base_str = base.to_str().unwrap();
        let leaf = base.join(format!("dlx-{}", c.id));

        assert!(try_delegated_base(
            base_str,
            &c,
            std::process::id() as i32,
            false,
            Some("7:42")
        ));
        assert_eq!(
            std::fs::read_to_string(leaf.join("io.max")).unwrap(),
            "7:42 wbps=5242880"
        );

        // No device: nothing written — and `write_io_max` warns, see above.
        std::fs::remove_file(leaf.join("io.max")).unwrap();
        assert!(try_delegated_base(
            base_str,
            &c,
            std::process::id() as i32,
            false,
            None
        ));
        assert!(!leaf.join("io.max").exists());
    }

    #[test]
    fn try_delegated_base_aplica_cpu_weight_cpuset_e_io_weight_na_leaf() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        std::fs::write(base.join("cgroup.subtree_control"), "").unwrap();

        let mut c = Container::new(
            "abc123".into(),
            "t".into(),
            "img".into(),
            vec!["sh".into()],
            "64M".into(),
        );
        c.cpu_weight = Some("500".into());
        c.cpuset = Some("0-1".into());
        c.io_weight = Some("300".into());

        let base_str = base.to_str().unwrap();
        assert!(try_delegated_base(
            base_str,
            &c,
            std::process::id() as i32,
            false,
            None
        ));

        let leaf = base.join(format!("dlx-{}", c.id));
        assert_eq!(
            std::fs::read_to_string(leaf.join("cpu.weight")).unwrap(),
            "500"
        );
        assert_eq!(
            std::fs::read_to_string(leaf.join("cpuset.cpus")).unwrap(),
            "0-1"
        );
        assert_eq!(
            std::fs::read_to_string(leaf.join("io.weight")).unwrap(),
            "300"
        );
        // The pre-existing limits stay correct too — this isn't a regression on those.
        // The value is the NORMALISED byte count, not the operator's string: this
        // assertion used to read `"64M"`, which is what the kernel was being
        // handed and is exactly why `64Mi` produced a container with no ceiling.
        assert_eq!(
            std::fs::read_to_string(leaf.join("memory.max")).unwrap(),
            (64 * 1024 * 1024).to_string()
        );
    }

    #[test]
    fn mount_target_rejects_traversal() {
        // safe
        assert!(mount_target_safe("/data"));
        assert!(mount_target_safe("/var/lib/app/config"));
        // escape via `..` (would mount over the host before the pivot_root)
        assert!(!mount_target_safe("/../../etc"));
        assert!(!mount_target_safe("/data/../../etc/shadow"));
        assert!(!mount_target_safe("/a/../b"));
        // relative (resolves from the holder's cwd, not the rootfs)
        assert!(!mount_target_safe("etc/passwd"));
        assert!(!mount_target_safe(""));
    }

    /// The real `mountinfo` measured INSIDE a privileged container that asked
    /// for `-v /sys/fs/bpf:/sys/fs/bpf:rshared` before the fix: the caller's
    /// bind (`4921`, under the container root `4920`) plus the copy the
    /// recursive bind of the host's `/sys` carried along (`4928`, under the
    /// `/sys` mount `4923`). The host had exactly ONE bpffs.
    const MI_DUPLICATED: &str = "\
4920 4919 0:93 / / rw,relatime - overlay overlay rw,lowerdir=/l,upperdir=/u,workdir=/w
4921 4920 0:34 / /sys/fs/bpf rw,nosuid,nodev,noexec,relatime shared:1241 master:12 - bpf bpf rw,mode=700
4923 4920 0:25 / /sys rw,nosuid,nodev,noexec,relatime master:7 - sysfs sysfs rw
4928 4923 0:34 / /sys/fs/bpf rw,nosuid,nodev,noexec,relatime master:12 - bpf bpf rw,mode=700
4930 4923 0:31 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime - cgroup2 cgroup2 rw,nsdelegate";

    #[test]
    fn two_mounts_at_one_point_is_what_cilium_refuses() {
        // The count Cilium does before `multiple mount points detected at
        // /sys/fs/bpf`. This is the defect, in the shape it was measured.
        assert_eq!(mount_entries_at(MI_DUPLICATED, "/sys/fs/bpf"), 2);
        // Everything else was already single — the duplication is specific to
        // the point the caller named under a recursively bound `/sys`.
        assert_eq!(mount_entries_at(MI_DUPLICATED, "/sys"), 1);
        assert_eq!(mount_entries_at(MI_DUPLICATED, "/sys/fs/cgroup"), 1);
        assert_eq!(mount_entries_at(MI_DUPLICATED, "/"), 1);
        // A prefix is not a mount point, and neither is a longer path.
        assert_eq!(mount_entries_at(MI_DUPLICATED, "/sys/fs"), 0);
        assert_eq!(mount_entries_at(MI_DUPLICATED, "/sys/fs/bpf/delonix"), 0);
        // Fixed shape: the caller's bind is no longer added underneath, so the
        // point the agent checks carries exactly one entry.
        let fixed: String = MI_DUPLICATED
            .lines()
            .filter(|l| !l.starts_with("4921 "))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(mount_entries_at(&fixed, "/sys/fs/bpf"), 1);
        // A space in a mount point arrives octal-escaped.
        assert_eq!(
            mount_entries_at(
                "1 2 0:3 / /mnt/my\\040disk rw - ext4 /dev/sda rw",
                "/mnt/my disk"
            ),
            1
        );
    }

    #[test]
    fn mounts_under_sys_wait_for_the_engines_own_sys() {
        // Deferred: `/sys` itself and anything inside it.
        assert!(target_under_sys("/sys"));
        assert!(target_under_sys("/sys/"));
        assert!(target_under_sys("/sys/fs/bpf"));
        assert!(target_under_sys("/sys//fs/bpf"));
        assert!(target_under_sys("/sys/kernel/debug"));
        // NOT deferred: a sibling whose name merely starts with `sys`, a
        // deeper namesake, and the root itself. Deferring any of these would
        // move a mount nobody asked to move.
        assert!(!target_under_sys("/sysfoo"));
        assert!(!target_under_sys("/system"));
        assert!(!target_under_sys("/var/sys"));
        assert!(!target_under_sys("/var/lib/sys/fs/bpf"));
        assert!(!target_under_sys("/"));
        assert!(!target_under_sys(""));

        // The `/proc` sibling answers the same shape of question — it only
        // drives a warning, never a reordering (see the note in the source).
        assert!(target_under_proc("/proc"));
        assert!(target_under_proc("/proc/fs/nfsd"));
        assert!(target_under_proc("/proc//sys/fs/binfmt_misc"));
        assert!(!target_under_proc("/process"));
        assert!(!target_under_proc("/"));
        assert!(!target_under_proc(""));
        // The target every real workload actually uses for the host's `/proc`
        // (node-exporter, cAdvisor, Cilium) is NOT under it, which is why
        // leaving the shadowing in place costs nothing measured.
        assert!(!target_under_proc("/host/proc"));

        // The split `setup_rootfs` makes, over the Cilium agent's own mount
        // list: only the two `/sys` host paths move to the late pass; the
        // kernel modules, the xtables lock and the CNI directories keep going
        // in before `pivot_root`, exactly as they did.
        let m = |source: &str, target: &str| Mount {
            source: source.into(),
            target: target.into(),
            readonly: false,
            propagation: Some("rshared".into()),
            optional: false,
        };
        let mounts = [
            m("/sys/fs/bpf", "/sys/fs/bpf"),
            m("/lib/modules", "/lib/modules"),
            m("/run/xtables.lock", "/run/xtables.lock"),
            m("/sys/fs/cgroup", "/run/cilium/cgroupv2"),
            m("/sys/kernel/debug", "/sys/kernel/debug"),
            m("/etc/cni/net.d", "/host/etc/cni/net.d"),
        ];
        let (deferred, early): (Vec<&Mount>, Vec<&Mount>) =
            mounts.iter().partition(|m| target_under_sys(&m.target));
        assert_eq!(
            deferred
                .iter()
                .map(|m| m.target.as_str())
                .collect::<Vec<_>>(),
            ["/sys/fs/bpf", "/sys/kernel/debug"]
        );
        // A `/sys` SOURCE is not a `/sys` target: `/run/cilium/cgroupv2` is an
        // ordinary mount point and nothing of the engine's lands on it.
        assert_eq!(
            early.iter().map(|m| m.target.as_str()).collect::<Vec<_>>(),
            [
                "/lib/modules",
                "/run/xtables.lock",
                "/run/cilium/cgroupv2",
                "/host/etc/cni/net.d"
            ]
        );
    }

    /// The real `mountinfo` measured inside the probe container AFTER
    /// `container update --volume-add /sys/fs/bpf:/sys/fs/bpf` and
    /// `--volume-add /sys/fs/cgroup:/sys/fs/cgroup`, before `mount_live`
    /// learned to check: `5052`/`5036` are the engine's own (children of the
    /// `/sys` mount `5033`), `5068`/`5070` the hot-plugs stacked on top of
    /// them. Note that `5070` arrives WITHOUT the `nsdelegate` the engine set.
    const MI_HOTPLUG_STACKED: &str = "\
5031 4885 0:93 / / rw,relatime - overlay none rw,lowerdir=/l,upperdir=/u,workdir=/w
5033 5031 0:25 / /sys rw,nosuid,nodev,noexec,relatime master:7 - sysfs sysfs rw
5036 5033 0:31 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime - cgroup2 cgroup2 rw,nsdelegate,memory_recursiveprot
5052 5033 0:34 / /sys/fs/bpf rw,nosuid,nodev,noexec,relatime master:12 - bpf bpf rw,mode=700
5068 5052 0:34 / /sys/fs/bpf rw,nosuid,nodev,relatime - bpf bpf rw,mode=700
5070 5036 0:31 / /sys/fs/cgroup rw,nosuid,nodev,relatime - cgroup2 cgroup2 rw";

    #[test]
    fn a_hot_plug_onto_an_engine_mount_is_the_same_duplication() {
        // The defect, in the shape `container update --volume-add` produced it:
        // the count Cilium refuses to start on, built AFTER the container was
        // already running — which is why ordering `setup_rootfs` alone did not
        // close it.
        assert_eq!(mount_entries_at(MI_HOTPLUG_STACKED, "/sys/fs/bpf"), 2);
        assert_eq!(mount_entries_at(MI_HOTPLUG_STACKED, "/sys/fs/cgroup"), 2);
        // `/sys` itself was never the point the caller named, and stays single.
        assert_eq!(mount_entries_at(MI_HOTPLUG_STACKED, "/sys"), 1);
        // Fixed shape: nothing is stacked, so each point keeps the ENGINE's
        // mount — the one that still carries `nsdelegate`.
        let fixed: String = MI_HOTPLUG_STACKED
            .lines()
            .filter(|l| !l.starts_with("5068 ") && !l.starts_with("5070 "))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(mount_entries_at(&fixed, "/sys/fs/bpf"), 1);
        assert_eq!(mount_entries_at(&fixed, "/sys/fs/cgroup"), 1);
        assert!(
            fixed
                .lines()
                .any(|l| l.starts_with("5036 ") && l.contains("nsdelegate")),
            "the surviving cgroup2 must be the engine's, with its delegation"
        );
    }

    #[test]
    fn a_containers_mount_table_is_readable_by_pid() {
        // `mount_live` rests on this: the container's mount table has to be
        // read from the HOST, by pid, because a process that enters the
        // container's mnt ns without its pid ns cannot resolve `/proc/self`
        // there. Measured against this very process, which always has exactly
        // one mount at `/`.
        let me = std::process::id() as i32;
        assert_eq!(mount_entries_at_pid(me, "/"), 1);
        // A path nothing can be mounted at, and a pid that cannot exist: both
        // answer 0 rather than panicking, which is what makes the check in
        // `mount_live` safe to run before the fork.
        assert_eq!(mount_entries_at_pid(me, "/nonexistent-delonix-probe"), 0);
        assert_eq!(mount_entries_at_pid(-1, "/"), 0);
    }

    #[test]
    fn same_object_identifies_one_inode_across_namespaces() {
        use std::os::unix::fs::MetadataExt;
        // The identity test `mount_live` uses, where the two stats are taken by
        // different processes in different mount namespaces.
        let dir = std::env::temp_dir();
        let md = std::fs::metadata(&dir).expect("temp dir");
        let id = (md.dev(), md.ino());
        assert!(same_object_as(dir.to_str().unwrap(), id));
        // A different inode on the same device is NOT the same object — this is
        // the case that must keep stacking (a caller's own source at a path the
        // engine mounts), so a false positive here would silently drop it.
        let other = std::fs::metadata("/").expect("root");
        assert!(!same_object_as(
            dir.to_str().unwrap(),
            (other.dev(), other.ino())
        ));
        // A path that does not resolve is never "the same object".
        assert!(!same_object_as("/nonexistent-delonix-probe", id));
    }

    #[test]
    fn confinement_ok_is_fail_closed() {
        let keep = (1u64 << 1) | (1u64 << 3); // only caps 1 and 3 on the allowlist
                                              // good state: no_new_privs, seccomp filter mode, caps ⊆ keep,
                                              // inheritable and ambient both empty
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(keep),
            Some(keep),
            Some(0),
            Some(0),
            true,
            keep,
            true
        )
        .is_ok());
        // NO_NEW_PRIVS inactive → aborts
        assert!(confinement_ok(
            Some(0),
            Some(2),
            Some(keep),
            Some(keep),
            Some(0),
            Some(0),
            true,
            keep,
            true
        )
        .is_err());
        // seccomp expected but not in filter mode (failed to apply) → aborts
        assert!(confinement_ok(
            Some(1),
            Some(0),
            Some(keep),
            Some(keep),
            Some(0),
            Some(0),
            true,
            keep,
            true
        )
        .is_err());
        // cap outside the allowlist persists in the bounding set (capset/capbset failed) → aborts
        let leaked = keep | (1u64 << 21); // + CAP_SYS_ADMIN
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(leaked),
            Some(keep),
            Some(0),
            Some(0),
            true,
            keep,
            true
        )
        .is_err());
        // …or in the effective
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(keep),
            Some(leaked),
            Some(0),
            Some(0),
            true,
            keep,
            true
        )
        .is_err());
        // a cap surviving in the inheritable set (capset failed to zero it) → aborts,
        // even one ON the bounding/effective allowlist: it must not cross the execve.
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(keep),
            Some(keep),
            Some(keep),
            Some(0),
            true,
            keep,
            true
        )
        .is_err());
        // …or raised in the ambient set
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(keep),
            Some(keep),
            Some(0),
            Some(1u64 << 1),
            true,
            keep,
            true
        )
        .is_err());
        // unconfined (--security-opt seccomp=unconfined): mode 0 is accepted
        assert!(confinement_ok(
            Some(1),
            Some(0),
            Some(keep),
            Some(keep),
            Some(0),
            Some(0),
            false,
            keep,
            true
        )
        .is_ok());
        // cap fields absent = unverifiable = aborts (fail-closed)
        assert!(confinement_ok(
            Some(1),
            Some(2),
            None,
            Some(keep),
            Some(0),
            Some(0),
            true,
            keep,
            true
        )
        .is_err());
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(keep),
            None,
            Some(0),
            Some(0),
            true,
            keep,
            true
        )
        .is_err());
        // CapInh / CapAmb absent are equally unverifiable → abort.
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(keep),
            Some(keep),
            None,
            Some(0),
            true,
            keep,
            true
        )
        .is_err());
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(keep),
            Some(keep),
            Some(0),
            None,
            true,
            keep,
            true
        )
        .is_err());
        // privileged (keep = all caps): nothing ends up "outside" → ok, BUT
        // inheritable/ambient still have to be empty (they always are after the drop).
        let allcaps = u64::MAX;
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(allcaps),
            Some(allcaps),
            Some(0),
            Some(0),
            true,
            allcaps,
            true
        )
        .is_ok());
    }

    /// A fail-closed check has to verify the policy that was ASKED FOR.
    ///
    /// This demanded NO_NEW_PRIVS unconditionally, which was right only while
    /// the engine always set it. The moment a caller could turn it off (the
    /// CRI's `no_new_privs: false`, which the kubelet owns), every such
    /// container aborted with 126 — and the symptom was four unrelated seccomp
    /// specs failing, not anything naming NO_NEW_PRIVS.
    #[test]
    fn confinement_ok_only_requires_no_new_privs_when_requested() {
        let keep = (1u64 << 1) | (1u64 << 3);
        // Requested and absent → abort.
        assert!(confinement_ok(
            Some(0),
            Some(2),
            Some(keep),
            Some(keep),
            Some(0),
            Some(0),
            true,
            keep,
            true
        )
        .is_err());
        // NOT requested and absent → this is the policy, not a failure.
        assert!(confinement_ok(
            Some(0),
            Some(2),
            Some(keep),
            Some(keep),
            Some(0),
            Some(0),
            true,
            keep,
            false
        )
        .is_ok());
        // Not requested but active anyway → also not a problem (stricter
        // than requested is never a reason to refuse).
        assert!(confinement_ok(
            Some(1),
            Some(2),
            Some(keep),
            Some(keep),
            Some(0),
            Some(0),
            true,
            keep,
            false
        )
        .is_ok());
        // And the rest of the fail-closed still holds with nnp off: a cap
        // outside the allowlist aborts all the same.
        let leaked = keep | (1u64 << 21);
        assert!(confinement_ok(
            Some(0),
            Some(2),
            Some(leaked),
            Some(keep),
            Some(0),
            Some(0),
            true,
            keep,
            false
        )
        .is_err());
    }

    /// `recv_fd` must reject a control message that carries no usable
    /// SCM_RIGHTS payload rather than hand back a bogus descriptor. We drive it
    /// over a real `socketpair`, sending (a) a plain message with no control
    /// data and (b) an SCM_RIGHTS header with a short `cmsg_len` (zero fds).
    /// Both must come back as `None`.
    #[test]
    fn recv_fd_rejects_missing_and_truncated_scm_rights() {
        // SAFETY: a standard socketpair + sendmsg exercise. Every pointer handed
        // to `sendmsg` points at a local that outlives the call; `cmsgbuf` is
        // `cmsghdr`-aligned (DA-1) and larger than `CMSG_SPACE(0)`.
        unsafe {
            let mut sv = [0i32; 2];
            assert_eq!(
                libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()),
                0,
                "socketpair"
            );
            let (tx, rx) = (sv[0], sv[1]);

            // (a) A message with a payload byte but NO control data: `CMSG_FIRSTHDR`
            // is null, so `recv_fd` must refuse.
            let mut dummy: u8 = 7;
            let mut iov = libc::iovec {
                iov_base: (&mut dummy as *mut u8).cast::<libc::c_void>(),
                iov_len: 1,
            };
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            assert!(libc::sendmsg(tx, &msg, 0) >= 0, "sendmsg no-control");
            assert_eq!(recv_fd(rx), None, "no control data must be rejected");

            // (b) An SCM_RIGHTS header carrying zero fds (cmsg_len = CMSG_LEN(0)).
            // The level/type are right, but the length is below one fd, so the
            // new check must reject it instead of reading uninitialised bytes.
            let mut dummy2: u8 = 9;
            let mut iov2 = libc::iovec {
                iov_base: (&mut dummy2 as *mut u8).cast::<libc::c_void>(),
                iov_len: 1,
            };
            let mut cmsgbuf = CmsgBuf { bytes: [0u8; 64] };
            let mut msg2: libc::msghdr = std::mem::zeroed();
            msg2.msg_iov = &mut iov2;
            msg2.msg_iovlen = 1;
            msg2.msg_control = cmsgbuf.bytes.as_mut_ptr().cast::<libc::c_void>();
            msg2.msg_controllen = libc::CMSG_SPACE(0) as _;
            let cmsg = libc::CMSG_FIRSTHDR(&msg2);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(0) as _;
            assert!(libc::sendmsg(tx, &msg2, 0) >= 0, "sendmsg zero-fd");
            assert_eq!(recv_fd(rx), None, "short cmsg_len must be rejected");

            libc::close(tx);
            libc::close(rx);
        }
    }

    #[test]
    fn cpu_max_translates_cores_to_quota() {
        assert_eq!(cpu_max_value("0.5"), "50000 100000");
        assert_eq!(cpu_max_value("1.0"), "100000 100000");
        assert_eq!(cpu_max_value("2"), "200000 100000");
        // absurd values have a floor (0.01 of a core)
        assert_eq!(cpu_max_value("0"), "1000 100000");
    }

    #[test]
    fn dangerous_caps_are_not_kept() {
        // SYS_ADMIN(21), SYS_MODULE(16), SYS_BOOT(22), MKNOD(27), SYS_RAWIO(17),
        // SYS_PTRACE(19), BPF(39) can NOT be on the allowlist.
        for dangerous in [21u8, 16, 22, 27, 17, 19, 39] {
            assert!(
                !crate::capabilities::KEPT_CAPS.contains(&dangerous),
                "cap {dangerous} should not be kept"
            );
        }
    }

    #[test]
    fn bpf_insn_encoding() {
        // EXIT (code 0x95, without regs/off/imm).
        assert_eq!(bpf_insn(0x95, 0, 0, 0, 0), 0x95);
        // MOV r0 = 1 (imm in the high 32 bits).
        assert_eq!(bpf_insn(0xb7, 0, 0, 0, 1), 0xb7 | (1u64 << 32));
        // LDX r2 = *(u32*)(r1+0): dst=2 (bits 8-11), src=1 (bits 12-15).
        assert_eq!(bpf_insn(0x61, 2, 1, 0, 0), 0x61 | (2 << 8) | (1 << 12));
    }

    /// `fchmodat2` is what libc calls for `fchmodat(…, AT_SYMLINK_NOFOLLOW)`;
    /// denied, GNU tar cannot set a directory's mode. The literal must be the
    /// number the kernel uses, checked against `libc` where it names it.
    #[test]
    fn seccomp_allowlist_includes_fchmodat2() {
        assert!(allowed_syscalls().contains(&SYS_FCHMODAT2));
        #[cfg(target_arch = "x86_64")]
        assert_eq!(SYS_FCHMODAT2, libc::SYS_fchmodat2);
    }

    /// A syscall that BOTH supported architectures have must be allowed on
    /// both of them.
    ///
    /// `sendfile` and `fadvise64` were in the `x86_64`-only extension of the
    /// allowlist, and on aarch64 that means simply ABSENT — which is denied,
    /// with this engine's default action of EPERM. The function's own comment
    /// already said the first vec is the portable one and the extension is for
    /// "legacy syscalls that only exist on x86_64"; these two were in the
    /// wrong half.
    ///
    /// Measured on an Apple Silicon host on 2026-11-30, nginx in a container:
    /// the client got HTTP 200 with a correct `Content-Length` and ZERO bytes
    /// of body, while nginx logged
    /// `sendfile() failed (1: Operation not permitted)`. The same image with
    /// `--security-opt seccomp=unconfined` served its 896 bytes, which is what
    /// identified seccomp as the cause rather than the network. Every static
    /// file server takes that path, so it broke silently on every arm64 host.
    ///
    /// This test FAILS on aarch64 before the fix and passes on both arches
    /// after it. It cannot be judged on x86_64, where it passed all along, so
    /// the job that proves it is CI's `ubuntu-24.04-arm`.
    #[test]
    fn a_syscall_both_arches_have_is_allowed_on_both_arches() {
        let allowed = allowed_syscalls();
        for (name, nr) in [
            ("sendfile", libc::SYS_sendfile),
            ("fadvise64", libc::SYS_fadvise64),
        ] {
            assert!(
                allowed.contains(&nr),
                "{name} ({nr}) exists on this target and must be allowed: without \
                 it a static file server answers 200 with an empty body"
            );
        }
    }

    #[test]
    fn seccomp_allowlist_excludes_dangerous_and_includes_common() {
        let allowed = allowed_syscalls();
        // dangerous: OUTSIDE the allowlist (= denied by default).
        for nr in [
            libc::SYS_mount,
            libc::SYS_reboot,
            libc::SYS_init_module,
            libc::SYS_bpf,
            libc::SYS_ptrace,
            libc::SYS_kexec_load,
            libc::SYS_setns,
            libc::SYS_unshare,
            libc::SYS_keyctl,
        ] {
            assert!(
                !allowed.contains(&nr),
                "dangerous syscall {nr} should NOT be on the allowlist"
            );
        }
        // common/essential: INSIDE the allowlist.
        for nr in [
            libc::SYS_read,
            libc::SYS_write,
            libc::SYS_openat,
            libc::SYS_mmap,
            libc::SYS_futex,
            libc::SYS_execve,
            libc::SYS_exit_group,
        ] {
            assert!(
                allowed.contains(&nr),
                "essential syscall {nr} SHOULD be on the allowlist"
            );
        }
    }

    /// `seccomp(2)` has to be allowed, and it is NOT a hole.
    ///
    /// It grants no privilege: `SECCOMP_SET_MODE_FILTER` needs either
    /// `CAP_SYS_ADMIN` or `no_new_privs`, and we set `no_new_privs` before
    /// installing our own filter — so a container can only restrict itself
    /// FURTHER. The kernel ANDs stacked filters and takes the most restrictive
    /// answer; a loaded filter can never be relaxed.
    ///
    /// Leaving it out broke every payload that sandboxes itself. Measured live on
    /// 2026-08-17: the Elasticsearch 8.14 embedded in SonarQube treats the failed
    /// install as a fatal bootstrap check and exits 78 — the container never
    /// started. The same image reached `Process[es] is up` with the filter off.
    #[test]
    fn seccomp_allowlist_permits_seccomp_itself() {
        let allowed = allowed_syscalls();
        assert!(
            allowed.contains(&libc::SYS_seccomp),
            "without `seccomp` on the allowlist, no payload can self-sandbox \
             (Elasticsearch, Chrome, systemd-nspawn) — and it fails fatally"
        );
        // `prctl` goes with it: it is through `prctl` that the payload sets `no_new_privs`, which is
        // the condition for `seccomp` without CAP_SYS_ADMIN.
        assert!(allowed.contains(&libc::SYS_prctl));
        // And the escape hatches stay OUT — allowing `seccomp` must not
        // drag anything along with it.
        for nr in [libc::SYS_setns, libc::SYS_unshare, libc::SYS_bpf] {
            assert!(!allowed.contains(&nr));
        }
    }

    /// The old version of this test asserted that garbage parsed to `u64::MAX`
    /// "refused at admission" — and `admission_check` had no caller on the
    /// container path, so nothing refused anything. A test can fix the bug in
    /// place as surely as the code does.
    #[test]
    fn a_size_is_read_or_refused_never_guessed() {
        // The kernel's own spellings.
        assert_eq!(try_mem_bytes("64M"), Some(64 * 1024 * 1024));
        assert_eq!(try_mem_bytes("64m"), Some(64 * 1024 * 1024));
        assert_eq!(try_mem_bytes("1G"), Some(1024 * 1024 * 1024));
        assert_eq!(try_mem_bytes("512K"), Some(512 * 1024));
        assert_eq!(try_mem_bytes("512"), Some(512));
        // The Kubernetes spellings, which a `kind: Pod` manifest invites and the
        // kernel's parser REFUSES. Same 1024-based value as the forms above —
        // that is why accepting them is a fix and not a new grammar.
        assert_eq!(try_mem_bytes("64Mi"), Some(64 * 1024 * 1024));
        assert_eq!(try_mem_bytes("64mi"), Some(64 * 1024 * 1024));
        assert_eq!(try_mem_bytes("1Gi"), Some(1024 * 1024 * 1024));
        assert_eq!(try_mem_bytes("8Ki"), Some(8 * 1024));
        assert_eq!(try_mem_bytes("1Ti"), Some(1024u64 * 1024 * 1024 * 1024));
        // `mi` ends in `i` AND contains `m`: stripping the single-character
        // suffixes first would leave `64m` and silently divide by 1024.
        assert_ne!(try_mem_bytes("64Mi"), try_mem_bytes("64Ki"));
        // Refused, every one — this is the half that was missing.
        for bad in ["abc", "64MB", "", "  ", "-1", "64 M", "M", "64Q", "0x40"] {
            assert_eq!(try_mem_bytes(bad), None, "{bad} should be refused");
        }
        // Overflow REFUSES instead of saturating: `u64::MAX` written into
        // `memory.max` is indistinguishable from no ceiling at all.
        assert_eq!(try_mem_bytes("99999999999T"), None);
    }

    #[test]
    fn the_cgroup_value_is_always_decimal_or_max() {
        // Normalising is what takes the kernel's parser out of the question.
        assert_eq!(mem_limit_write_value("64M").as_deref(), Some("67108864"));
        assert_eq!(mem_limit_write_value("64Mi").as_deref(), Some("67108864"));
        assert_eq!(
            mem_limit_write_value("67108864").as_deref(),
            Some("67108864")
        );
        // `max` is what `default_memory_max()` returns when the host total is
        // unreadable, and the kernel takes it verbatim.
        assert_eq!(mem_limit_write_value("max").as_deref(), Some("max"));
        assert_eq!(mem_limit_write_value("MAX").as_deref(), Some("max"));
        assert_eq!(mem_limit_write_value("abc"), None);
        // Whatever `default_memory_max()` produces must survive its own round trip.
        assert!(mem_limit_write_value(&default_memory_max()).is_some());
    }

    #[test]
    fn cpus_is_a_core_count_or_it_is_refused() {
        assert_eq!(try_cpu_max_value("0.5").as_deref(), Some("50000 100000"));
        assert_eq!(try_cpu_max_value("2").as_deref(), Some("200000 100000"));
        assert_eq!(try_cpu_max_value("1").as_deref(), Some("100000 100000"));
        // `500m` is the Kubernetes millicore spelling. It used to land on a
        // fallback of 1.0 — DOUBLE the request, with rc=0 and no warning.
        assert_eq!(try_cpu_max_value("500m"), None);
        // Surrounding whitespace IS trimmed, here and in `try_mem_bytes` — that
        // is a boundary, not a guess. What neither accepts is whitespace INSIDE
        // the value (`64 M`, and see the sibling test).
        assert_eq!(try_cpu_max_value(" 0.5 ").as_deref(), Some("50000 100000"));
        for bad in ["abc", "", "-1", "nan", "inf", "1,5", "0.5x"] {
            assert_eq!(try_cpu_max_value(bad), None, "{bad} should be refused");
        }
        // `0` is NOT refused, and that is deliberate: it keeps the 0.01-core floor
        // it always had. See the note in `try_cpu_max_value` — the record uses
        // `cpus: "0"` to mean NO limit and this turns it into the tightest one,
        // which is a real defect and a separate decision from this fix.
        assert_eq!(try_cpu_max_value("0").as_deref(), Some("1000 100000"));
    }

    #[test]
    fn sysctl_allowlist_only_accepts_namespaced() {
        // namespaced (safe) → permitted, WITH an own netns and IPC ns.
        for k in [
            "net.ipv4.ip_forward",
            "kernel.shmmax",
            "kernel.sem",
            "fs.mqueue.msg_max",
        ] {
            assert!(sysctl_namespaced(k, true, true), "{k} should be permitted");
        }
        // global to the host / traversal → refused, regardless of namespaces.
        for k in [
            "kernel.hostname",
            "vm.swappiness",
            "kernel.core_pattern",
            "net/../kernel.x",
        ] {
            assert!(
                !sysctl_namespaced(k, true, true),
                "{k} should NOT be permitted"
            );
        }
    }

    #[test]
    fn an_option_the_container_would_run_without_is_refused() {
        let one = |s: &str| vec![s.to_string()];
        assert!(super::check_devices(&one("/dev/nosuch")).is_err());
        assert!(super::check_devices(&one("/dev/mem")).is_err());
        assert!(super::check_devices(&one("/dev/null:/dev/x")).is_ok());
        assert!(super::check_devices(&one("nvidia.com/gpu=all")).is_ok());

        assert!(super::check_sysctls(&one("kernel.hostname=x"), false, false).is_err());
        assert!(super::check_sysctls(&one("net.core.somaxconn"), false, false).is_err());
        assert!(super::check_sysctls(&one("net.core.somaxconn=9"), true, false).is_err());
        assert!(super::check_sysctls(&one("kernel.sem=1 2 3 4"), false, true).is_err());
        assert!(super::check_sysctls(&one("net.core.somaxconn=9"), false, false).is_ok());

        assert!(super::check_memory_swap(Some("64m"), Some("10m")).is_err());
        assert!(super::check_memory_swap(None, Some("lots")).is_err());
        for ok in ["64m", "1g", "-1", "0", "max"] {
            assert!(
                super::check_memory_swap(Some("64m"), Some(ok)).is_ok(),
                "{ok}"
            );
        }

        assert!(super::check_cpus(Some("100"), 4).is_err());
        for ok in [Some("4"), Some("0.5"), Some("elastic"), None] {
            assert!(super::check_cpus(ok, 4).is_ok(), "{ok:?}");
        }
    }

    #[test]
    fn sysctl_net_star_refused_without_own_netns() {
        // BUG regression guard: `--net host` (or rootless custom-network,
        // which shares the ingress holder's netns) used to let `net.*`
        // sysctls through unconditionally — writing a GLOBAL knob of
        // whatever netns is actually shared, not a per-container one.
        // (own IPC ns throughout — this test is about the net gate.)
        assert!(!sysctl_namespaced("net.ipv4.ip_forward", false, true));
        assert!(!sysctl_namespaced(
            "net.ipv6.conf.all.forwarding",
            false,
            true
        ));
        assert!(sysctl_namespaced("net.ipv4.ip_forward", true, true));
    }

    #[test]
    fn sysctl_ipc_refused_without_own_ipcns() {
        // BUG regression guard (ALTO #1), sibling of the `net.*` case:
        // `--host-ipc` (CRI `ipc: NODE`), or a pod member joining the infra's
        // IPC ns, shares the host's IPC namespace — so the IPC sysctls
        // (`kernel.sem`/`shm*`/`msg*`, `fs.mqueue.*`) used to write a
        // HOST-WIDE knob, a DoS surface. Refused unless the container owns
        // its own IPC namespace.
        for k in [
            "kernel.shmall",
            "kernel.shmmax",
            "kernel.sem",
            "kernel.msgmax",
            "fs.mqueue.msg_max",
        ] {
            assert!(
                !sysctl_namespaced(k, true, false),
                "{k} should NOT be permitted without an own IPC ns"
            );
            assert!(
                sysctl_namespaced(k, true, true),
                "{k} should be permitted with an own IPC ns"
            );
        }
        // The net gate and the IPC gate are independent: an own netns does not
        // license IPC sysctls, nor an own IPC ns the `net.*` ones.
        assert!(!sysctl_namespaced("net.ipv4.ip_forward", false, true));
        assert!(!sysctl_namespaced("kernel.shmall", false, false));
    }

    /// `euid 0` is not proof of real root, and this is the parse that decides.
    #[test]
    fn initial_uid_map_recognizes_only_the_initial_namespace() {
        use delonix_node as super_;
        // The initial namespace: identity map over the whole range.
        assert!(super_::initial_uid_map(
            "         0          0 4294967295\n"
        ));
        // A nested userns with `--map-root-user`: only one uid mapped.
        assert!(!super_::initial_uid_map(
            "         0       1000          1\n"
        ));
        // A userns with a subuid range: several lines.
        assert!(!super_::initial_uid_map(
            "         0       1000          1\n         1     100000      65536\n"
        ));
        // Identity but with a limited range — NOT the initial one.
        assert!(!super_::initial_uid_map(
            "         0          0      65536\n"
        ));
        // Unreadable/empty: keep the historical answer, so that an unexpected
        // environment does not silently switch the execution mode.
        assert!(super_::initial_uid_map(""));
    }

    #[test]
    fn a_bind_source_that_disappeared_is_named() {
        // Reproduces the case that showed up on a real host: a container with several
        // bind mounts stopped starting and the engine said only
        // `failed to prepare the rootfs: ENOENT` — for a condition it
        // knows. The logic is the same as the `setup_rootfs` preflight.
        let present = std::env::temp_dir();
        let absent = present.join(format!("dlx-does-not-exist-{}", std::process::id()));
        assert!(!absent.exists(), "the test's premise");

        let mounts = [
            Mount {
                source: present.to_string_lossy().into_owned(),
                target: "/a".into(),
                readonly: false,
                propagation: None,
                optional: false,
            },
            Mount {
                source: absent.to_string_lossy().into_owned(),
                target: "/b".into(),
                readonly: true,
                propagation: None,
                optional: false,
            },
            // An INJECTED mount whose source is gone must not refuse the
            // container: a CDI spec names host paths (the persistenced socket,
            // firmware blobs) that come and go with a daemon.
            Mount {
                source: absent.to_string_lossy().into_owned(),
                target: "/d".into(),
                readonly: true,
                propagation: None,
                optional: true,
            },
        ];
        let missing: Vec<&str> = mounts
            .iter()
            .filter(|m| {
                !m.optional && !m.source.is_empty() && !std::path::Path::new(&m.source).exists()
            })
            .map(|m| m.source.as_str())
            .collect();
        assert_eq!(missing.len(), 1, "only the NON-optional absent one counts");
        assert!(missing[0].contains("dlx-does-not-exist"));

        // An EMPTY source is not a missing path — there are synthesized mounts
        // with no source, and treating them as absent would refuse valid containers.
        let empty = [Mount {
            source: String::new(),
            target: "/c".into(),
            readonly: false,
            propagation: None,
            optional: false,
        }];
        assert!(empty
            .iter()
            .find(|m| !m.source.is_empty() && !std::path::Path::new(&m.source).exists())
            .is_none());
    }

    /// The three exits of the wait that makes `run -d` mean "the container is
    /// up". A unit test of this function does NOT prove it is wired into
    /// `spawn` — that is what the `run -d devolve com os mounts de pé` check in
    /// `scripts/e2e.sh` is for. It proves the part the E2E check cannot: that
    /// none of the three ways out is an unbounded wait.
    /// The exec wait: a reason means the `execvp` failed, EOF means the command
    /// started, and the ceiling means unknown — reported as a start, never a hang.
    #[test]
    fn the_exec_wait_tells_a_failed_exec_from_a_started_one() {
        use std::time::Instant;
        let pipe = || {
            let mut fds = [0i32; 2];
            // SAFETY: `fds` is an owned `[c_int; 2]`, the buffer `pipe(2)` fills.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            (fds[0], fds[1])
        };

        let (r, w) = pipe();
        let reason = "exec /nope: ENOENT";
        // SAFETY: the write end just created, written once and closed once.
        unsafe {
            libc::write(w, reason.as_ptr() as *const libc::c_void, reason.len());
            libc::close(w);
        }
        assert_eq!(wait_for_exec(r, 5_000).as_deref(), Some(reason));

        let (r, w) = pipe();
        // SAFETY: the write end just created, closed once — what a successful exec does.
        unsafe { libc::close(w) };
        let t = Instant::now();
        assert_eq!(wait_for_exec(r, 5_000), None);
        assert!(t.elapsed().as_millis() < 1_000, "EOF must return at once");

        let (r, w) = pipe();
        let t = Instant::now();
        assert_eq!(wait_for_exec(r, 100), None);
        assert!(
            t.elapsed().as_millis() < 1_000,
            "the ceiling must bound the wait"
        );
        // SAFETY: the write end kept open for the ceiling case, closed once.
        unsafe { libc::close(w) };
    }

    #[test]
    fn the_mount_wait_has_three_exits_and_none_is_unbounded() {
        use std::time::Instant;

        // 1) The byte arrives: returns at once, well inside the ceiling.
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is an owned `[c_int; 2]`, exactly the buffer `pipe(2)` writes both fds
        // into.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: `fds[1]` is the write end just created: written once from a live 1-byte
        // buffer and closed once.
        unsafe {
            let b = [1u8; 1];
            assert_eq!(libc::write(fds[1], b.as_ptr() as *const libc::c_void, 1), 1);
            libc::close(fds[1]);
        }
        let t = Instant::now();
        assert_eq!(
            wait_for_mounts_with(fds[0], "byte", 5_000),
            MountWait::Ready
        );
        assert!(
            t.elapsed().as_millis() < 1_000,
            "with the byte written it should return immediately, took {:?}",
            t.elapsed()
        );

        // 2) EOF (the init died before mounting): also immediate, never a hang.
        // This is the case that would deadlock a naive blocking read if the
        // parent had kept its own copy of the write end.
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is an owned `[c_int; 2]`, exactly the buffer `pipe(2)` writes both fds
        // into.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: `fds[1]` is the write end just created, closed once.
        unsafe { libc::close(fds[1]) };
        let t = Instant::now();
        // EOF with no byte is an init that exited before mounting — the case a detached
        // start now reports as a failure instead of `Ok`.
        assert_eq!(
            wait_for_mounts_with(fds[0], "eof", 5_000),
            MountWait::InitExited
        );
        assert!(
            t.elapsed().as_millis() < 1_000,
            "with EOF it should return immediately, took {:?}",
            t.elapsed()
        );

        // 3) A mount that never finishes: bounded by the ceiling, not by the
        // container. `run` used not to wait at all, so hanging forever here
        // would be a worse regression than the race being fixed.
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is an owned `[c_int; 2]`, exactly the buffer `pipe(2)` writes both fds
        // into.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let t = Instant::now();
        // The ceiling is never read as a failure: the container may still be mounting.
        assert_eq!(
            wait_for_mounts_with(fds[0], "ceiling", 120),
            MountWait::Unknown
        );
        let waited = t.elapsed();
        assert!(
            waited.as_millis() >= 100 && waited.as_millis() < 5_000,
            "should have waited ~120ms and given up, waited {waited:?}"
        );
        // SAFETY: `fds[1]` is the write end just created, closed once.
        unsafe { libc::close(fds[1]) };
    }
}

#[cfg(test)]
mod oom_tests {
    use super::*;

    const EVENTS: &str = "low 0\nhigh 0\nmax 1466\noom 1\noom_kill 2\noom_group_kill 0\n";

    #[test]
    fn reads_the_oom_kill_counter_and_not_oom_group_kill() {
        assert_eq!(parse_oom_kill(EVENTS), Some(2));
        assert_eq!(parse_oom_kill("oom_group_kill 5\n"), None);
        assert_eq!(parse_oom_kill(""), None);
    }

    /// The measured case: a SIGKILLed init and the counter up across the wait.
    #[test]
    fn a_crash_with_the_counter_up_is_an_oom() {
        assert!(died_of_oom(&Status::Crashed, Some(0), Some(2)));
        assert!(died_of_oom(&Status::Failed(137), Some(0), Some(1)));
    }

    /// A reused leaf brings its old count: a plain `kill -9` must not read as OOM.
    #[test]
    fn a_stale_counter_from_an_earlier_run_is_not_an_oom() {
        assert!(!died_of_oom(&Status::Crashed, Some(3), Some(3)));
    }

    /// The kill that comes before anyone waits: the counter is already up when the
    /// wait begins, and only the reading taken at the start tells it from an old one.
    #[test]
    fn a_kill_before_the_wait_began_is_still_an_oom() {
        let tmp = tempfile::tempdir().unwrap();
        let cgroup = tmp.path().to_string_lossy();
        std::fs::write(tmp.path().join("memory.events.local"), "oom_kill 1\n").unwrap();
        let mut c = Container::new(
            "0000000000000001".into(),
            "fast".into(),
            "/nonexistent".into(),
            vec!["dd".into()],
            "15M".into(),
        );
        let after = oom_kill_count(&cgroup);
        c.oom_kills_at_start = Some(0);
        assert!(died_of_oom(
            &Status::Crashed,
            oom_kills_before(&c, &cgroup),
            after
        ));
        // The same counter, brought along by a reused leaf.
        c.oom_kills_at_start = Some(1);
        assert!(!died_of_oom(
            &Status::Crashed,
            oom_kills_before(&c, &cgroup),
            after
        ));
    }

    /// A child OOM-killed under an init that still exited 0 is not a death by OOM.
    #[test]
    fn a_clean_exit_is_never_an_oom() {
        assert!(!died_of_oom(&Status::Stopped, Some(0), Some(1)));
    }

    /// No readable counter after the wait: we do not know, so we do not say OOM.
    #[test]
    fn an_unreadable_counter_is_not_an_oom() {
        assert!(!died_of_oom(&Status::Crashed, Some(0), None));
        assert!(!died_of_oom(&Status::Crashed, None, None));
    }

    #[test]
    fn the_local_file_wins_over_the_hierarchical_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("memory.events"), "oom_kill 9\n").unwrap();
        std::fs::write(dir.join("memory.events.local"), "oom_kill 1\n").unwrap();
        assert_eq!(oom_kill_count(&dir.to_string_lossy()), Some(1));
        std::fs::remove_file(dir.join("memory.events.local")).unwrap();
        assert_eq!(oom_kill_count(&dir.to_string_lossy()), Some(9));
    }
}

#[cfg(test)]
mod root_slice_probe_tests {
    use super::root_slice_writable;

    /// A fresh node has no slice yet: the probe must create it, not answer
    /// «no delegation» (which refused every limited container on a new node).
    #[test]
    fn a_missing_slice_is_created_not_reported_as_undelegated() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let slice = base.join("delonix.slice");
        assert!(!slice.exists());
        assert!(root_slice_writable(&slice));
        assert!(
            slice.is_dir(),
            "the slice is left in place, as setup_cgroup would"
        );
        assert_eq!(
            std::fs::read_dir(&slice).unwrap().count(),
            0,
            "the probe itself is removed"
        );
    }

    /// Nowhere to write: still false.
    #[test]
    fn an_unwritable_parent_is_still_refused() {
        assert!(!root_slice_writable(std::path::Path::new(
            "/proc/delonix.slice"
        )));
    }
}

#[cfg(test)]
mod cgroup_delegation_tests {
    use super::{limit_failure_message, slice_missing_controllers};

    /// The probe reads what the children RECEIVE and not what the slice COULD
    /// enable: a slice with `memory pids` in its `subtree_control` gives its
    /// leaves no `cpu.max`, whatever `cgroup.controllers` offers.
    #[test]
    fn a_slice_without_cpu_reports_cpu_as_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("cgroup.subtree_control"), "memory pids\n").unwrap();
        assert_eq!(
            slice_missing_controllers(&dir.to_string_lossy()),
            vec!["cpu"]
        );
        std::fs::write(
            dir.join("cgroup.subtree_control"),
            "cpuset cpu io memory pids\n",
        )
        .unwrap();
        assert!(slice_missing_controllers(&dir.to_string_lossy()).is_empty());
    }

    /// No `cgroup.subtree_control` at all (nothing was created) means EVERY
    /// controller is missing — never «all fine» by accident.
    #[test]
    fn a_slice_that_does_not_exist_is_missing_everything() {
        assert_eq!(
            slice_missing_controllers("/proc/delonix-does-not-exist").len(),
            3
        );
    }

    /// THE regression this pair exists for: a missing `cpu.max` must not reach
    /// the operator as «Permission denied».
    #[test]
    fn a_missing_limit_file_names_the_controller_and_not_the_errno() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let cg = dir.to_string_lossy().into_owned();
        let eacces = std::io::Error::from_raw_os_error(13);
        let msg = limit_failure_message(&cg, "cpu.max", "100000 100000", &eacces);
        assert!(msg.contains("`cpu` controller is not delegated"), "{msg}");
        assert!(msg.contains("cgroup.subtree_control"), "{msg}");
        assert!(!msg.contains("Permission denied"), "{msg}");
    }

    /// A file that DOES exist keeps the kernel's own answer: the errno is the
    /// real reason there, and a delegation story would hide it.
    #[test]
    fn an_existing_limit_file_keeps_the_errno() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("cpu.max"), "max 100000").unwrap();
        let cg = dir.to_string_lossy().into_owned();
        let ebusy = std::io::Error::from_raw_os_error(16);
        let msg = limit_failure_message(&cg, "cpu.max", "100000 100000", &ebusy);
        assert!(msg.contains("cpu.max=100000 100000"), "{msg}");
        assert!(!msg.contains("not delegated"), "{msg}");
    }
}

#[cfg(test)]
mod incarnation_tests {
    use super::describes_incarnation;
    use delonix_compute::Container;

    #[test]
    fn a_supervisor_only_buries_the_incarnation_it_waited_on() {
        let mut c = Container::new(
            "id1".into(),
            "c".into(),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        c.pid = Some(100);
        c.pid_starttime = Some(7);
        assert!(describes_incarnation(&c, 100, Some(7)));
        // A `start` saved a newer process before this wait returned.
        c.pid = Some(200);
        c.pid_starttime = Some(9);
        assert!(!describes_incarnation(&c, 100, Some(7)));
        // Same number, recycled: a different process.
        c.pid = Some(100);
        assert!(!describes_incarnation(&c, 100, Some(7)));
        // `stop` already cleared the pid: the final status is still ours.
        c.pid = None;
        assert!(describes_incarnation(&c, 100, Some(7)));
    }
}

#[cfg(test)]
mod publish_tests {
    use super::{publish_incarnation, publish_would_orphan, record_exit, Error, Status};
    use delonix_compute::Container;
    use delonix_state::Store;
    use std::time::Duration;

    /// A store of its own per test, removed on drop.
    struct Scratch {
        store: Store,
        _root: tempfile::TempDir,
    }

    impl Scratch {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let store = Store::open(root.path().join("containers")).unwrap();
            Scratch { store, _root: root }
        }
    }

    fn member() -> Container {
        Container::new(
            "e1b736e018bc37f7".into(),
            "rp-c0".into(),
            "alpine:3.20".into(),
            vec!["sleep".into(), "300".into()],
            "64M".into(),
        )
    }

    /// **A new incarnation's publish is never undone by the old supervisor's
    /// update.**
    ///
    /// The leak of 2026-09-28: a pod member restarted by `net netns up` ran on
    /// after the chaos teardown had `rm -f`'d every container — its record named
    /// no pid. The interleaving, reproduced here with the real store and its
    /// real `flock`: `stop` has recorded `Stopped` (it gave up on a SIGKILLed
    /// process still in D), the old supervisor finally reaps that process and
    /// its `update` has READ the record, and the new incarnation publishes
    /// before that update writes back.
    ///
    /// With the publish as a bare `save` (what it was), the update's write-back
    /// erased the new pid: this test read `pid: None`. Under the lock the publish
    /// waits for the update, and lands after it.
    #[test]
    fn the_old_supervisors_update_does_not_erase_a_new_incarnation() {
        let s = Scratch::new();
        let mut stopped = member();
        stopped.status = Status::Stopped;
        s.store.save(&stopped).unwrap();

        let (loaded_tx, loaded_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            // The OLD supervisor's `wait_and_record`, holding the record between
            // its read and its write for longer than the publish needs.
            let old = scope.spawn(|| {
                s.store
                    .update(&stopped.id, |cur| {
                        loaded_tx.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(400));
                        record_exit(cur, 100, Some(5), &Status::Crashed, false)
                    })
                    .unwrap();
            });
            loaded_rx.recv().unwrap();
            // The NEW incarnation, published while the update is mid-flight.
            let mut fresh = stopped.clone();
            fresh.status = Status::Running;
            fresh.pid = Some(4242);
            fresh.pid_starttime = Some(9);
            publish_incarnation(&s.store, &fresh, true).unwrap();
            old.join().unwrap();
        });

        let rec = s.store.load(&stopped.id).unwrap();
        assert_eq!(
            (rec.pid, rec.pid_starttime, rec.status),
            (Some(4242), Some(9), Status::Running),
            "the record lost the incarnation that is running: `rm -f` would not signal it"
        );
    }

    /// Two starts of one record — a `start` racing a supervisor's policy
    /// restart — must not both publish: the second would leave the first
    /// running with no record naming it. The live rival here is this test
    /// process, the only pid a test can promise is alive.
    #[test]
    fn a_publish_never_writes_over_another_live_incarnation() {
        let s = Scratch::new();
        let me = std::process::id() as i32;
        let mut live = member();
        live.status = Status::Running;
        live.pid = Some(me);
        live.pid_starttime = delonix_node::proc_starttime(me);
        s.store.save(&live).unwrap();

        let mut second = live.clone();
        second.pid = Some(4242);
        second.pid_starttime = Some(9);
        let e = publish_incarnation(&s.store, &second, true).unwrap_err();
        assert!(matches!(e, Error::AlreadyRunning(_)), "{e}");

        let rec = s.store.load(&live.id).unwrap();
        assert_eq!((rec.pid, rec.pid_starttime), (live.pid, live.pid_starttime));
    }

    /// The guard's three answers: over a stopped record, over the same
    /// incarnation, and over a dead or recycled pid, publishing is fine.
    #[test]
    fn only_a_live_other_incarnation_blocks_a_publish() {
        let me = std::process::id() as i32;
        let st = delonix_node::proc_starttime(me);
        let mut cur = member();
        assert!(
            !publish_would_orphan(&cur, 4242, Some(9)),
            "no pid recorded"
        );
        cur.pid = Some(me);
        cur.pid_starttime = st;
        assert!(publish_would_orphan(&cur, 4242, Some(9)), "a live rival");
        assert!(!publish_would_orphan(&cur, me, st), "the same incarnation");
        cur.pid_starttime = st.map(|t| t + 1);
        assert!(
            !publish_would_orphan(&cur, 4242, Some(9)),
            "a recycled pid is not the rival's process"
        );
    }

    /// A `run` publishes a record that does not exist yet.
    #[test]
    fn a_first_publish_creates_the_record() {
        let s = Scratch::new();
        let mut c = member();
        c.status = Status::Running;
        c.pid = Some(4242);
        publish_incarnation(&s.store, &c, false).unwrap();
        assert_eq!(s.store.load(&c.id).unwrap().pid, Some(4242));
    }

    /// **A start does not bring back a record `rm -f` removed while it ran.**
    ///
    /// `rm -f` of a container whose `start` is in flight finds the record with no
    /// pid yet, removes it and purges the container's directory. The start then
    /// published anyway — a bare `save`, recreating a record of a process that
    /// runs on a purged tree, after whoever removed it had moved on (the chaos
    /// teardown walks `ps -aq` once). A start that replaces a record now refuses
    /// to recreate it; only a `run` creates one.
    #[test]
    fn a_restart_does_not_recreate_a_removed_record() {
        let s = Scratch::new();
        let mut c = member();
        c.status = Status::Running;
        c.pid = Some(4242);
        c.pid_starttime = Some(9);
        let e = publish_incarnation(&s.store, &c, true).unwrap_err();
        assert_eq!(e.number(), super::PUBLISH_REMOVED, "{e}");
        assert!(
            e.to_string().contains("removed while it was starting"),
            "{e}"
        );
        assert!(s.store.load(&c.id).is_err(), "the removed record came back");
    }

    /// **`rm -f` stops the incarnation a start published while it waited.**
    ///
    /// The other half of the same race. `rm -f` decides on the record it read
    /// first — here with no pid, a start still in flight — and the start then
    /// publishes its process before the removal. A bare `remove` deleted the
    /// record and left that process running with nothing naming it; under the
    /// record's lock the removal sees it, stops it, and only then removes.
    #[test]
    fn rm_stops_an_incarnation_published_after_it_read_the_record() {
        let s = Scratch::new();
        let mut stopped = member();
        stopped.status = Status::Stopped;
        s.store.save(&stopped).unwrap();
        // What `rm -f` read: no pid.
        let read_by_rm = s.store.load(&stopped.id).unwrap();

        // The start publishes its process after that read.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let pid = child.id() as i32;
        let mut fresh = stopped.clone();
        fresh.status = Status::Running;
        fresh.pid = Some(pid);
        fresh.pid_starttime = delonix_node::proc_starttime(pid);
        publish_incarnation(&s.store, &fresh, true).unwrap();

        let r = super::remove_waiting(
            &s.store,
            &read_by_rm,
            true,
            nix::sys::signal::Signal::SIGKILL,
            super::KILL_EXIT_WAIT_TICKS,
        );
        let gone = super::process_gone(pid, fresh.pid_starttime);
        let _ = child.kill();
        let _ = child.wait();
        r.expect("rm -f");
        assert!(gone, "rm -f removed the record and left pid {pid} running");
        assert!(s.store.load(&stopped.id).is_err(), "the record is removed");
    }

    /// Without `--force`, the incarnation that appeared is a running container:
    /// refused, the record kept, nothing signalled.
    #[test]
    fn rm_without_force_refuses_an_incarnation_published_after_its_read() {
        let s = Scratch::new();
        let mut stopped = member();
        stopped.status = Status::Stopped;
        s.store.save(&stopped).unwrap();
        let read_by_rm = s.store.load(&stopped.id).unwrap();
        let me = std::process::id() as i32;
        let mut fresh = stopped.clone();
        fresh.status = Status::Running;
        fresh.pid = Some(me);
        fresh.pid_starttime = delonix_node::proc_starttime(me);
        publish_incarnation(&s.store, &fresh, true).unwrap();

        let e = super::remove_waiting(
            &s.store,
            &read_by_rm,
            false,
            nix::sys::signal::Signal::SIGKILL,
            super::KILL_EXIT_WAIT_TICKS,
        )
        .unwrap_err();
        assert!(matches!(e, Error::AlreadyRunning(_)), "{e}");
        assert_eq!(s.store.load(&stopped.id).unwrap().pid, Some(me));
    }
}

#[cfg(test)]
mod late_mount_tests {
    use super::{
        await_late_mount, exec, proc_starttime, record_exit, require_mounted, settle_late_mount,
        MountWait, Status,
    };
    use delonix_compute::Container;
    use delonix_state::Store;

    fn record(pid: i32, starttime: Option<u64>) -> Container {
        let mut c = Container::new(
            "6a1f0c33e2b94d17".into(),
            "late".into(),
            "alpine:3.20".into(),
            vec!["sleep".into(), "300".into()],
            "64M".into(),
        );
        c.pid = Some(pid);
        c.pid_starttime = starttime;
        c.status = Status::Running;
        c
    }

    /// A pipe; the caller owns both ends.
    fn pipe() -> (i32, i32) {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is an owned `[c_int; 2]`, the buffer `pipe(2)` fills.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    /// **A container whose mounts were never seen finished is never entered**
    /// (issue #793). Its init passed the start's ceiling with `/` possibly still
    /// the host's, so an `exec` there is what ran the host's shell and wrote host
    /// files, exit 0. The record is a LIVE incarnation (this test process), so
    /// nothing but the mark stands between the call and the `setns`.
    ///
    /// With the refusal removed from `exec_with`, this test runs `true` in the
    /// «container» and gets `Ok(0)`: red.
    #[test]
    fn an_unproven_mount_is_never_entered() {
        let me = std::process::id() as i32;
        let mut c = record(me, proc_starttime(me));
        assert!(c.is_live(), "the record must describe a live incarnation");
        c.mount_pending = true;

        let e = exec(&c, &["true".to_string()], false).expect_err("entered an unmounted container");
        assert_eq!(e.number(), 6101, "{e}");
        assert_eq!(
            delonix_model::codes::lookup(6101).map(|c| c.exit),
            Some(69),
            "«unavailable»: wait and retry"
        );
        let e = require_mounted(&c).unwrap_err();
        assert!(e.to_string().contains("has not finished mounting"), "{e}");

        // The proof clears the way: no mark, no refusal.
        c.mount_pending = false;
        assert!(require_mounted(&c).is_ok());
    }

    /// The late wait ends exactly as the start's does, with no ceiling: the
    /// byte is `Ready`, an init that died first is an EOF.
    #[test]
    fn the_late_wait_ends_on_the_byte_or_on_the_init() {
        let (r, w) = pipe();
        // SAFETY: `w` is the write end just created: one byte from a live
        // buffer, then closed once.
        unsafe {
            let b = [1u8; 1];
            assert_eq!(libc::write(w, b.as_ptr() as *const libc::c_void, 1), 1);
            libc::close(w);
        }
        assert_eq!(await_late_mount(r), MountWait::Ready);
        // SAFETY: ours, closed once.
        unsafe { libc::close(r) };

        let (r, w) = pipe();
        // SAFETY: ours, closed once.
        unsafe { libc::close(w) };
        assert_eq!(await_late_mount(r), MountWait::InitExited);
        // SAFETY: ours, closed once.
        unsafe { libc::close(r) };
    }

    /// The proof clears the mark of ITS incarnation, and nothing else does.
    #[test]
    fn the_mark_is_cleared_only_by_the_proof_of_its_own_incarnation() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().join("containers")).unwrap();
        let mut c = record(4242, Some(7));
        c.mount_pending = true;
        store.save(&c).unwrap();
        let settle = |pid, starttime, w| settle_late_mount(&store, &c.id, pid, starttime, &w);
        let pending = || store.load(&c.id).unwrap().mount_pending;

        // An EOF (the init died before mounting) is no proof.
        assert!(!settle(4242, Some(7), MountWait::InitExited));
        assert!(pending());
        // The byte of ANOTHER incarnation (a restart reused the record).
        assert!(!settle(4242, Some(8), MountWait::Ready));
        assert!(!settle(999, Some(7), MountWait::Ready));
        assert!(pending());
        // Its own byte.
        assert!(settle(4242, Some(7), MountWait::Ready));
        assert!(!pending());
    }

    /// The mark belongs to the incarnation: its end takes the mark with it, so a
    /// later start never inherits a refusal it did not earn.
    #[test]
    fn an_ended_incarnation_takes_its_mark_with_it() {
        let mut c = record(4242, Some(7));
        c.mount_pending = true;
        let ours = record_exit(&mut c, 4242, Some(7), &Status::Failed(1), false);
        assert!(ours);
        assert!(!c.mount_pending);
    }
}

#[cfg(test)]
mod ulimit_tests {
    use super::*;

    /// Every refusal `apply_ulimits` now makes instead of `continue`.
    #[test]
    fn a_ulimit_the_engine_cannot_apply_is_an_error() {
        let (res, rl) = parse_ulimit("nofile=1024:4096").unwrap();
        assert_eq!(res, libc::RLIMIT_NOFILE);
        assert_eq!((rl.rlim_cur, rl.rlim_max), (1024, 4096));
        let (_, rl) = parse_ulimit("core=unlimited").unwrap();
        assert_eq!(
            (rl.rlim_cur, rl.rlim_max),
            (libc::RLIM_INFINITY, libc::RLIM_INFINITY)
        );
        assert!(parse_ulimit("bogus=1").unwrap_err().contains("bogus"));
        assert!(parse_ulimit("nofile").is_err());
        assert!(parse_ulimit("nofile=lots").is_err());
        assert!(parse_ulimit("nofile=9:5").unwrap_err().contains("above"));
        assert!(ULIMIT_NAMES.iter().all(|n| ulimit_name_known(n)));
    }
}

/// The steps `spawn` was split into (Sprint 23, N27). Each is tested on its
/// own here, as data where it is pure and against real descriptors where it is
/// not: the live start itself is the bateria's, and the split changed no
/// syscall and no order.
#[cfg(test)]
mod spawn_step_tests {
    use super::*;

    /// A read-write child mount must land ON TOP of a read-only parent, so the
    /// ordering sorts shallower targets first — even when the parent is written
    /// with a trailing slash (which ties the raw `/` count with the child).
    /// This is the Cilium `cilium-envoy` case: `/var/run/cilium/envoy/` (RO)
    /// arrives before being sorted below `/var/run/cilium/envoy/sockets` (RW).
    #[test]
    fn mount_depth_puts_a_parent_before_its_child() {
        assert!(
            mount_target_depth("/var/run/cilium/envoy/")
                < mount_target_depth("/var/run/cilium/envoy/sockets"),
            "a trailing-slash parent must still sort before its child"
        );
        // The kubelet's arrival order for this pod, RW child before RO parent.
        let mut targets = [
            "/var/run/cilium/envoy/sockets",
            "/var/run/cilium/envoy/artifacts",
            "/var/run/cilium/envoy/",
        ];
        targets.sort_by_key(|t| mount_target_depth(t));
        assert_eq!(targets[0], "/var/run/cilium/envoy/", "parent mounts first");
        // Siblings keep their arrival order (stable sort, equal depth).
        assert_eq!(
            mount_target_depth("/a/b"),
            mount_target_depth("/a/c"),
            "siblings tie, so arrival order is preserved among them"
        );
    }

    fn ctr() -> Container {
        Container::new(
            "abc".into(),
            "n".into(),
            "img".into(),
            vec!["sh".into()],
            "64M".into(),
        )
    }

    fn fd_flags(fd: i32) -> i32 {
        // SAFETY: F_GETFD on a descriptor this test owns.
        unsafe { libc::fcntl(fd, libc::F_GETFD) }
    }

    fn close_pair(p: Option<(i32, i32)>) {
        if let Some((r, w)) = p {
            // SAFETY: descriptors this test opened.
            unsafe {
                libc::close(r);
                libc::close(w);
            }
        }
    }

    #[test]
    fn the_command_refuses_an_empty_argv_and_a_nul() {
        assert!(matches!(command_argv(&[]), Err(Error::EmptyCommand(_))));
        assert!(matches!(
            command_argv(&["a\0b".into()]),
            Err(Error::InvalidCommandArgv(_))
        ));
        let argv = command_argv(&["sh".into(), "-c".into(), "exit 3".into()]).unwrap();
        assert_eq!(argv.len(), 3);
        assert_eq!(argv[2].to_str().unwrap(), "exit 3");
    }

    #[test]
    fn the_clone_flags_isolate_by_default_and_waive_what_is_asked() {
        let (f, userns) = clone_flags(&RunSpec::default());
        assert!(!userns);
        assert!(f.contains(CloneFlags::CLONE_NEWNS));
        assert!(f.contains(CloneFlags::CLONE_NEWUTS));
        assert!(f.contains(CloneFlags::CLONE_NEWPID));
        assert!(f.contains(CloneFlags::CLONE_NEWIPC));
        assert!(!f.contains(CloneFlags::CLONE_NEWNET));
        assert!(!f.contains(CloneFlags::CLONE_NEWUSER));

        // A pod member joins the infra's IPC and UTS, never creates them.
        let pod = RunSpec {
            pod_infra_pid: Some(42),
            ..Default::default()
        };
        let (f, _) = clone_flags(&pod);
        assert!(!f.contains(CloneFlags::CLONE_NEWUTS));
        assert!(!f.contains(CloneFlags::CLONE_NEWIPC));
        assert!(f.contains(CloneFlags::CLONE_NEWPID));

        // With `shareProcessNamespace`, the member is cloned INTO the infra's
        // PID namespace (the parent `setns`es there first): no fresh one here.
        let shared_pid = RunSpec {
            pod_infra_pid: Some(42),
            pod_shared_pid: true,
            ..Default::default()
        };
        let (f, _) = clone_flags(&shared_pid);
        assert!(!f.contains(CloneFlags::CLONE_NEWPID));
        assert!(!f.contains(CloneFlags::CLONE_NEWUTS));
        assert!(!f.contains(CloneFlags::CLONE_NEWIPC));
        // `shareProcessNamespace` without an infra to join keeps its own PID ns
        // (nothing to share into).
        let orphan_shared = RunSpec {
            pod_shared_pid: true,
            ..Default::default()
        };
        assert!(clone_flags(&orphan_shared)
            .0
            .contains(CloneFlags::CLONE_NEWPID));

        // ADR-0092: the root single-pass pause anchor (`pod_pidns_pid`) suppresses
        // CLONE_NEWPID — the member joins the pause's PID namespace — but leaves
        // IPC and UTS isolation ALONE (unlike `pod_infra_pid`, which also waives
        // them). This decoupling is what lets the root path share PID without
        // regressing IPC/UTS.
        let pidns_anchor = RunSpec {
            pod_pidns_pid: Some(99),
            ..Default::default()
        };
        let (f, _) = clone_flags(&pidns_anchor);
        assert!(
            !f.contains(CloneFlags::CLONE_NEWPID),
            "joins the anchor's PID namespace"
        );
        assert!(
            f.contains(CloneFlags::CLONE_NEWIPC),
            "own IPC namespace kept"
        );
        assert!(
            f.contains(CloneFlags::CLONE_NEWUTS),
            "own UTS namespace kept"
        );

        let host = RunSpec {
            host_pid: true,
            host_ipc: true,
            ..Default::default()
        };
        let (f, _) = clone_flags(&host);
        assert!(!f.contains(CloneFlags::CLONE_NEWPID));
        assert!(!f.contains(CloneFlags::CLONE_NEWIPC));

        let own = RunSpec {
            new_netns: true,
            userns: true,
            ..Default::default()
        };
        let (f, userns) = clone_flags(&own);
        assert!(userns);
        assert!(f.contains(CloneFlags::CLONE_NEWNET));
        assert!(f.contains(CloneFlags::CLONE_NEWUSER));

        // The rootless ingress re-exec is already inside the holder's userns
        // and netns: it creates neither, and has no handshake.
        let inherited = RunSpec {
            new_netns: true,
            userns: true,
            inherit_userns: true,
            ..Default::default()
        };
        let (f, userns) = clone_flags(&inherited);
        assert!(!userns);
        assert!(!f.contains(CloneFlags::CLONE_NEWNET));
        assert!(!f.contains(CloneFlags::CLONE_NEWUSER));
    }

    #[test]
    fn the_init_inputs_carry_the_barriers_the_record_asks_for() {
        let spec = RunSpec {
            new_netns: true,
            run_uid: Some(1000),
            run_gid: Some(1000),
            detach: true,
            ..Default::default()
        };
        let mut c = ctr();
        c.cap_drop = vec!["ALL".into()];
        c.cap_add = vec!["CHOWN".into()];
        let i = InitInputs::gather(&c, "/r", &spec, "h".into(), vec![], vec![]);
        // Single-mask model (no explicit OCI sets): bounding = kept mask, and
        // effective/permitted mirror it with inheritable/ambient empty.
        assert_eq!(
            i.caps,
            CapSets::from_keep(resolve_cap_keep(&c.cap_drop, &c.cap_add))
        );
        assert!(!i.seccomp_unconfined && !i.seccomp_detect && !i.privileged);
        // `no_new_privs` is ON unless the record says otherwise.
        assert!(i.no_new_privs);
        assert!(i.has_own_netns && !i.node_cgroup);
        // No `--host-ipc`, no pod → owns its IPC namespace.
        assert!(i.has_own_ipcns);
        assert!(i.detach && i.secret_files.is_empty());
        assert_eq!((i.run_uid, i.run_gid), (Some(1000), Some(1000)));
        assert_eq!((i.rootfs.as_str(), i.cid.as_str()), ("/r", "abc"));

        // `--privileged` keeps every capability and runs unconfined.
        c.privileged = true;
        let i = InitInputs::gather(&c, "/r", &spec, "h".into(), vec![], vec![]);
        assert_eq!(i.caps, CapSets::from_keep(all_caps_mask()));
        assert!(i.seccomp_unconfined && i.privileged && !i.node_cgroup);
        assert!(i.node_limits.is_empty());

        // Only a privileged KIND node gets the dedicated cgroup namespace.
        c.labels
            .insert("io.x-k8s.kind.role".into(), "control-plane".into());
        let i = InitInputs::gather(&c, "/r", &spec, "h".into(), vec![], vec![]);
        assert!(i.node_cgroup);
        c.privileged = false;
        let i = InitInputs::gather(&c, "/r", &spec, "h".into(), vec![], vec![]);
        assert!(!i.node_cgroup);

        c.seccomp = Some("detect".into());
        c.no_new_privs = Some(false);
        let i = InitInputs::gather(&c, "/r", &spec, "h".into(), vec![], vec![]);
        assert!(i.seccomp_detect && !i.seccomp_unconfined && !i.no_new_privs);

        // Inheriting the holder's netns is not an exclusive netns.
        let inherited = RunSpec {
            new_netns: true,
            inherit_userns: true,
            ..Default::default()
        };
        let i = InitInputs::gather(&c, "/r", &inherited, "h".into(), vec![], vec![]);
        assert!(!i.has_own_netns && i.inherit_userns);

        // --host-ipc shares the host's IPC namespace: not its own.
        let host_ipc = RunSpec {
            host_ipc: true,
            ..Default::default()
        };
        let i = InitInputs::gather(&c, "/r", &host_ipc, "h".into(), vec![], vec![]);
        assert!(!i.has_own_ipcns);
        // A pod member joins the infra's IPC namespace: not its own either.
        let pod = RunSpec {
            pod_infra_pid: Some(7),
            ..Default::default()
        };
        let i = InitInputs::gather(&c, "/r", &pod, "h".into(), vec![], vec![]);
        assert!(!i.has_own_ipcns);
    }

    #[test]
    fn the_init_spec_borrows_every_field_it_was_given() {
        let spec = RunSpec {
            pod_infra_pid: Some(7),
            host_pid: true,
            ..Default::default()
        };
        let mut c = ctr();
        c.read_only = true;
        c.tmpfs = vec!["/tmp".into()];
        c.workdir = Some("/w".into());
        let argv = command_argv(&c.command).unwrap();
        let mut i = InitInputs::gather(&c, "/r", &spec, "host".into(), argv, vec!["A=1".into()]);
        i.secret_files = vec![("k".into(), "v".into())];
        let io = IoSpec {
            detach: true,
            stdin_open: false,
            stdin_fd: None,
            log_fd: Some(5),
            log_err_fd: None,
            sync: Some((3, 4)),
            console_sock: None,
            ready_w: Some(9),
            exec_w: Some(11),
            cg_sync: Some((13, 15)),
        };
        let s = i.init_spec(io);
        assert_eq!((s.rootfs, s.cid, s.process.hostname), ("/r", "abc", "host"));
        assert_eq!(s.process.env, ["A=1".to_string()]);
        assert_eq!(s.process.workdir, Some("/w"));
        assert!(s.filesystem.read_only);
        assert_eq!(s.filesystem.tmpfs, ["/tmp".to_string()]);
        assert_eq!(s.filesystem.secret_files.len(), 1);
        assert_eq!(s.namespaces.pod_infra_pid, Some(7));
        assert!(s.namespaces.host_pid);
        assert_eq!(
            (s.io.ready_w, s.io.exec_w, s.io.sync, s.io.cg_sync),
            (Some(9), Some(11), Some((3, 4)), Some((13, 15)))
        );
    }

    #[test]
    fn the_console_is_only_for_a_privileged_detached_start_with_a_log() {
        assert!(console_wanted(true, true, true));
        assert!(!console_wanted(false, true, true));
        assert!(!console_wanted(true, false, true));
        assert!(!console_wanted(true, true, false));
    }

    #[test]
    fn the_log_pipes_are_close_on_exec_on_the_shims_end_only() {
        assert_eq!(open_log_pipes(false, true), (None, None));

        let (out, err) = open_log_pipes(true, false);
        let (r, w) = out.unwrap();
        assert!(err.is_none(), "stderr has its own pipe only in CRI mode");
        assert_ne!(fd_flags(r) & libc::FD_CLOEXEC, 0);
        assert_eq!(
            fd_flags(w) & libc::FD_CLOEXEC,
            0,
            "the container inherits it"
        );
        close_pair(out);

        let (out, err) = open_log_pipes(true, true);
        let (er, ew) = err.unwrap();
        assert_ne!(fd_flags(er) & libc::FD_CLOEXEC, 0);
        assert_eq!(fd_flags(ew) & libc::FD_CLOEXEC, 0);
        close_pair(out);
        close_pair(err);
    }

    #[test]
    fn the_start_pipes_hand_the_child_close_on_exec_proof_pipes() {
        let p = open_start_pipes(false).unwrap();
        assert!(
            p.sync.is_none(),
            "no userns handshake without a new user namespace"
        );
        for fd in [p.ready.0, p.ready.1] {
            assert_ne!(fd_flags(fd) & libc::FD_CLOEXEC, 0);
        }
        let (er, ew) = p.exec.unwrap();
        assert_ne!(fd_flags(er) & libc::FD_CLOEXEC, 0);
        assert_ne!(fd_flags(ew) & libc::FD_CLOEXEC, 0);
        // Without a user namespace the cgroup barrier IS present (it replaces the
        // userns GO on this path) and, like `sync`, survives the clone: no CLOEXEC.
        let (cr, cw) = p.cg_sync.expect("cgroup barrier without userns");
        assert_eq!(fd_flags(cr) & libc::FD_CLOEXEC, 0);
        assert_eq!(fd_flags(cw) & libc::FD_CLOEXEC, 0);
        close_pair(p.cg_sync);
        close_pair(Some(p.ready));
        close_pair(p.exec);

        let p = open_start_pipes(true).unwrap();
        let (sr, sw) = p.sync.unwrap();
        // The child keeps the handshake pipe across the clone: no CLOEXEC.
        assert_eq!(fd_flags(sr) & libc::FD_CLOEXEC, 0);
        assert_eq!(fd_flags(sw) & libc::FD_CLOEXEC, 0);
        // The userns path carries the GO on `sync`, so there is no separate barrier.
        assert!(
            p.cg_sync.is_none(),
            "the userns GO is `sync`; no second barrier"
        );
        close_pair(p.sync);
        close_pair(Some(p.ready));
        close_pair(p.exec);
    }

    #[test]
    fn the_init_last_words_are_its_last_three_lines() {
        assert_eq!(last_lines("a\nb\nc\nd\n", 3), "b | c | d");
        assert_eq!(last_lines("only", 3), "only");
        assert_eq!(init_last_words(None), "it printed nothing");
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        std::fs::write(&log, "  \n").unwrap();
        assert_eq!(init_last_words(log.to_str()), "it printed nothing");
        // Kept as it always was (pure refactor): two blank lines join to " |   ",
        // which is not blank, so the message carries a bare separator.
        std::fs::write(&log, "\n  \n").unwrap();
        assert_eq!(init_last_words(log.to_str()), " |   ");
        std::fs::write(&log, "boot\nfailed to prepare the rootfs: EPERM\n").unwrap();
        assert_eq!(
            init_last_words(log.to_str()),
            "boot | failed to prepare the rootfs: EPERM"
        );
        assert_eq!(
            init_last_words(dir.path().join("missing").to_str()),
            "it printed nothing"
        );
    }

    /// Foreground capture: in echo mode the shim writes the log FILE and
    /// repeats the raw bytes to the operator, keeping the streams apart
    /// (stdout→1, stderr→2) even though the file merges them untagged. This
    /// is the mechanism that gives a run without `-d` a `container logs`
    /// history (before it, the file was never written — ENOENT, seen live).
    #[test]
    fn the_shim_in_echo_mode_writes_file_and_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let mk = || {
            let mut f = [0i32; 2];
            // SAFETY: pipe() fills 2 fds.
            assert_eq!(unsafe { libc::pipe(f.as_mut_ptr()) }, 0);
            (f[0], f[1])
        };
        let out = mk(); // container stdout → shim
        let err = mk(); // container stderr → shim
        let echo_out = mk(); // the shim's fd 1, captured
        let echo_err = mk(); // the shim's fd 2, captured
                             // SAFETY: the test forks a child that only rewires fds and runs the
                             // shim (which never returns); same pattern as the exec-failure test.
        let pid = match unsafe { fork() }.unwrap() {
            // SAFETY: in the forked child: every fd is a live pipe end created
            // above; `log_shim` ends in `_exit`, no destructors run.
            ForkResult::Child => unsafe {
                libc::dup2(echo_out.1, 1);
                libc::dup2(echo_err.1, 2);
                for fd in [echo_out.0, echo_out.1, echo_err.0, echo_err.1, out.1, err.1] {
                    if fd > 2 {
                        libc::close(fd);
                    }
                }
                log_shim(
                    out.0,
                    Some(err.0),
                    log.to_string_lossy().into_owned(),
                    MAX_LOG_BYTES,
                    String::new(),
                    "delonix/test".into(),
                    false,
                    true,
                    None,
                    None,
                )
            },
            ForkResult::Parent { child } => child,
        };
        // SAFETY: parent side: closes its copies so the shim sees EOF after
        // the writes; reads the echo pipes to EOF; every fd closed once.
        let (echoed_out, echoed_err) = unsafe {
            libc::close(out.0);
            libc::close(err.0);
            libc::close(echo_out.1);
            libc::close(echo_err.1);
            let o = b"hello stdout\n";
            let e = b"oops stderr\n";
            assert_eq!(
                libc::write(out.1, o.as_ptr().cast(), o.len()),
                o.len() as isize
            );
            assert_eq!(
                libc::write(err.1, e.as_ptr().cast(), e.len()),
                e.len() as isize
            );
            libc::close(out.1);
            libc::close(err.1);
            use std::io::Read;
            use std::os::fd::FromRawFd;
            let mut s_out = String::new();
            std::fs::File::from_raw_fd(echo_out.0)
                .read_to_string(&mut s_out)
                .unwrap();
            let mut s_err = String::new();
            std::fs::File::from_raw_fd(echo_err.0)
                .read_to_string(&mut s_err)
                .unwrap();
            (s_out, s_err)
        };
        waitpid(pid, None).unwrap();
        assert_eq!(echoed_out, "hello stdout\n", "echo of stdout on fd 1, raw");
        assert_eq!(echoed_err, "oops stderr\n", "echo of stderr on fd 2, raw");
        let file = std::fs::read_to_string(&log).unwrap();
        assert!(
            file.contains("hello stdout\n") && file.contains("oops stderr\n"),
            "the file carries both streams (non-CRI: merge without tag): {file:?}"
        );
    }

    /// An init that closes the console and opens it again, as systemd does at
    /// every start, keeps its log; and the shim still ends when the init does.
    #[test]
    fn the_console_log_survives_an_init_that_closes_it_for_an_instant() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let (mut m, mut s) = (0i32, 0i32);
        let mut path = [0 as libc::c_char; 128];
        // SAFETY: `openpty` fills two fds; `ttyname_r` writes at most `path.len()` bytes.
        unsafe {
            let null = std::ptr::null_mut();
            assert_eq!(libc::openpty(&mut m, &mut s, null, null as _, null as _), 0);
            assert_eq!(libc::ttyname_r(s, path.as_mut_ptr(), path.len()), 0);
        }
        // SAFETY: the child makes only async-signal-safe calls, on fds and buffers
        // created above, and leaves through `_exit`.
        let init = match unsafe { fork() }.unwrap() {
            // SAFETY: the child side of the fork above: async-signal-safe calls on its own copies.
            ForkResult::Child => unsafe {
                libc::close(m);
                libc::write(s, b"one\n".as_ptr().cast(), 4);
                libc::close(s);
                libc::usleep(400_000);
                let again = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_NOCTTY);
                libc::write(again, b"two\n".as_ptr().cast(), 4);
                libc::_exit(if again < 0 { 1 } else { 0 })
            },
            ForkResult::Parent { child } => child,
        };
        let init_fd = super::pidfd_open(init.as_raw()).unwrap();
        // SAFETY: the forked child only closes its copy of the slave and runs the shim,
        // which never returns; same pattern as the echo test above.
        let shim = match unsafe { fork() }.unwrap() {
            // SAFETY: the child side of the fork above; the slave is its own copy, closed once.
            ForkResult::Child => unsafe {
                libc::close(s);
                log_shim(
                    m,
                    None,
                    log.to_string_lossy().into_owned(),
                    MAX_LOG_BYTES,
                    String::new(),
                    "delonix/test".into(),
                    false,
                    false,
                    None,
                    super::ConsoleHold::open(m, init_fd),
                )
            },
            ForkResult::Parent { child } => child,
        };
        // SAFETY: the parent's own copies, closed once.
        unsafe {
            libc::close(m);
            libc::close(s);
        }
        assert_eq!(
            waitpid(init, None).unwrap(),
            nix::sys::wait::WaitStatus::Exited(init, 0),
            "the init could not open its console again"
        );
        waitpid(shim, None).unwrap();
        let file = std::fs::read_to_string(&log).unwrap();
        assert!(file.contains("one") && file.contains("two"), "{file:?}");
    }

    #[test]
    fn a_detached_start_whose_exec_failed_is_refused_with_its_code() {
        // A real child that exits 127, standing in for the init whose `execvp`
        // failed: the parent reads the reason from the exec pipe and reaps it.
        let mut fds = [0i32; 2];
        // SAFETY: pipe2 fills the array.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: the test process forks a child that only writes and `_exit`s.
        let pid = match unsafe { fork() }.unwrap() {
            // SAFETY: in the forked child: `fds[1]` is a live pipe end and `msg` a static
            // buffer; `_exit` leaves without running the test harness's destructors.
            ForkResult::Child => unsafe {
                let msg = b"exec /nope: ENOENT";
                libc::write(fds[1], msg.as_ptr().cast(), msg.len());
                libc::_exit(127)
            },
            ForkResult::Parent { child } => child,
        };
        // SAFETY: the parent's copy of the write end.
        unsafe { libc::close(fds[1]) };
        let c = ctr();
        let e = refuse_failed_detached_start(
            &c,
            pid,
            &RunSpec::default(),
            Some((fds[0], -1)),
            true,
            &MountWait::Ready,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("exec /nope: ENOENT"), "{e}");
        assert!(e.contains("exit code 127"), "{e}");

        // A foreground start never reads the exec pipe: its own `waitpid` has
        // the code. Nothing is refused here.
        let mut fds = [0i32; 2];
        // SAFETY: pipe2 fills the array.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        assert!(refuse_failed_detached_start(
            &c,
            Pid::from_raw(1),
            &RunSpec::default(),
            Some((fds[0], fds[1])),
            false,
            &MountWait::Ready,
        )
        .is_ok());
        // SAFETY: our write end; the read end was consumed by the call.
        unsafe { libc::close(fds[1]) };
    }

    #[test]
    fn wait_grandchild_deadline_kills_and_reaps_a_hung_probe() {
        // The exec-form probe's deadline lives HERE (the middle process), not in
        // a `/bin/sh` script — which is what lets a distroless image with no
        // shell be health-checked. A probe that answers keeps its own exit code;
        // one that hangs past the deadline is SIGKILLed AND reaped (no zombie
        // orphaned to the container's PID 1), reported as 137 (128+SIGKILL).

        // Answers at once with 0: the exact code survives, no deadline pressure.
        // SAFETY: `fork` returns twice; the child branch below only calls
        // async-signal-safe `_exit`/`sleep`, never allocating or taking a lock.
        let quick = match unsafe { fork() }.unwrap() {
            // SAFETY: the child only calls `_exit` — no allocation, no std locks.
            ForkResult::Child => unsafe { libc::_exit(0) },
            ForkResult::Parent { child } => child,
        };
        assert_eq!(wait_grandchild_deadline(quick, Some(5)), 0);

        // A probe may FAIL without hanging; the non-zero code is preserved too.
        // SAFETY: as above — the child branch only calls async-signal-safe libc.
        let failed = match unsafe { fork() }.unwrap() {
            // SAFETY: as above.
            ForkResult::Child => unsafe { libc::_exit(3) },
            ForkResult::Parent { child } => child,
        };
        assert_eq!(wait_grandchild_deadline(failed, Some(5)), 3);

        // Sleeps 60s but the deadline is 1s: killed and reaped as 137, and the
        // whole call returns well under the sleep — proving the DEADLINE ended
        // it, not the child exiting on its own.
        // SAFETY: as above — the child branch only calls async-signal-safe libc.
        let hung = match unsafe { fork() }.unwrap() {
            // SAFETY: the child only calls `sleep`/`_exit`.
            ForkResult::Child => unsafe {
                libc::sleep(60);
                libc::_exit(0)
            },
            ForkResult::Parent { child } => child,
        };
        let start = std::time::Instant::now();
        assert_eq!(wait_grandchild_deadline(hung, Some(1)), 137);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "deadline did not fire: waited {:?}",
            start.elapsed()
        );

        // `None` is the plain blocking wait (the `exec`/CRI default): a child
        // that exits returns its code with no deadline involved.
        // SAFETY: as above — the child branch only calls async-signal-safe libc.
        let plain = match unsafe { fork() }.unwrap() {
            // SAFETY: as above.
            ForkResult::Child => unsafe { libc::_exit(0) },
            ForkResult::Parent { child } => child,
        };
        assert_eq!(wait_grandchild_deadline(plain, None), 0);
    }

    #[test]
    fn http_status_healthy_accepts_only_2xx_3xx() {
        // The native HTTP probe's verdict: 2xx/3xx healthy, anything else (or a
        // line it cannot parse) unhealthy — the range `curl -f` accepts.
        assert!(http_status_healthy(b"HTTP/1.1 200 OK"));
        assert!(http_status_healthy(b"HTTP/1.0 204 No Content"));
        assert!(http_status_healthy(b"HTTP/1.1 301 Moved Permanently"));
        assert!(http_status_healthy(b"HTTP/2 399"));
        assert!(!http_status_healthy(b"HTTP/1.1 404 Not Found"));
        assert!(!http_status_healthy(b"HTTP/1.1 500 Internal Server Error"));
        assert!(!http_status_healthy(b"HTTP/1.1 400"));
        assert!(!http_status_healthy(b""));
        assert!(!http_status_healthy(b"garbage"));
        assert!(!http_status_healthy(b"HTTP/1.1 notacode"));
    }
}

#[cfg(test)]
mod cgroup_group_tests {
    use super::{group_ceiling_files, setup_cgroup, Error};
    use delonix_compute::{CgroupParent, Container};

    fn group(name: &str) -> CgroupParent {
        CgroupParent {
            name: name.into(),
            ..Default::default()
        }
    }

    fn files(gp: &CgroupParent) -> Vec<(&'static str, String, bool)> {
        group_ceiling_files(gp, "0")
            .unwrap()
            .into_iter()
            .map(|f| (f.file, f.value, f.required))
            .collect()
    }

    /// The group's ceiling, normalised: memory in plain bytes (the kernel takes
    /// `64M` and not `64Mi`), CPU as `quota period`, swap closed with the memory.
    #[test]
    fn a_group_ceiling_is_normalised_before_it_reaches_the_kernel() {
        let gp = CgroupParent {
            name: "build-42".into(),
            memory_max: Some("1Gi".into()),
            cpus: Some("2".into()),
            pids_max: Some("256".into()),
        };
        assert_eq!(
            files(&gp),
            vec![
                ("memory.max", "1073741824".to_string(), true),
                ("memory.swap.max", "0".to_string(), false),
                ("cpu.max", "200000 100000".to_string(), true),
                ("pids.max", "256".to_string(), true),
            ]
        );
        assert_eq!(
            files(&CgroupParent {
                pids_max: Some("max".into()),
                ..group("g")
            }),
            vec![("pids.max", "max".to_string(), true)]
        );
        assert!(
            files(&group("g")).is_empty(),
            "no ceiling asked, none written"
        );
    }

    /// The same name rule the rootless path always applied, and a ceiling the
    /// kernel would not take, are refused — never dropped, never written raw.
    #[test]
    fn an_unsafe_group_or_an_unreadable_ceiling_is_refused() {
        for bad in ["..", "../x", "/abs", "a/b", "-rf", "Upper", ""] {
            assert!(group_ceiling_files(&group(bad), "0").is_err(), "{bad:?}");
        }
        for gp in [
            CgroupParent {
                memory_max: Some("lots".into()),
                ..group("g")
            },
            CgroupParent {
                cpus: Some("500m".into()),
                ..group("g")
            },
            CgroupParent {
                pids_max: Some("0".into()),
                ..group("g")
            },
            CgroupParent {
                pids_max: Some("-1".into()),
                ..group("g")
            },
        ] {
            assert!(group_ceiling_files(&gp, "0").is_err(), "{gp:?}");
        }
    }

    /// `setup_cgroup` is the one entry every caller passes through, and it refuses
    /// an unsafe group before touching a single cgroup file — in either privilege
    /// mode. Before, the rootless path dropped the group and started the container
    /// with no group at all, and the root path never looked at it.
    #[test]
    fn setup_cgroup_refuses_an_unsafe_group_before_placing_anything() {
        let mut c = Container::new(
            "00000000deadbeef".into(),
            "step".into(),
            "/nonexistent-rootfs".into(),
            vec!["/bin/true".into()],
            "64M".into(),
        );
        c.cgroup_parent = Some(group("../escape"));
        match setup_cgroup(&c, 0, None) {
            Err(Error::InvalidCgroupParent(m)) => assert!(m.contains("../escape"), "{m}"),
            other => panic!("expected InvalidCgroupParent, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod whiteout_synthesis_tests {
    //! The OCI→kernel whiteout translation (`build_whiteout_sidecars` and the
    //! pure `plan_layer`/`walk_whiteouts`/cache helpers it rests on). The
    //! privileged half — `mknod`-ing the char devices and mounting the overlay
    //! that honours them — is exercised live (see `mount_overlay_if_marked`'s
    //! doc comment and the `rabbitmq:4.0-management-alpine` reproduction); here
    //! the decomposition is pinned without needing a user namespace.
    use super::{
        build_whiteout_sidecars, is_confined_rel, layer_whiteouts, needs_userxattr,
        parse_whiteout_cache, plan_layer, walk_whiteouts, write_whiteout_cache, Whiteout,
    };
    use std::path::{Path, PathBuf};

    fn file_wh(rel: &str) -> Whiteout {
        Whiteout {
            rel: PathBuf::from(rel),
            opaque: false,
        }
    }
    fn opq(rel: &str) -> Whiteout {
        Whiteout {
            rel: PathBuf::from(rel),
            opaque: true,
        }
    }

    #[test]
    fn a_file_whiteout_deletes_its_target_and_hides_its_own_marker() {
        // The rabbitmq case: `.wh.20-...conf` must both remove the lower
        // `20-...conf` and keep the `.wh.` marker out of the merged view.
        let p = plan_layer(&[file_wh("etc/rabbitmq/conf.d/.wh.20-x.conf")]);
        assert_eq!(
            p.above_whiteouts,
            vec![
                PathBuf::from("etc/rabbitmq/conf.d/20-x.conf"),
                PathBuf::from("etc/rabbitmq/conf.d/.wh.20-x.conf"),
            ]
        );
        assert!(p.below_opaque.is_empty());
    }

    #[test]
    fn an_opaque_dir_tags_the_directory_below_and_hides_its_marker_above() {
        let p = plan_layer(&[opq("var/lib/app/.wh..wh..opq")]);
        assert_eq!(p.below_opaque, vec![PathBuf::from("var/lib/app")]);
        assert_eq!(
            p.above_whiteouts,
            vec![PathBuf::from("var/lib/app/.wh..wh..opq")]
        );
    }

    #[test]
    fn a_whiteout_at_the_root_opaques_the_layer_root() {
        // `.wh..wh..opq` with no parent dir → the layer root itself is opaque.
        let p = plan_layer(&[opq(".wh..wh..opq")]);
        assert_eq!(p.below_opaque, vec![PathBuf::from("")]);
    }

    #[test]
    fn a_marker_that_escapes_its_layer_is_dropped() {
        // A crafted path must never let a synthesised device land outside the
        // sidecar; `is_confined_rel` is the gate `plan_layer` applies.
        assert!(!is_confined_rel(Path::new("../etc/.wh.passwd")));
        assert!(!is_confined_rel(Path::new("/etc/.wh.passwd")));
        assert!(!is_confined_rel(Path::new("")));
        assert!(is_confined_rel(Path::new("etc/.wh.passwd")));
        let p = plan_layer(&[file_wh("../../.wh.escape"), file_wh("etc/.wh.keep")]);
        assert_eq!(
            p.above_whiteouts,
            vec![PathBuf::from("etc/keep"), PathBuf::from("etc/.wh.keep"),]
        );
    }

    #[test]
    fn walk_finds_markers_in_nested_dirs_and_does_not_descend_into_them() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/.wh.gone"), b"").unwrap();
        std::fs::write(root.join("a/keep"), b"x").unwrap();
        // An opaque marker, and a directory whose NAME starts with `.wh.` (must
        // be recorded, never recursed into).
        std::fs::write(root.join("a/.wh..wh..opq"), b"").unwrap();
        std::fs::create_dir_all(root.join(".wh.weird/child")).unwrap();

        let mut got: Vec<(String, bool)> = walk_whiteouts(root)
            .into_iter()
            .map(|w| (w.rel.to_string_lossy().into_owned(), w.opaque))
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                (".wh.weird".to_string(), false),
                ("a/.wh..wh..opq".to_string(), true),
                ("a/b/.wh.gone".to_string(), false),
            ]
        );
    }

    #[test]
    fn the_whiteout_cache_round_trips_including_spaced_names() {
        let whs = vec![
            file_wh("etc/conf.d/.wh.20 management agent.conf"),
            opq("var/lib/app/.wh..wh..opq"),
        ];
        let d = tempfile::tempdir().unwrap();
        let cache = d.path().join("x.whiteouts");
        write_whiteout_cache(&cache, &whs);
        let text = std::fs::read_to_string(&cache).unwrap();
        let back = parse_whiteout_cache(&text);
        assert_eq!(back.len(), 2);
        assert_eq!(
            back[0].rel,
            PathBuf::from("etc/conf.d/.wh.20 management agent.conf")
        );
        assert!(!back[0].opaque);
        assert_eq!(back[1].rel, PathBuf::from("var/lib/app/.wh..wh..opq"));
        assert!(back[1].opaque);
    }

    #[test]
    fn parse_skips_malformed_lines() {
        let back = parse_whiteout_cache("f etc/.wh.a\ngarbage-no-space\nx etc/.wh.b\no var/lib\n");
        let got: Vec<_> = back
            .iter()
            .map(|w| (w.rel.to_string_lossy().into_owned(), w.opaque))
            .collect();
        assert_eq!(
            got,
            vec![
                ("etc/.wh.a".to_string(), false),
                ("var/lib".to_string(), true)
            ]
        );
    }

    #[test]
    fn layer_whiteouts_prefers_the_cache_over_a_walk() {
        // A written cache is authoritative (keyed by immutable digest): even if
        // it disagrees with what is on disk, the cache wins and no walk happens.
        let d = tempfile::tempdir().unwrap();
        let layer = d.path().join("deadbeef");
        std::fs::create_dir_all(layer.join("etc")).unwrap();
        std::fs::write(layer.join("etc/.wh.ondisk"), b"").unwrap();
        let cache = d.path().join("deadbeef.whiteouts");
        std::fs::write(&cache, "f etc/.wh.cached\n").unwrap();
        let got = layer_whiteouts(&layer);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].rel, PathBuf::from("etc/.wh.cached"));
    }

    #[test]
    fn layer_whiteouts_walks_and_writes_the_cache_when_absent() {
        let d = tempfile::tempdir().unwrap();
        let layer = d.path().join("cafe");
        std::fs::create_dir_all(layer.join("etc")).unwrap();
        std::fs::write(layer.join("etc/.wh.gone"), b"").unwrap();
        let got = layer_whiteouts(&layer);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].rel, PathBuf::from("etc/.wh.gone"));
        // The walk persisted a cache next to the layer for the next mount.
        let cache = d.path().join("cafe.whiteouts");
        assert!(cache.exists(), "walk should have written the cache");
        assert_eq!(std::fs::read_to_string(&cache).unwrap(), "f etc/.wh.gone\n");
    }

    /// Without `userxattr` a user namespace cannot remove a directory of the
    /// image (#1777); in the initial one the `trusted.` marks keep working.
    #[test]
    fn an_overlay_mounted_in_a_user_namespace_keeps_its_marks_in_user_xattrs() {
        assert!(needs_userxattr(false, true));
        assert!(needs_userxattr(true, true));
        assert!(needs_userxattr(true, false));
        assert!(!needs_userxattr(false, false));
    }

    #[test]
    fn a_layer_with_no_whiteouts_leaves_the_stack_and_options_untouched() {
        // Common case: no synthesis, no extra lowerdirs, no `userxattr`.
        let d = tempfile::tempdir().unwrap();
        let base = d.path();
        let layer = base.join("plainlayer");
        std::fs::create_dir_all(layer.join("etc")).unwrap();
        std::fs::write(layer.join("etc/passwd"), b"root:x:0:0:::\n").unwrap();
        let lowers = [layer.to_string_lossy().into_owned()];
        let lower_refs: Vec<&str> = lowers.iter().map(String::as_str).collect();
        let (expanded, userxattr) = build_whiteout_sidecars(base, &lower_refs);
        assert_eq!(expanded, vec![layer.to_string_lossy().into_owned()]);
        assert!(!userxattr);
    }
}

#[cfg(test)]
mod mount_propagation_tests {
    use super::*;

    fn mnt(propagation: Option<&str>) -> Mount {
        Mount {
            source: "/src".into(),
            target: "/dst".into(),
            readonly: false,
            propagation: propagation.map(str::to_string),
            optional: false,
        }
    }

    // ---- per-mount flag selection (ADR-0093) --------------------------------

    #[test]
    fn per_mount_rslave_is_slave_recursive() {
        assert_eq!(
            per_mount_propagation(Some("rslave")),
            MsFlags::MS_SLAVE | MsFlags::MS_REC
        );
        assert_eq!(
            per_mount_propagation(Some("slave")),
            MsFlags::MS_SLAVE | MsFlags::MS_REC
        );
    }

    #[test]
    fn per_mount_rshared_is_shared_recursive() {
        assert_eq!(
            per_mount_propagation(Some("rshared")),
            MsFlags::MS_SHARED | MsFlags::MS_REC
        );
        assert_eq!(
            per_mount_propagation(Some("shared")),
            MsFlags::MS_SHARED | MsFlags::MS_REC
        );
    }

    #[test]
    fn per_mount_none_and_unknown_are_private_recursive() {
        // `None` is pinned `rprivate` ON PURPOSE (not skipped): under the
        // rec-shared root an `rshared` mount forces, an unnamed bind would
        // otherwise inherit sharedness and could leak back to the host.
        assert_eq!(
            per_mount_propagation(None),
            MsFlags::MS_PRIVATE | MsFlags::MS_REC
        );
        assert_eq!(
            per_mount_propagation(Some("rprivate")),
            MsFlags::MS_PRIVATE | MsFlags::MS_REC
        );
        assert_eq!(
            per_mount_propagation(Some("garbage")),
            MsFlags::MS_PRIVATE | MsFlags::MS_REC
        );
    }

    // ---- root propagation selection -----------------------------------------

    #[test]
    fn root_is_private_when_nothing_propagates() {
        assert_eq!(
            root_propagation(&[mnt(None), mnt(Some("rprivate"))]),
            MsFlags::MS_REC | MsFlags::MS_PRIVATE
        );
        assert_eq!(root_propagation(&[]), MsFlags::MS_REC | MsFlags::MS_PRIVATE);
    }

    #[test]
    fn root_is_slave_for_rslave_only() {
        assert_eq!(
            root_propagation(&[mnt(None), mnt(Some("rslave"))]),
            MsFlags::MS_REC | MsFlags::MS_SLAVE
        );
    }

    #[test]
    fn root_propagation_never_returns_shared() {
        // `rshared` is handled OUTSIDE `root_propagation` (the root is left
        // untouched, see `setup_rootfs`/ADR-0093); the function never recursively
        // shares the root, so a stray `rshared` falls to the safe slave arm.
        let r = root_propagation(&[mnt(Some("rshared"))]);
        assert!(!r.contains(MsFlags::MS_SHARED));
        assert_eq!(r, MsFlags::MS_REC | MsFlags::MS_SLAVE);
    }

    // ---- privilege gate -----------------------------------------------------

    #[test]
    fn rshared_allowed_only_privileged_and_rootful() {
        assert!(rshared_allowed(true, false)); // privileged, rootful → yes
        assert!(!rshared_allowed(false, false)); // unprivileged → no
        assert!(!rshared_allowed(true, true)); // rootless → no, even privileged
        assert!(!rshared_allowed(false, true)); // neither → no
    }

    #[test]
    fn is_rshared_matches_both_spellings_only() {
        assert!(mnt(Some("rshared")).is_rshared());
        assert!(mnt(Some("shared")).is_rshared());
        assert!(!mnt(Some("rslave")).is_rshared());
        assert!(!mnt(None).is_rshared());
    }

    // ---- enclosing mount point ----------------------------------------------

    const MI: &str = "\
23 29 0:22 / / rw,relatime shared:1 - ext4 /dev/vda4 rw
25 23 0:25 / /run rw,nosuid,nodev shared:5 - tmpfs tmpfs rw
48 25 0:40 / /run/dlx rw,relatime shared:9 - tmpfs tmpfs rw
30 23 0:26 / /sys rw,nosuid shared:7 - sysfs sysfs rw";

    #[test]
    fn enclosing_picks_the_longest_containing_mount() {
        // The overlay lives under /run/dlx → that is the enclosing mount, not
        // /run or /.
        assert_eq!(
            enclosing_mount_point_from(MI, "/run/dlx/containers/abc/merged").as_deref(),
            Some("/run/dlx")
        );
    }

    #[test]
    fn enclosing_matches_on_component_boundary_only() {
        // `/run` must not be chosen for `/running` (not a path-component prefix);
        // falls back to `/`.
        assert_eq!(
            enclosing_mount_point_from(MI, "/running/x").as_deref(),
            Some("/")
        );
        // An exact mount point is its own enclosing mount.
        assert_eq!(
            enclosing_mount_point_from(MI, "/run").as_deref(),
            Some("/run")
        );
        // Nothing at all (no root line) → None.
        assert_eq!(enclosing_mount_point_from("", "/run/dlx/x"), None);
    }
}

#[cfg(test)]
mod pidfd_tests {
    use super::pidfd_open;

    /// KRN-0002: a pidfd pins the PROCESS, not the number. After the child is
    /// reaped (its pid is free to be recycled), a signal through the pidfd must
    /// fail with ESRCH — never reach whatever took the number. This is the
    /// anti-reuse guarantee that `send_signal` now relies on.
    #[test]
    fn a_pidfd_to_a_reaped_process_refuses_the_signal() {
        use std::os::fd::AsRawFd as _;
        let mut child = std::process::Command::new("sleep")
            .arg("100")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as i32;
        let fd = pidfd_open(pid).expect("pidfd_open on a live child");
        // While alive, signal 0 through the pidfd succeeds (process is reachable).
        // SAFETY: `fd` is a live pidfd from `pidfd_open` above; signal 0 sends
        // nothing and a null `siginfo` is valid for `pidfd_send_signal`.
        let alive = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                0,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        assert_eq!(alive, 0, "a live process must be reachable via its pidfd");
        child.kill().expect("kill");
        child.wait().expect("reap"); // pid number is now free to recycle
                                     // SAFETY: same call as above; `fd` is still an owned pidfd (the now-reaped
                                     // process's), signal 0 sends nothing and a null `siginfo` is valid.
        let r = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                0,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        assert_ne!(r, 0, "a reaped process must NOT be reachable via its pidfd");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH),
            "the refusal must be ESRCH (gone), not a signal to a recycled pid"
        );
    }
}

#[cfg(test)]
mod memory_floor_tests {
    use super::{check_memory_floor, refuse_limit_below_usage};

    #[test]
    fn a_ceiling_nothing_can_run_under_is_refused() {
        for tiny in ["1", "5M", "5Mi", "6291455"] {
            let e = check_memory_floor(tiny).unwrap_err();
            assert_eq!(e.number(), 1102, "{tiny}");
        }
        for fine in ["6M", "6291456", "64Mi", "1G", "max"] {
            assert!(check_memory_floor(fine).is_ok(), "{fine}");
        }
    }

    #[test]
    fn a_live_ceiling_below_what_the_processes_hold_is_refused() {
        let stat = "anon 20971520\nfile 90000000\n";
        assert!(refuse_limit_below_usage("16M", stat).is_err());
        // The page cache is not counted: it is reclaimed, nothing is killed.
        assert!(refuse_limit_below_usage("32M", stat).is_ok());
        assert!(refuse_limit_below_usage("max", stat).is_ok());
        assert!(refuse_limit_below_usage("16M", "").is_ok());
    }
}
