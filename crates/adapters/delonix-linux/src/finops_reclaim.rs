//! Giving an idle workload's share back to the pool, and giving it back to the
//! workload the moment it works again (ADR-0129 D4).
//!
//! This is `regulate.rs` pointed the other way. Same two SOFT knobs, same
//! memo-backed restore, same daemonless one-shot pass — and two inversions:
//!
//! | | `regulate` | here |
//! |---|---|---|
//! | trigger | the HOST is stalling | this WORKLOAD is idle |
//! | objective | protect the neighbour | return the share to the pool |
//! | evidence | the last sixty seconds | an hour of ledger (ADR-0129 F2) |
//!
//! **Only the soft knobs, and that is what makes automating this acceptable.**
//! `cpu.weight` is a SHARE: an idle workload that wakes on an uncontended host
//! still gets the whole machine, so the worst case of a wrong idle verdict is
//! fair scheduling. `memory.high` reclaims page cache and *slows*; it never
//! kills. `memory.max` and the `cpus` ceiling are not touched here, ever.
//!
//! **The one act that is not soft needs the workload's own consent.** Since
//! F5b a workload may carry an activation endpoint, and since F5c the pass may
//! STOP one that does — which hands back the whole resident set and ends its
//! processes. That is only acceptable because the endpoint is a promise that
//! the first packet starts it again: a workload WITHOUT one is never stopped,
//! however idle the ledger says it is (see [`plan_hibernation`]).
//!
//! **Slow in, fast out.** A squeeze needs an hour of evidence
//! ([`crate::finops_advice`]'s `DLX-FIN-006`); a release needs ONE interval of
//! work. That asymmetry is deliberate and is the same shape as the regulator's
//! two-threshold hysteresis: being wrong about idleness must cost a moment of
//! fair scheduling, never a slow workload that nobody notices for an hour.
//!
//! And the mechanism does not hide its own signal: squeezing `cpu.weight`
//! changes a SHARE, not consumption, so the ledger keeps reading the same
//! core-seconds and the next pass can still see the workload wake up.
//!
//! # The arbiter, and the defect it exists for
//!
//! Both passes write the same two cgroup files, and leaving that uncoordinated
//! has a concrete, nameable defect: [`crate::regulate::apply`] memoises *the
//! value it found* as the original. If a FinOps squeeze got there first, the
//! regulator records the SQUEEZED weight as the original, and its own restore
//! then returns the workload to the squeezed value — permanently, because the
//! FinOps claim is gone by then and nothing remembers the real one.
//!
//! Four rules, and `regulator_never_memoises_a_squeezed_value` proves the one
//! that matters:
//!
//! 1. claims live in `<root>/finops/claims/`, NEVER in `<root>/regulate/`;
//! 2. FinOps refuses a knob the regulator already holds;
//! 3. when the regulator wants a knob FinOps holds, **FinOps restores first and
//!    the regulator acts on the restored value** — contention is the
//!    higher-stakes objective, and a ceiling that protects a neighbour outranks
//!    one that saves capacity;
//! 4. a claim whose workload is gone is swept, as `forget_gone` already does.

use crate::regulate::{
    Action, Knob, Workload, DEFAULT_WEIGHT, MEMORY_FLOOR_BYTES, MEMORY_NO_LIMIT,
};

/// What an idle workload's `cpu.weight` is cut to, as a share of the kernel
/// default. A tenth, not a half: the regulator halves because it is bargaining
/// between two workloads that both want the CPU, while this one has an hour of
/// evidence that nobody wants it.
pub const IDLE_WEIGHT: u64 = DEFAULT_WEIGHT / 10;

/// `memory.high` for an idle workload, as a share of what it is holding now.
/// Above 100 on purpose: the resident set stays, and the workload pays only to
/// GROW — which is the whole point of `high` over `max`.
pub const IDLE_MEMORY_PCT: u64 = 110;

/// One workload as the reclaim pass sees it: the regulator's live view of its
/// knobs, plus the two verdicts the ledger supports.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The live knob values, read exactly as the regulator reads them.
    pub workload: Workload,
    /// An hour of ledger says it is idle (`DLX-FIN-006`). Slow in.
    pub idle_over_the_window: bool,
    /// The most recent interval shows work. Fast out.
    pub working_now: bool,
    /// `-m`/`--memory` in bytes, so a squeeze can be kept under it. `None` = no
    /// ceiling declared, and then the squeeze is bounded by the resident set
    /// alone.
    pub declared_memory: Option<u64>,
    /// The public endpoint an activation socket holds for this workload
    /// (ADR-0129 F5b), or `None` — and `None` is the answer that matters: it
    /// means nothing would start this workload again, so nothing may stop it.
    pub activation_public: Option<String>,
    /// Clients connected to it right now ([`inbound_connections`]). `None` =
    /// could not be read, or not looked at because it never opted in; neither
    /// lets the pass stop it.
    pub inbound_connections: Option<usize>,
    /// Why a workload that looks idle is not being treated as one. `None` =
    /// nothing to explain.
    pub kept_awake_by: Option<KeptAwake>,
}

/// What stands between a workload that looks idle and being treated as one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptAwake {
    /// Its newest sample is too old: the meter is probably not running.
    StaleLedger,
    /// Quiet on the CPU, but its accelerator is working or cannot be read.
    Accelerator,
    /// Idle over the window, with a client connected right now.
    ClientConnected,
    /// Idle over the window, and its connections cannot be read.
    ConnectionsUnread,
    /// Idle itself, but another member of its pod is not, and a pod sleeps whole.
    PodMember,
}

impl KeptAwake {
    /// The stable word a JSON reader gets.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StaleLedger => "stale-ledger",
            Self::Accelerator => "accelerator",
            Self::ClientConnected => "client-connected",
            Self::ConnectionsUnread => "connections-unread",
            Self::PodMember => "pod-member",
        }
    }
}

/// Every running container as the reclaim pass sees it.
///
/// The CLI's `--reclaim` and the engine's `finops_recommend` both call this.
/// Each used to assemble its own list, and two copies of the rule that decides
/// what gets STOPPED is one copy too many.
pub fn candidates(
    state_root: &std::path::Path,
    running: &[delonix_compute::Container],
    windows: &[crate::finops_advice::WorkloadWindow],
    now_unix: u64,
) -> Vec<Candidate> {
    let pods = armed_pods(running);
    // A ZERO window: the regulator samples for a second because it ranks
    // workloads by CPU share. Reclaim ranks nothing; it needs the live knob
    // values, and its verdict comes from the ledger.
    let mut out: Vec<Candidate> = crate::regulate::sample(running, std::time::Duration::ZERO)
        .into_iter()
        .map(|mut w| {
            w.original_weight = crate::regulate::recorded_original(state_root, &w.id);
            w.memory_regulated = crate::regulate::memory_is_regulated(state_root, &w.id);
            let container = running.iter().find(|c| c.id == w.id);
            let window = windows.iter().find(|x| x.id == w.id);
            // THE opt-in, read from the record and from nowhere else (F5b).
            let activation = container.and_then(|c| c.activation_public.clone());
            let in_armed_pod = pods.iter().any(|p| p.members.contains(&w.id));
            judge(w, window, activation, in_armed_pod, now_unix, || {
                let c = container?;
                let pid = c.pid?;
                crate::safe_to_signal(pid, c.pid_starttime)
                    .then(|| inbound_connections(pid))
                    .flatten()
            })
        })
        .collect();
    explain_pod_members(&mut out, &pods);
    out
}

/// A pod whose published ports are held by activation sockets, as the pass sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmedPod {
    pub name: String,
    /// Its RUNNING members, last declared first: the order they are stopped in, so
    /// the one holding the shared namespaces goes last.
    pub members: Vec<String>,
    /// Every endpoint whose first packet wakes it.
    pub publics: Vec<String>,
}

/// The armed pods among the running containers. PURE.
///
/// One armed member arms the pod. A member that is not running is simply not here:
/// it holds nothing to give back, and one that finished its work is not a reason to
/// keep the others up.
pub fn armed_pods(running: &[delonix_compute::Container]) -> Vec<ArmedPod> {
    use delonix_compute::pod::{POD_INDEX_LABEL, POD_LABEL};
    let mut by_pod: std::collections::BTreeMap<&str, Vec<&delonix_compute::Container>> =
        Default::default();
    for c in running {
        if let Some(pod) = c.labels.get(POD_LABEL) {
            by_pod.entry(pod).or_default().push(c);
        }
    }
    by_pod
        .into_iter()
        .filter_map(|(name, mut members)| {
            let publics: Vec<String> = members
                .iter()
                .flat_map(|c| c.pod_activation.iter().map(|p| p.public.clone()))
                .collect();
            if publics.is_empty() {
                return None;
            }
            members.sort_by_key(|c| {
                let index = c.labels.get(POD_INDEX_LABEL).and_then(|i| i.parse().ok());
                (index.unwrap_or(u32::MAX), c.name.clone())
            });
            Some(ArmedPod {
                name: name.to_string(),
                members: members.iter().rev().map(|c| c.id.clone()).collect(),
                publics,
            })
        })
        .collect()
}

/// May this one be stopped, on the evidence? The opt-in is asked elsewhere.
///
/// The same evidence a squeeze needs, and the same fast out: an hour of ledger to go
/// to sleep, one interval of work to be left alone. Stopping is the heavier act, so
/// it never gets the weaker test. And one test the squeeze does not need, because a
/// squeeze cuts nobody off: no client may be connected. Unreadable counts as
/// connected.
fn may_sleep(c: &Candidate) -> bool {
    c.idle_over_the_window && !c.working_now && c.inbound_connections == Some(0)
}

/// Says so when a member would sleep and its pod does not let it.
fn explain_pod_members(candidates: &mut [Candidate], pods: &[ArmedPod]) {
    for pod in pods {
        let ready = |id: &String| {
            candidates
                .iter()
                .any(|c| &c.workload.id == id && may_sleep(c))
        };
        if pod.members.iter().all(ready) {
            continue;
        }
        for c in candidates.iter_mut() {
            if pod.members.contains(&c.workload.id) && may_sleep(c) {
                c.kept_awake_by = Some(KeptAwake::PodMember);
            }
        }
    }
}

/// One workload's verdict. `inbound` is only called for a workload the pass
/// could stop: every other one would have its connections read for nothing.
fn judge(
    workload: Workload,
    window: Option<&crate::finops_advice::WorkloadWindow>,
    activation_public: Option<String>,
    in_armed_pod: bool,
    now_unix: u64,
    inbound: impl FnOnce() -> Option<usize>,
) -> Candidate {
    let earned = window.is_some_and(|x| x.idle_stretch().earns_a_verdict());
    let stale = window.is_some_and(|x| x.is_stale(now_unix));
    let idle = earned && !stale;
    let stoppable = idle && (in_armed_pod || activation_public.is_some());
    let inbound_connections = if stoppable { inbound() } else { None };
    let kept_awake_by = if stale {
        Some(KeptAwake::StaleLedger)
    } else if window.is_some_and(|x| x.only_the_accelerator_keeps_it_awake()) {
        Some(KeptAwake::Accelerator)
    } else if stoppable {
        match inbound_connections {
            Some(0) => None,
            Some(_) => Some(KeptAwake::ClientConnected),
            None => Some(KeptAwake::ConnectionsUnread),
        }
    } else {
        None
    };
    Candidate {
        idle_over_the_window: idle,
        working_now: window.is_some_and(|x| x.working_now()),
        declared_memory: window.and_then(|x| x.declared_memory),
        activation_public,
        inbound_connections,
        kept_awake_by,
        workload,
    }
}

/// How many clients are connected to a process's network namespace right now, or
/// `None` when that cannot be read.
///
/// A websocket or a database session can sit for hours without using CPU, and
/// stopping its server cuts it. Connections the workload itself OPENED are not
/// counted: a server with a pool to its database would otherwise never sleep.
pub fn inbound_connections(pid: i32) -> Option<usize> {
    let v4 = std::fs::read_to_string(format!("/proc/{pid}/net/tcp")).ok()?;
    // Absent on a kernel without IPv6, where there is nothing to miss.
    let v6 = std::fs::read_to_string(format!("/proc/{pid}/net/tcp6")).unwrap_or_default();
    Some(count_inbound(&v4, &v6))
}

/// Established connections whose LOCAL port has a listener. Both tables are read
/// together because a dual-stack listener lives in `tcp6` alone.
///
/// A loopback peer is not a client: it is the workload talking to itself, or its
/// own health probe.
fn count_inbound(v4: &str, v6: &str) -> usize {
    const ESTABLISHED: &str = "01";
    const LISTEN: &str = "0A";
    let rows: Vec<(&str, &str, &str)> = [v4, v6]
        .iter()
        .flat_map(|t| t.lines().skip(1))
        .filter_map(|l| {
            let mut f = l.split_whitespace().skip(1);
            let (_, port) = f.next()?.split_once(':')?;
            let (peer, _) = f.next()?.split_once(':')?;
            Some((port, peer, f.next()?))
        })
        .collect();
    let listening: std::collections::BTreeSet<&str> = rows
        .iter()
        .filter(|(_, _, st)| *st == LISTEN)
        .map(|(port, _, _)| *port)
        .collect();
    rows.iter()
        .filter(|(port, peer, st)| {
            *st == ESTABLISHED && listening.contains(port) && !is_loopback(peer)
        })
        .count()
}

/// `/proc/net/tcp` prints each 32-bit word of an address in host order, which on
/// the little-endian machines this engine runs on puts the first octet last.
fn is_loopback(peer: &str) -> bool {
    const V6: &str = "00000000000000000000000001000000";
    const V4_MAPPED: &str = "0000000000000000FFFF0000";
    peer == V6
        || peer
            .strip_prefix(V4_MAPPED)
            .unwrap_or(peer)
            .strip_suffix("7F")
            .is_some_and(|a| a.len() == 6)
}

/// One workload the pass would STOP, because it opted in and has been idle.
///
/// Deliberately NOT a [`Action`]: both of that enum's variants turn a SOFT
/// knob, which is what makes an automatic decision acceptable at all (see
/// `regulate::Knob`). A stop ends processes and hands back the whole resident
/// set, so it travels in its own type, is planned by its own function, and is
/// carried out by the CLI through the ordinary `container stop` — the one place
/// that marks the desired state so a `--restart` supervisor does not resurrect
/// what FinOps just put to sleep.
#[derive(Debug, Clone, PartialEq)]
pub struct Hibernation {
    /// The container's id, or the POD'S NAME when `is_pod`: a pod has no id.
    pub id: String,
    pub name: String,
    pub is_pod: bool,
    /// Every container to stop, in order, with what each one gives back.
    pub members: Vec<(String, u64)>,
    /// The public endpoint whose socket will start it again. Carried so the
    /// report can NAME what wakes it: a stop with nothing to undo it is not a
    /// saving, it is an outage.
    pub public: String,
    /// `memory.current` at the moment of the decision — what the stop gives
    /// back. The RESIDENT SET, never the declared ceiling, which was never held
    /// (measured in the F5 spike).
    pub gives_back: u64,
    pub reason: String,
}

/// Which opted-in workloads the pass would stop.
///
/// PURE, and it reads no claim directory, because a stop leaves nothing to
/// remember: the socket unit is what brings the workload back, and the next
/// pass simply does not see a workload that is no longer running. That is also
/// why there is no «release» half here — the activation IS the release, and it
/// is somebody else's event.
///
/// The opt-in is the only gate that is not about evidence: a workload with no
/// activation endpoint is never stopped, however idle the ledger says it is.
///
/// A POD is planned as one unit (ADR-0150 D1): every running member has to pass, and
/// one that does not keeps all of them up. Half a pod asleep would be a service that
/// answers and does not work.
pub fn plan_hibernation(candidates: &[Candidate], pods: &[ArmedPod]) -> Vec<Hibernation> {
    let mut out: Vec<Hibernation> = candidates
        .iter()
        .filter_map(|c| {
            let public = c.activation_public.clone()?;
            if !may_sleep(c) {
                return None;
            }
            Some(Hibernation {
                id: c.workload.id.clone(),
                name: c.workload.name.clone(),
                is_pod: false,
                members: vec![(c.workload.id.clone(), c.workload.memory_current)],
                gives_back: c.workload.memory_current,
                reason: format!(
                    "idle over the measured window and activated at {public}: stopping it hands \
                     back its whole resident set, and the first packet on that endpoint starts \
                     it again"
                ),
                public,
            })
        })
        .collect();
    out.extend(pods.iter().filter_map(|p| {
        let members = p
            .members
            .iter()
            .map(|id| {
                candidates
                    .iter()
                    .find(|c| &c.workload.id == id)
                    .filter(|c| may_sleep(c))
                    .map(|c| (id.clone(), c.workload.memory_current))
            })
            .collect::<Option<Vec<_>>>()?;
        let public = p.publics.join(", ");
        Some(Hibernation {
            id: p.name.clone(),
            name: p.name.clone(),
            is_pod: true,
            gives_back: members.iter().map(|(_, b)| b).sum(),
            members,
            reason: format!(
                "every running member idle over the measured window and the pod activated at \
                 {public}: stopping it hands back all their resident sets, and the first packet \
                 on any of those endpoints starts it again"
            ),
            public,
        })
    }));
    out
}

/// Where FinOps remembers what it displaced — its own directory, never the
/// regulator's. One file per (workload, knob), for the reason the regulator
/// gives: a workload can be claimed on CPU and on memory at once, and one file
/// would make the second claim erase the first.
fn claim(state_root: &std::path::Path, id: &str, knob: Knob) -> std::path::PathBuf {
    let name = match knob {
        Knob::CpuWeight => id.to_string(),
        Knob::MemoryHigh => format!("{id}.memory"),
    };
    state_root.join("finops").join("claims").join(name)
}

/// The weight this workload had before FinOps squeezed it, if FinOps did.
pub fn claimed_original(state_root: &std::path::Path, id: &str) -> Option<u64> {
    std::fs::read_to_string(claim(state_root, id, Knob::CpuWeight))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// `true` if FinOps is the one holding this workload's `memory.high`. Like the
/// regulator, the VALUE is not recorded: restoring means writing `max`, the
/// kernel default, which cannot be anybody else's setting to clobber.
pub fn memory_is_claimed(state_root: &std::path::Path, id: &str) -> bool {
    claim(state_root, id, Knob::MemoryHigh).exists()
}

/// Does FinOps hold this knob?
pub fn holds(state_root: &std::path::Path, id: &str, knob: Knob) -> bool {
    match knob {
        Knob::CpuWeight => claimed_original(state_root, id).is_some(),
        Knob::MemoryHigh => memory_is_claimed(state_root, id),
    }
}

/// Does the REGULATOR hold it? Rule 2: FinOps never writes over a knob the
/// regulator is holding, because the regulator is holding it to protect
/// somebody else.
pub fn regulator_holds(state_root: &std::path::Path, id: &str, knob: Knob) -> bool {
    match knob {
        Knob::CpuWeight => crate::regulate::recorded_original(state_root, id).is_some(),
        Knob::MemoryHigh => crate::regulate::memory_is_regulated(state_root, id),
    }
}

/// What the reclaim pass would do. Pure except for reading the two claim
/// directories, which is what "who holds this knob" means.
///
/// Releases are not rationed and come first: undoing is always safe, and a
/// workload that woke up must not wait behind a squeeze.
pub fn plan(state_root: &std::path::Path, candidates: &[Candidate]) -> Vec<Action> {
    let mut out = Vec::new();

    for c in candidates {
        let w = &c.workload;
        // --- fast out ------------------------------------------------------
        if c.working_now || !c.idle_over_the_window {
            if let Some(original) = claimed_original(state_root, &w.id) {
                if w.cpu_weight != original {
                    out.push(Action::Restore {
                        id: w.id.clone(),
                        name: w.name.clone(),
                        knob: Knob::CpuWeight,
                        to: original,
                        reason: reason_for_release(c),
                    });
                }
            }
            if memory_is_claimed(state_root, &w.id) && w.memory_high.is_some() {
                out.push(Action::Restore {
                    id: w.id.clone(),
                    name: w.name.clone(),
                    knob: Knob::MemoryHigh,
                    to: MEMORY_NO_LIMIT,
                    reason: reason_for_release(c),
                });
            }
            continue;
        }

        // --- slow in -------------------------------------------------------
        if !holds(state_root, &w.id, Knob::CpuWeight)
            && !regulator_holds(state_root, &w.id, Knob::CpuWeight)
            && w.cpu_weight > IDLE_WEIGHT
        {
            out.push(Action::Throttle {
                id: w.id.clone(),
                name: w.name.clone(),
                knob: Knob::CpuWeight,
                from: w.cpu_weight,
                to: IDLE_WEIGHT,
                reason: "idle over the measured window: its cpu share goes back to the pool, and \
                         a share is all it is — on an uncontended host it still gets the whole \
                         machine"
                    .to_string(),
            });
        }

        if !holds(state_root, &w.id, Knob::MemoryHigh)
            && !regulator_holds(state_root, &w.id, Knob::MemoryHigh)
            && w.memory_high.is_none()
        {
            if let Some(to) = idle_memory_high(w.memory_current, c.declared_memory) {
                out.push(Action::Throttle {
                    id: w.id.clone(),
                    name: w.name.clone(),
                    knob: Knob::MemoryHigh,
                    // `max`, NOT the resident set — the guard above is
                    // `memory_high.is_none()`, so there is no ceiling here and
                    // this squeeze CREATES one. Printing the resident set
                    // instead read «memory.high 28.4 MiB → 128.0 MiB» on the
                    // first live dry run, which says a ceiling was lowered when
                    // one was raised from nothing. It is also what the claim
                    // file records, and a claim that says «it was 28.4 MiB» is
                    // a claim nobody could act on.
                    from: MEMORY_NO_LIMIT,
                    to,
                    reason: "idle over the measured window: memory.high above its resident set, \
                             so it keeps what it holds and pays only to grow"
                        .to_string(),
                });
            }
        }
    }

    out
}

fn reason_for_release(c: &Candidate) -> String {
    if c.working_now {
        "working again: one interval of work releases what an hour of idleness claimed".to_string()
    } else {
        "no longer idle over the measured window".to_string()
    }
}

/// `memory.high` for an idle workload, or `None` when there is nothing safe to
/// write.
///
/// Three bounds, and all three are refusals rather than clamps that would make
/// a nonsense value look like a decision:
/// - never below [`MEMORY_FLOOR_BYTES`], the same floor the regulator keeps;
/// - never at or above the declared `memory_max`, because a `high` there
///   throttles nothing and only looks like a claim;
/// - never below what the workload is already holding — that would be reclaim
///   on a workload nobody said was a problem.
fn idle_memory_high(resident: u64, declared: Option<u64>) -> Option<u64> {
    let want = (resident / 100)
        .saturating_mul(IDLE_MEMORY_PCT)
        .max(MEMORY_FLOOR_BYTES);
    if want < resident {
        return None;
    }
    match declared {
        Some(max) if want >= max => None,
        _ => Some(want),
    }
}

/// **Rule 3.** Every claim FinOps holds on these workloads, as a release — so
/// the regulator reads a true value and cannot memoise a squeezed one.
///
/// The caller fires this only when the host is actually at the high-water mark,
/// which is the only moment the regulator WRITES a throttle and therefore the
/// only moment the defect can happen. On a calm host releasing everything would
/// undo the whole point of the pass, every tick.
pub fn yield_to_regulator(state_root: &std::path::Path, workloads: &[Workload]) -> Vec<Action> {
    let mut out = Vec::new();
    for w in workloads {
        if let Some(original) = claimed_original(state_root, &w.id) {
            out.push(Action::Restore {
                id: w.id.clone(),
                name: w.name.clone(),
                knob: Knob::CpuWeight,
                to: original,
                reason: "the host is contended and the regulator wants this knob: FinOps gives it \
                         back first, so the value the regulator reads is the real one"
                    .to_string(),
            });
        }
        if memory_is_claimed(state_root, &w.id) {
            out.push(Action::Restore {
                id: w.id.clone(),
                name: w.name.clone(),
                knob: Knob::MemoryHigh,
                to: MEMORY_NO_LIMIT,
                reason: "the host is contended and the regulator wants this knob: FinOps gives it \
                         back first"
                    .to_string(),
            });
        }
    }
    out
}

/// Every claim on one workload, as a release. The entry point for an
/// engine-mediated event — a `start`, an `exec`, a backend becoming ready —
/// which must not wait for the next timer pass.
pub fn release_all(state_root: &std::path::Path, w: &Workload, why: &str) -> Vec<Action> {
    let mut out = Vec::new();
    if let Some(original) = claimed_original(state_root, &w.id) {
        out.push(Action::Restore {
            id: w.id.clone(),
            name: w.name.clone(),
            knob: Knob::CpuWeight,
            to: original,
            reason: why.to_string(),
        });
    }
    if memory_is_claimed(state_root, &w.id) {
        out.push(Action::Restore {
            id: w.id.clone(),
            name: w.name.clone(),
            knob: Knob::MemoryHigh,
            to: MEMORY_NO_LIMIT,
            reason: why.to_string(),
        });
    }
    out
}

/// Carries out one action and keeps the claim in step. Written BEFORE the
/// squeeze and removed AFTER the release, for the reason the regulator gives:
/// if the process dies between the two, the worst case is a claim on a workload
/// at its original value — which the planner reads as nothing to do — never a
/// squeezed workload nobody remembers having touched.
pub fn apply(state_root: &std::path::Path, w: &Workload, action: &Action) -> std::io::Result<()> {
    let knob = action.knob();
    let path = format!("{}/{}", w.cgroup, knob.file());
    match action {
        Action::Throttle { from, to, .. } => {
            let dir = state_root.join("finops").join("claims");
            std::fs::create_dir_all(&dir)?;
            let c = claim(state_root, &w.id, knob);
            if !c.exists() {
                std::fs::write(c, from.to_string())?;
            }
            std::fs::write(path, to.to_string())
        }
        Action::Restore { to, .. } => {
            let value = if *to == MEMORY_NO_LIMIT {
                "max".to_string()
            } else {
                to.to_string()
            };
            std::fs::write(path, value)?;
            match std::fs::remove_file(claim(state_root, &w.id, knob)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        }
    }
}

/// Drops every claim on one workload WITHOUT turning a knob — for the one
/// event where restoring would be wrong: a `start`.
///
/// A container that starts gets a NEW cgroup, carrying the kernel's defaults.
/// There is no squeezed value there to undo, and the claim left over from the
/// previous incarnation describes a directory that no longer exists. Writing to
/// it would fail; believing it would make the next pass think the workload is
/// already held. So the claim is forgotten and nothing is written.
pub fn forget_one(state_root: &std::path::Path, id: &str) -> usize {
    [Knob::CpuWeight, Knob::MemoryHigh]
        .into_iter()
        .filter(|k| std::fs::remove_file(claim(state_root, id, *k)).is_ok())
        .count()
}

/// **Rule 4.** A claim whose workload no longer exists is a claim on nothing.
pub fn forget_gone(state_root: &std::path::Path, live_ids: &[String]) -> usize {
    let dir = state_root.join("finops").join("claims");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.split('.').next().unwrap_or(&name).to_string();
            !live_ids.contains(&id) && std::fs::remove_file(e.path()).is_ok()
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regulate;

    /// A workload with a REAL cgroup directory, so `apply` writes files a test
    /// can read back. The knob files start at the kernel defaults.
    fn fake(dir: &std::path::Path, name: &str, weight: u64, resident: u64) -> Workload {
        let cg = dir.join(format!("dlx-{name}"));
        std::fs::create_dir_all(&cg).unwrap();
        std::fs::write(cg.join("cpu.weight"), weight.to_string()).unwrap();
        std::fs::write(cg.join("memory.high"), "max").unwrap();
        Workload {
            id: format!("id-{name}"),
            name: name.into(),
            cgroup: cg.to_string_lossy().into_owned(),
            cpu_weight: weight,
            cpu_share_pct: 0.0,
            original_weight: None,
            memory_current: resident,
            memory_high: None,
            memory_regulated: false,
        }
    }

    fn knob_file(w: &Workload, knob: Knob) -> String {
        std::fs::read_to_string(format!("{}/{}", w.cgroup, knob.file()))
            .unwrap()
            .trim()
            .to_string()
    }

    fn idle(w: Workload, declared: Option<u64>) -> Candidate {
        Candidate {
            workload: w,
            idle_over_the_window: true,
            working_now: false,
            declared_memory: declared,
            activation_public: None,
            inbound_connections: Some(0),
            kept_awake_by: None,
        }
    }

    /// **The gate ADR-0129 F3 names**, in both directions: the defect is shown
    /// to be real, and then shown to be closed.
    ///
    /// Without the arbiter the regulator memoises the value it FINDS. If a
    /// FinOps squeeze got there first, that value is the squeezed one, and the
    /// regulator's own restore then pins the workload to it forever — the
    /// FinOps claim is gone by then and nothing remembers the real weight.
    #[test]
    fn regulator_never_memoises_a_squeezed_value() {
        // --- the defect, reproduced ----------------------------------------
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let mut w = fake(tmp.path(), "api", 100, 0);

        // FinOps squeezes an idle workload: 100 -> 10, claim remembers 100.
        let squeeze = plan(&root, &[idle(w.clone(), None)]);
        let cpu = squeeze
            .iter()
            .find(|a| a.knob() == Knob::CpuWeight)
            .expect("a squeeze");
        apply(&root, &w, cpu).unwrap();
        assert_eq!(knob_file(&w, Knob::CpuWeight), "10");
        assert_eq!(claimed_original(&root, &w.id), Some(100));

        // The host now stalls, and the regulator plans from what it SEES.
        w.cpu_weight = 10;
        w.cpu_share_pct = 90.0;
        let naive = regulate::plan_cpu(80.0, 80.0, std::slice::from_ref(&w), 1);
        // `expect`, not `if let`: a counterfactual that silently skips itself
        // when the plan comes back empty is a test that proves nothing the day
        // the planner changes.
        let action = naive.first().expect("the regulator wants this knob");
        regulate::apply(&root, &w, action).unwrap();
        assert_eq!(
            regulate::recorded_original(&root, &w.id),
            Some(10),
            "this IS the defect: the regulator banked the squeezed value as the original"
        );

        // --- the arbiter, on a clean host -----------------------------------
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let mut w = fake(tmp.path(), "api", 100, 0);

        let squeeze = plan(&root, &[idle(w.clone(), None)]);
        for a in &squeeze {
            apply(&root, &w, a).unwrap();
        }
        w.cpu_weight = 10;
        w.memory_high = Some(MEMORY_FLOOR_BYTES);

        // Rule 3: before the regulator reads anything, FinOps gives the knobs
        // back.
        let yielded = yield_to_regulator(&root, std::slice::from_ref(&w));
        assert_eq!(yielded.len(), 2, "cpu and memory were both claimed");
        for a in &yielded {
            apply(&root, &w, a).unwrap();
        }
        assert_eq!(knob_file(&w, Knob::CpuWeight), "100");
        assert_eq!(knob_file(&w, Knob::MemoryHigh), "max");
        assert_eq!(claimed_original(&root, &w.id), None, "the claim is gone");
        assert!(!memory_is_claimed(&root, &w.id));

        // The regulator now acts on the RESTORED value.
        w.cpu_weight = 100;
        w.cpu_share_pct = 90.0;
        let plan_now = regulate::plan_cpu(80.0, 80.0, std::slice::from_ref(&w), 1);
        let action = plan_now.first().expect("a throttle");
        regulate::apply(&root, &w, action).unwrap();
        assert_eq!(
            regulate::recorded_original(&root, &w.id),
            Some(100),
            "the regulator banked the REAL original"
        );
        assert_eq!(knob_file(&w, Knob::CpuWeight), "50");

        // And its own restore puts the workload back where it really was.
        w.cpu_weight = 50;
        w.original_weight = regulate::recorded_original(&root, &w.id);
        let restore = regulate::plan_cpu(0.0, 0.0, std::slice::from_ref(&w), 1);
        regulate::apply(&root, &w, restore.first().expect("a restore")).unwrap();
        assert_eq!(knob_file(&w, Knob::CpuWeight), "100");
    }

    /// **Rule 1.** A FinOps claim must never be written where the regulator
    /// looks for its own memo, or each pass would read the other's as its own.
    #[test]
    fn a_claim_never_lands_in_the_regulators_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let w = fake(tmp.path(), "api", 100, 0);
        for a in plan(&root, &[idle(w.clone(), None)]) {
            apply(&root, &w, &a).unwrap();
        }
        assert!(root.join("finops/claims").join(&w.id).exists());
        assert!(!root.join("regulate").join(&w.id).exists());
        assert_eq!(regulate::recorded_original(&root, &w.id), None);
        assert!(!regulate::memory_is_regulated(&root, &w.id));
    }

    /// **Rule 2.** The regulator holds that knob to protect somebody else.
    #[test]
    fn finops_refuses_a_knob_the_regulator_already_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let w = fake(tmp.path(), "api", 50, 0);

        std::fs::create_dir_all(root.join("regulate")).unwrap();
        std::fs::write(root.join("regulate").join(&w.id), "100").unwrap();
        assert!(regulator_holds(&root, &w.id, Knob::CpuWeight));

        let actions = plan(&root, &[idle(w.clone(), None)]);
        assert!(
            !actions.iter().any(|a| a.knob() == Knob::CpuWeight),
            "{actions:?}"
        );
        // …and the memory knob, which the regulator does NOT hold, is still
        // available: the refusal is per knob, not per workload.
        assert!(actions.iter().any(|a| a.knob() == Knob::MemoryHigh));
    }

    /// Slow in: an hour of evidence, or nothing.
    #[test]
    fn no_squeeze_without_the_window_that_earns_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let w = fake(tmp.path(), "api", 100, 0);
        let unproven = Candidate {
            workload: w,
            idle_over_the_window: false,
            working_now: false,
            declared_memory: None,
            activation_public: None,
            inbound_connections: Some(0),
            kept_awake_by: None,
        };
        assert!(plan(&root, &[unproven]).is_empty());
    }

    /// Fast out: ONE interval of work gives back what an hour of idleness
    /// claimed, and it says so.
    #[test]
    fn one_interval_of_work_releases_both_knobs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let mut w = fake(tmp.path(), "api", 100, 0);
        for a in plan(&root, &[idle(w.clone(), None)]) {
            apply(&root, &w, &a).unwrap();
        }
        w.cpu_weight = IDLE_WEIGHT;
        w.memory_high = Some(MEMORY_FLOOR_BYTES);

        let awake = Candidate {
            workload: w.clone(),
            idle_over_the_window: true,
            working_now: true,
            declared_memory: None,
            activation_public: None,
            inbound_connections: Some(0),
            kept_awake_by: None,
        };
        let actions = plan(&root, &[awake]);
        assert_eq!(actions.len(), 2);
        assert!(actions.iter().all(|a| matches!(a, Action::Restore { .. })));
        assert!(actions[0].reason().contains("one interval of work"));
        for a in &actions {
            apply(&root, &w, a).unwrap();
        }
        assert_eq!(knob_file(&w, Knob::CpuWeight), "100");
        assert_eq!(knob_file(&w, Knob::MemoryHigh), "max");
    }

    /// A release is not planned twice: once the claim is gone there is nothing
    /// to give back, and a pass that kept emitting restores would fight anybody
    /// who set the knob by hand afterwards.
    #[test]
    fn a_released_workload_is_not_released_again() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let w = fake(tmp.path(), "api", 100, 0);
        let awake = Candidate {
            workload: w,
            idle_over_the_window: false,
            working_now: true,
            declared_memory: None,
            activation_public: None,
            inbound_connections: Some(0),
            kept_awake_by: None,
        };
        assert!(plan(&root, &[awake]).is_empty());
    }

    /// The three refusals of the memory squeeze, each a refusal and not a clamp
    /// that would make a nonsense value look like a decision.
    #[test]
    fn the_memory_squeeze_refuses_rather_than_clamping() {
        // Under the declared ceiling: fine.
        assert_eq!(
            idle_memory_high(1024 * 1024 * 1024, Some(4 * 1024 * 1024 * 1024)),
            Some(1024 * 1024 * 1024 / 100 * IDLE_MEMORY_PCT)
        );
        // At or above the declared ceiling: a `high` there throttles nothing.
        assert_eq!(idle_memory_high(1000, Some(MEMORY_FLOOR_BYTES)), None);
        // A tiny workload is lifted to the floor, never squeezed under it.
        assert_eq!(idle_memory_high(1000, None), Some(MEMORY_FLOOR_BYTES));
    }

    /// **Rule 4.** A claim on a workload that no longer exists is a claim on
    /// nothing — and a live one is left alone.
    #[test]
    fn claims_of_gone_workloads_are_swept_and_live_ones_are_not() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let dir = root.join("finops").join("claims");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("alive"), "100").unwrap();
        std::fs::write(dir.join("alive.memory"), "1").unwrap();
        std::fs::write(dir.join("gone"), "100").unwrap();
        std::fs::write(dir.join("gone.memory"), "1").unwrap();

        assert_eq!(forget_gone(&root, &["alive".to_string()]), 2);
        assert!(dir.join("alive").exists());
        assert!(dir.join("alive.memory").exists());
        assert!(!dir.join("gone").exists());
        assert!(!dir.join("gone.memory").exists());
    }

    /// An engine-mediated event releases everything at once, without waiting
    /// for a timer period.
    /// A squeeze that CREATES a ceiling must not report having lowered one.
    ///
    /// Caught on the first live dry run (2026-12-13), which printed
    /// «memory.high 28.4 MiB → 128.0 MiB» for a workload whose `memory.high`
    /// was `max`: the direction was backwards and the claim file recorded a
    /// value that was never a ceiling.
    #[test]
    fn a_memory_squeeze_says_it_came_from_max_because_it_did() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let w = fake(tmp.path(), "api", 100, 29_800_000);
        assert!(w.memory_high.is_none(), "no ceiling to start from");

        let actions = plan(&root, &[idle(w.clone(), Some(6727 * 1024 * 1024))]);
        let mem = actions
            .iter()
            .find(|a| a.knob() == Knob::MemoryHigh)
            .expect("the memory squeeze");
        let Action::Throttle { from, to, .. } = mem else {
            panic!("a squeeze, not a release");
        };
        assert_eq!(
            *from, MEMORY_NO_LIMIT,
            "it came from `max`, not from the resident set"
        );
        assert!(
            *to > w.memory_current,
            "and it lands ABOVE what the workload holds: {to} vs {}",
            w.memory_current
        );

        // The claim file says the same thing, so a reader of the claim and a
        // reader of the plan cannot disagree.
        apply(&root, &w, mem).unwrap();
        assert_eq!(
            std::fs::read_to_string(claim(&root, &w.id, Knob::MemoryHigh))
                .unwrap()
                .trim(),
            MEMORY_NO_LIMIT.to_string()
        );
    }

    /// A `start` must not try to restore into a cgroup that no longer exists:
    /// the claim goes, the knob is not written. The opposite of
    /// `release_all`, and the reason both exist.
    #[test]
    fn a_start_forgets_the_claims_of_the_previous_incarnation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let w = fake(tmp.path(), "api", 100, 600 * 1024 * 1024);

        // Squeeze it on both knobs, so there are two claims to forget.
        for a in plan(&root, &[idle(w.clone(), Some(2 * 1024 * 1024 * 1024))]) {
            apply(&root, &w, &a).unwrap();
        }
        assert!(holds(&root, &w.id, Knob::CpuWeight));
        assert!(holds(&root, &w.id, Knob::MemoryHigh));

        // Its cgroup is gone, as it is once the container has stopped.
        std::fs::remove_dir_all(&w.cgroup).unwrap();
        assert_eq!(forget_one(&root, &w.id), 2, "both claims are dropped");
        assert!(!holds(&root, &w.id, Knob::CpuWeight));
        assert!(!holds(&root, &w.id, Knob::MemoryHigh));
        // Nothing was written: a restore would have had to recreate the
        // directory to succeed, and this never tried.
        assert!(!std::path::Path::new(&w.cgroup).exists());
        assert!(
            release_all(&root, &w, "started").is_empty(),
            "with no claims left there is nothing to release"
        );
        assert_eq!(forget_one(&root, &w.id), 0, "forgetting twice is a no-op");
    }

    #[test]
    fn an_event_releases_every_claim_on_that_workload() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let w = fake(tmp.path(), "api", 100, 0);
        for a in plan(&root, &[idle(w.clone(), None)]) {
            apply(&root, &w, &a).unwrap();
        }
        let actions = release_all(&root, &w, "container exec");
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].reason(), "container exec");
        // A workload FinOps never touched releases nothing, so an event on a
        // busy node costs two `exists()` calls and no writes.
        let untouched = fake(tmp.path(), "other", 100, 0);
        assert!(release_all(&root, &untouched, "container exec").is_empty());
    }

    /// **The gate ADR-0129 F5c names.** The opt-in is the only thing standing
    /// between an idle workload and being STOPPED, so it is asserted on a
    /// workload the ledger condemns in every other respect: same idleness, same
    /// absent fast out, same everything — and it is left alone, because nothing
    /// would start it again.
    #[test]
    fn a_workload_that_did_not_opt_in_is_never_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let w = fake(tmp.path(), "api", 100, 0);
        let not_opted_in = idle(w.clone(), None);
        assert!(not_opted_in.activation_public.is_none());
        assert!(
            plan_hibernation(&[not_opted_in], &[]).is_empty(),
            "an idle workload with no activation endpoint has nothing to wake it"
        );

        let opted_in = Candidate {
            activation_public: Some("127.0.0.1:19890".to_string()),
            ..idle(w.clone(), None)
        };
        let plan = plan_hibernation(&[opted_in], &[]);
        assert_eq!(plan.len(), 1, "the SAME workload, once it has opted in");
        assert_eq!(plan[0].public, "127.0.0.1:19890");
        assert!(
            plan[0].reason.contains("127.0.0.1:19890"),
            "the report has to name what wakes it: {}",
            plan[0].reason
        );
    }

    /// Stopping is the heavier act, so it never gets the weaker test: the same
    /// hour of ledger to go to sleep, and the same one interval of work to be
    /// left alone.
    #[test]
    fn the_stop_needs_the_same_evidence_the_squeeze_does() {
        let tmp = tempfile::tempdir().unwrap();
        let w = fake(tmp.path(), "api", 100, 0);
        let armed = |idle_window, working| Candidate {
            workload: w.clone(),
            idle_over_the_window: idle_window,
            working_now: working,
            declared_memory: None,
            activation_public: Some("127.0.0.1:19890".to_string()),
            inbound_connections: Some(0),
            kept_awake_by: None,
        };
        assert!(
            plan_hibernation(&[armed(false, false)], &[]).is_empty(),
            "no verdict yet is not a reason to stop anything"
        );
        assert!(
            plan_hibernation(&[armed(true, true)], &[]).is_empty(),
            "one interval of work is the fast out here too"
        );
        assert_eq!(plan_hibernation(&[armed(true, false)], &[]).len(), 1);
    }

    /// What the stop gives back is the RESIDENT SET, which is the number the F5
    /// spike measured and the one the operator is owed — not the declared
    /// ceiling, which was never held.
    #[test]
    fn the_report_promises_the_resident_set_and_not_the_ceiling() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = fake(tmp.path(), "api", 100, 0);
        w.memory_current = 17 * 1024 * 1024;
        let c = Candidate {
            activation_public: Some("127.0.0.1:19890".to_string()),
            ..idle(w, Some(4 * 1024 * 1024 * 1024))
        };
        assert_eq!(plan_hibernation(&[c], &[])[0].gives_back, 17 * 1024 * 1024);
    }

    /// An idle server with somebody on the line is not stopped, and neither is
    /// one whose connections could not be read.
    #[test]
    fn a_connected_client_keeps_an_idle_workload_running() {
        let tmp = tempfile::tempdir().unwrap();
        let w = fake(tmp.path(), "api", 100, 0);
        let with = |n| Candidate {
            activation_public: Some("127.0.0.1:19890".to_string()),
            inbound_connections: n,
            ..idle(w.clone(), None)
        };
        assert!(plan_hibernation(&[with(Some(1))], &[]).is_empty());
        assert!(plan_hibernation(&[with(None)], &[]).is_empty());
        assert_eq!(plan_hibernation(&[with(Some(0))], &[]).len(), 1);
    }

    /// The columns are `sl local remote st …`, addresses in host byte order.
    #[test]
    fn only_a_client_from_outside_counts_as_connected() {
        const HEAD: &str = "  sl  local_address rem_address   st tx_queue\n";
        // Listening on :8080 (1F90); a client from 10.0.2.2; the workload's own
        // probe over loopback; its pool to a database on :5432 (1538); a client
        // that already left (TIME_WAIT).
        let v4 = format!(
            "{HEAD}\
             0: 00000000:1F90 00000000:0000 0A 0:0\n\
             1: 6402000A:1F90 0202000A:C001 01 0:0\n\
             2: 0100007F:1F90 0100007F:C002 01 0:0\n\
             3: 6402000A:C003 0302000A:1538 01 0:0\n\
             4: 6402000A:1F90 0202000A:C004 06 0:0\n"
        );
        assert_eq!(count_inbound(&v4, ""), 1);
        // A dual-stack listener is in tcp6 only, and its v4 clients come mapped.
        let v6 = format!(
            "{HEAD}\
             0: 00000000000000000000000000000000:0050 00000000000000000000000000000000:0000 0A 0:0\n\
             1: 0000000000000000FFFF00006402000A:0050 0000000000000000FFFF00000202000A:C001 01 0:0\n\
             2: 0000000000000000FFFF00000100007F:0050 0000000000000000FFFF00000100007F:C002 01 0:0\n\
             3: 00000000000000000000000001000000:0050 00000000000000000000000001000000:C003 01 0:0\n"
        );
        assert_eq!(count_inbound(HEAD, &v6), 1);
        assert_eq!(count_inbound("", ""), 0);
    }

    /// Against the kernel's own table, not a transcript of it.
    #[test]
    fn a_process_with_no_client_reads_as_zero_and_a_gone_one_as_unread() {
        assert!(inbound_connections(std::process::id() as i32).is_some());
        assert_eq!(inbound_connections(i32::MAX), None);
    }

    /// From the ledger to the stop, one thing changed at a time: each line is a
    /// reason that must be enough on its own to leave the workload running.
    #[test]
    fn an_opted_in_idle_workload_is_stopped_only_when_nothing_objects() {
        use crate::finops::Sample;
        const NOW: u64 = 1_700_003_600;
        let tmp = tempfile::tempdir().unwrap();
        let w = fake(tmp.path(), "api", 100, 0);
        let window = |accelerator: bool, busy: Option<bool>| crate::finops_advice::WorkloadWindow {
            id: w.id.clone(),
            name: w.name.clone(),
            declared_cpus: None,
            declared_memory: None,
            running: true,
            accelerator,
            samples: (0..=60)
                .map(|i| Sample {
                    at_unix: NOW - 3600 + i * 60,
                    process_started_at_unix: Some(1),
                    cpu_usage_usec: Some(0),
                    memory_bytes: Some(1),
                    io_read_bytes: None,
                    io_write_bytes: None,
                    accelerator_busy: busy,
                })
                .collect(),
        };
        let verdict = |win: &crate::finops_advice::WorkloadWindow, now, clients| {
            let c = judge(
                w.clone(),
                Some(win),
                Some("127.0.0.1:1".into()),
                false,
                now,
                || clients,
            );
            (
                plan_hibernation(std::slice::from_ref(&c), &[]).len(),
                c.kept_awake_by,
            )
        };
        let cpu = window(false, None);
        assert_eq!(verdict(&cpu, NOW, Some(0)), (1, None));
        assert_eq!(
            verdict(&cpu, NOW, Some(2)),
            (0, Some(KeptAwake::ClientConnected))
        );
        assert_eq!(
            verdict(&cpu, NOW, None),
            (0, Some(KeptAwake::ConnectionsUnread))
        );
        // The same quiet hour, read a day later by a pass whose meter died.
        assert_eq!(
            verdict(&cpu, NOW + 86_400, Some(0)),
            (0, Some(KeptAwake::StaleLedger))
        );
        for busy in [Some(true), None] {
            assert_eq!(
                verdict(&window(true, busy), NOW, Some(0)),
                (0, Some(KeptAwake::Accelerator)),
                "{busy:?}"
            );
        }
        assert_eq!(verdict(&window(true, Some(false)), NOW, Some(0)), (1, None));
    }

    fn pod(members: &[&Workload]) -> ArmedPod {
        ArmedPod {
            name: "shop".into(),
            members: members.iter().map(|w| w.id.clone()).collect(),
            publics: vec!["0.0.0.0:8080".into(), "0.0.0.0:8443".into()],
        }
    }

    /// **The gate ADR-0150 D1 names.** Members carry no endpoint of their own here,
    /// as a sidecar does not: it is the POD that opted in.
    #[test]
    fn a_pod_sleeps_whole_or_not_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        let mut web = fake(tmp.path(), "web", 100, 0);
        let mut side = fake(tmp.path(), "side", 100, 0);
        web.memory_current = 30;
        side.memory_current = 12;
        let pods = [pod(&[&side, &web])];
        let both = |side_is: Candidate| vec![idle(web.clone(), None), side_is];

        let plan = plan_hibernation(&both(idle(side.clone(), None)), &pods);
        assert_eq!(plan.len(), 1, "one unit, not one entry per member");
        assert!(plan[0].is_pod);
        assert_eq!(plan[0].id, "shop");
        assert_eq!(plan[0].gives_back, 42);
        assert_eq!(
            plan[0].members,
            vec![(side.id.clone(), 12), (web.id.clone(), 30)]
        );
        assert_eq!(plan[0].public, "0.0.0.0:8080, 0.0.0.0:8443");

        let working = Candidate {
            working_now: true,
            ..idle(side.clone(), None)
        };
        let client = Candidate {
            inbound_connections: Some(1),
            ..idle(side.clone(), None)
        };
        for awake in [working, client] {
            let mut all = both(awake);
            assert!(plan_hibernation(&all, &pods).is_empty());
            explain_pod_members(&mut all, &pods);
            assert_eq!(all[0].kept_awake_by, Some(KeptAwake::PodMember));
            assert_eq!(all[1].kept_awake_by, None, "it has its own reason");
        }
        // A member the pass could not even measure is not evidence of idleness.
        assert!(plan_hibernation(&[idle(web, None)], &pods).is_empty());
    }

    #[test]
    fn one_armed_member_arms_the_pod_and_the_first_declared_stops_last() {
        use delonix_compute::pod::{POD_INDEX_LABEL, POD_LABEL};
        let member = |name: &str, pod: &str, index: u32, armed: bool| {
            let mut c = delonix_compute::Container::new(
                format!("id-{name}"),
                name.to_string(),
                "img".to_string(),
                vec!["true".to_string()],
                "64M".to_string(),
            );
            c.labels.insert(POD_LABEL.into(), pod.into());
            c.labels.insert(POD_INDEX_LABEL.into(), index.to_string());
            if armed {
                c.pod_activation.push(delonix_compute::ActivatedPort {
                    public: "0.0.0.0:8080".into(),
                    before: "8080:80".into(),
                    now: "0.0.0.0:41000:80".into(),
                });
            }
            c
        };
        let web = member("web", "shop", 0, true);
        let side = member("side", "shop", 1, false);
        let other = member("db", "store", 0, false);
        let pods = armed_pods(&[side.clone(), other, web.clone()]);
        assert_eq!(pods.len(), 1, "a pod with no armed port never sleeps");
        assert_eq!(pods[0].name, "shop");
        assert_eq!(pods[0].members, vec![side.id, web.id]);
    }
}
