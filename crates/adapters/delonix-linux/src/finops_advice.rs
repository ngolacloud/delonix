//! What the usage ledger says a workload should have been given (ADR-0129 D3).
//!
//! The rules are CODE, for the three reasons [`crate::resource_advice`] spells
//! out and which apply here verbatim — identical findings on a laptop and on
//! the thousandth node, a gate that can only fail on something deterministic,
//! and an advisor that must not consume the very CPU and RAM it is advising
//! about. The model's job is to EXPLAIN a `DLX-FIN-nnn` and correlate it with
//! logs, never to produce one.
//!
//! The shape is deliberately [`crate::resource_advice`]'s: the same
//! `Severity`/`Class`/`Message` split, so a FinOps finding translates, counts
//! and suppresses exactly like a host finding, and the fleet above this engine
//! needs no second vocabulary.
//!
//! **A finding never carries a window shorter than its claim.** That is the one
//! rule the whole module is arranged around, and it is why the derived view
//! below exists at all:
//!
//! - a right-sizing verdict is `Class::Config` only once the ledger has the
//!   history to earn it ([`MIN_WINDOW_SECONDS`], [`MIN_INTERVALS`]); before
//!   that the honest finding is `DLX-FIN-007`, which is `Class::Load` and
//!   therefore gates nothing;
//! - a restart RESETS the counters, so a window is never measured across one.
//!   The claim is the longest clean segment, and `DLX-FIN-009` says so rather
//!   than letting a four-hour label sit on forty minutes of evidence.

use crate::finops::Sample;
use crate::resource_advice::{Advice, Class, Message, Severity};

/// Below this much history a right-sizing verdict is not published: one hour is
/// the shortest window in which a web workload has seen both a quiet minute and
/// a busy one. A ceiling cut from ten minutes of a restart's warm-up is how a
/// cost tool earns its reputation for strangling things.
pub const MIN_WINDOW_SECONDS: u64 = 3600;

/// And below this many intervals a p95 is not a p95 — with nine or fewer rates
/// the 95th percentile IS the maximum, and reporting it as a percentile claims
/// a smoothing that never happened.
pub const MIN_INTERVALS: usize = 10;

/// At or below half of what it was given, a workload is over-allocated. Not a
/// tighter ratio: the gap has to be worth an operator's attention and a restart.
pub const OVER_ALLOC_RATIO: f64 = 0.5;

/// At or above this much of its ceiling, a workload is one burst away from the
/// ceiling being the thing that breaks it.
pub const UNDER_ALLOC_RATIO: f64 = 0.9;

/// Sustained consumption below one hundredth of a core is idle, not small.
pub const IDLE_CORES: f64 = 0.01;

/// The newest sample may be this old before an idle verdict stops being about
/// now. Without it, a meter that died yesterday leaves a ledger that says
/// «idle» for good, and an automatic pass would believe it.
pub const MAX_LEDGER_AGE_SECONDS: u64 = 900;

/// What a recommended ceiling adds to the evidence. A ceiling set AT the
/// observed peak is a ceiling that the next peak breaks.
pub const HEADROOM: f64 = 1.3;

/// One workload's history, plus what it was declared to be allowed — everything
/// the rules read, so they are a pure function of it and can be tested without
/// a node in that state.
#[derive(Debug, Clone, Default)]
pub struct WorkloadWindow {
    pub id: String,
    pub name: String,
    /// `--cpus` as the record holds it, already parsed. `None` = no ceiling was
    /// declared, which is not the same as a ceiling of zero.
    pub declared_cpus: Option<f64>,
    /// `-m`/`--memory` in bytes. `None` = no ceiling was declared.
    pub declared_memory: Option<u64>,
    /// Running right now. A stopped workload with no samples is not a gap in
    /// the metering; a running one is.
    pub running: bool,
    /// It holds a GPU or another accelerator, so CPU time alone cannot say it
    /// is idle.
    pub accelerator: bool,
    /// The ledger, oldest first.
    pub samples: Vec<Sample>,
}

/// The quiet stretch a ledger ENDS with.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IdleStretch {
    pub seconds: u64,
    pub intervals: usize,
    /// The busiest interval inside it, in cores.
    pub cores_max: f64,
}

impl IdleStretch {
    /// Long enough to act on: the same bar every other verdict has to clear.
    pub fn earns_a_verdict(&self) -> bool {
        self.seconds >= MIN_WINDOW_SECONDS && self.intervals >= MIN_INTERVALS
    }
}

impl WorkloadWindow {
    /// How long this workload has been idle, counted back from its newest
    /// sample and never across a restart.
    ///
    /// Not [`derive`]'s window, which is the LONGEST clean stretch: right for
    /// sizing a ceiling, wrong for «is it idle now». A workload woken a minute
    /// ago still has the idle hour that put it to sleep as its longest stretch,
    /// and would be stopped again at the next pass.
    pub fn idle_stretch(&self) -> IdleStretch {
        self.quiet_stretch(self.accelerator)
    }

    /// The same, judging the CPU alone when `accelerator` is `false`.
    fn quiet_stretch(&self, accelerator: bool) -> IdleStretch {
        // An accelerator that was not read is not quiet.
        let quiet = |s: &Sample| !accelerator || s.accelerator_busy == Some(false);
        let mut out = IdleStretch::default();
        let segs = segments(&self.samples);
        let Some(last) = segs.last() else {
            return out;
        };
        for pair in last.windows(2).rev() {
            let dt = pair[1].at_unix.saturating_sub(pair[0].at_unix);
            if dt == 0 {
                continue;
            }
            let Some(rate) = pair[1].core_seconds_since(&pair[0]).map(|c| c / dt as f64) else {
                break;
            };
            if rate > IDLE_CORES || !quiet(&pair[0]) || !quiet(&pair[1]) {
                break;
            }
            out.seconds += dt;
            out.intervals += 1;
            out.cores_max = out.cores_max.max(rate);
        }
        out
    }

    /// Quiet on the CPU for long enough, and kept from being called idle by its
    /// accelerator alone. For saying so to the operator.
    pub fn only_the_accelerator_keeps_it_awake(&self) -> bool {
        self.accelerator
            && self.quiet_stretch(false).earns_a_verdict()
            && !self.idle_stretch().earns_a_verdict()
    }

    /// The most recent evidence shows work, on the CPU or on the accelerator.
    pub fn working_now(&self) -> bool {
        latest_rate(&self.samples).is_some_and(|cores| cores > IDLE_CORES)
            || self
                .samples
                .last()
                .is_some_and(|s| s.accelerator_busy == Some(true))
    }

    /// The newest sample is too old to say anything about `now`.
    pub fn is_stale(&self, now_unix: u64) -> bool {
        self.samples
            .last()
            .is_some_and(|s| now_unix.saturating_sub(s.at_unix) > MAX_LEDGER_AGE_SECONDS)
    }
}

/// What the samples add up to, computed once and shared by every rule.
///
/// Public because the CLI and the MCP print the same numbers the findings are
/// derived from: a recommendation whose evidence the operator cannot see is a
/// recommendation they have to take on faith.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Derived {
    /// The span of the LONGEST segment without a counter reset, in seconds.
    pub window_seconds: u64,
    /// How many rate intervals that longest segment yields.
    pub intervals: usize,
    /// How many times the counters reset inside the ledger.
    pub resets: usize,
    pub cores_p95: Option<f64>,
    pub cores_max: Option<f64>,
    pub memory_p95: Option<u64>,
    pub memory_max: Option<u64>,
}

impl Derived {
    /// Is there enough history for a `Class::Config` claim?
    pub fn earns_a_verdict(&self) -> bool {
        self.window_seconds >= MIN_WINDOW_SECONDS && self.intervals >= MIN_INTERVALS
    }
}

/// Splits the ledger where the counters reset, so no rate is ever computed
/// across a restart. Returns the segments in order; a ledger with no reset is
/// one segment.
fn segments(samples: &[Sample]) -> Vec<&[Sample]> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for i in 1..samples.len() {
        if samples[i].counters_reset_since(&samples[i - 1]) {
            out.push(&samples[start..i]);
            start = i;
        }
    }
    if start < samples.len() {
        out.push(&samples[start..]);
    }
    out
}

/// Nearest-rank 95th percentile. Not an interpolated one: with ten or twenty
/// samples interpolation invents a value between two real ones, and a ceiling
/// should be justified by a measurement that happened.
fn p95(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = ((values.len() as f64) * 0.95).ceil() as usize;
    values.get(rank.saturating_sub(1)).copied()
}

/// Everything the rules read, derived from the ledger alone.
pub fn derive(samples: &[Sample]) -> Derived {
    let segs = segments(samples);
    // The longest clean segment is the one a claim may be made about.
    let longest = segs
        .iter()
        .max_by_key(|s| match (s.first(), s.last()) {
            (Some(f), Some(l)) => l.at_unix.saturating_sub(f.at_unix),
            _ => 0,
        })
        .copied()
        .unwrap_or(&[]);

    let window_seconds = match (longest.first(), longest.last()) {
        (Some(f), Some(l)) => l.at_unix.saturating_sub(f.at_unix),
        _ => 0,
    };

    // Rates only within the longest segment: a rate spanning a reset is not a
    // small error, it is the whole lifetime's CPU divided by one interval.
    let mut rates: Vec<f64> = Vec::new();
    for pair in longest.windows(2) {
        let dt = pair[1].at_unix.saturating_sub(pair[0].at_unix);
        if dt == 0 {
            continue;
        }
        if let Some(cs) = pair[1].core_seconds_since(&pair[0]) {
            rates.push(cs / dt as f64);
        }
    }

    // Memory is a LEVEL, not a counter: every sample of it is valid on its own,
    // so this one reads the whole ledger and not only the longest segment.
    let mem: Vec<f64> = samples
        .iter()
        .filter_map(|s| s.memory_bytes.map(|b| b as f64))
        .collect();

    Derived {
        window_seconds,
        intervals: rates.len(),
        resets: segs.len().saturating_sub(1),
        cores_max: rates.iter().cloned().fold(None, |acc: Option<f64>, v| {
            Some(acc.map_or(v, |a: f64| a.max(v)))
        }),
        cores_p95: p95(rates),
        memory_max: mem
            .iter()
            .cloned()
            .fold(None, |acc: Option<f64>, v| {
                Some(acc.map_or(v, |a: f64| a.max(v)))
            })
            .map(|v| v as u64),
        memory_p95: p95(mem).map(|v| v as u64),
    }
}

/// The rate of the MOST RECENT clean interval, in cores.
///
/// The counterpart of [`derive`]'s hour-long view, and the asymmetry is the
/// point (ADR-0129 D4): a squeeze needs an hour of evidence, a release needs one
/// interval of work. Being wrong about idleness must cost a moment of fair
/// scheduling, never a slow workload nobody notices for an hour.
///
/// `None` when the last two samples cannot be differenced — a reset between
/// them, or a sample without a CPU counter. A release decision reads `None` as
/// "no evidence of work", because the alternative is releasing every claim on
/// every pass that happens to straddle a restart.
pub fn latest_rate(samples: &[Sample]) -> Option<f64> {
    let [.., before, after] = samples else {
        return None;
    };
    let dt = after.at_unix.saturating_sub(before.at_unix);
    if dt == 0 || after.counters_reset_since(before) {
        return None;
    }
    after.core_seconds_since(before).map(|cs| cs / dt as f64)
}

fn msg(template: &'static str, args: &[(&'static str, String)]) -> Message {
    Message {
        template,
        args: args.to_vec(),
    }
}

/// Bytes as the CLI's own flags accept them back, so an action can be pasted.
fn mib(bytes: u64) -> String {
    format!("{}M", bytes.div_ceil(1024 * 1024).max(1))
}

fn cores(v: f64) -> String {
    format!("{v:.2}")
}

/// How a window is written wherever one is claimed.
///
/// Public, and used by every rule and by the CLI, because the corpus in
/// `tests/finops_fixtures.rs` asserts that the `window` argument of every
/// finding equals this of the derived window — the ADR's rule that a finding
/// never carries a window shorter than its claim is only enforceable if there
/// is ONE place the label comes from.
pub fn window_label(seconds: u64) -> String {
    if seconds >= 3600 {
        format!("{:.1}h", seconds as f64 / 3600.0)
    } else {
        format!("{}m", seconds / 60)
    }
}

/// Every finding one workload's history earns.
pub fn advise_one(w: &WorkloadWindow) -> Vec<Advice> {
    let mut out = Vec::new();
    let d = derive(&w.samples);
    let name = || ("name", w.name.clone());

    // --- the ledger itself --------------------------------------------------
    // A workload that is not running and was never metered earns NOTHING.
    // Measured live on this node (2026-12-13): a stopped container with an
    // empty ledger fell through to `DLX-FIN-007` and announced «0m of history
    // over 0 interval(s)», which is true and useless — there is nothing to
    // meter and nothing to say. A stopped workload WITH a ledger still earns
    // its right-sizing findings, which is the point: size it before it is
    // started again.
    if !w.running && w.samples.len() < 2 {
        return Vec::new();
    }

    if w.running && w.samples.len() < 2 {
        out.push(Advice {
            id: "DLX-FIN-005",
            subject: "ledger",
            severity: Severity::Info,
            class: Class::Config,
            finding: msg(
                "{name} is running and the ledger has no two samples to difference: nothing \
                 about its consumption can be said",
                &[name()],
            ),
            action: Some(msg(
                "delonix system finops --install-timer (a meter nobody starts meters nothing)",
                &[],
            )),
        });
        return sorted(out);
    }

    if d.resets > 0 {
        out.push(Advice {
            id: "DLX-FIN-009",
            subject: "ledger",
            severity: Severity::Info,
            class: Class::Load,
            finding: msg(
                "{name} restarted {n} time(s) inside the ledger: the counters reset, so every \
                 claim below is made over its longest clean stretch of {window} and not over \
                 the whole file",
                &[
                    name(),
                    ("n", d.resets.to_string()),
                    ("window", window_label(d.window_seconds)),
                ],
            ),
            action: None,
        });
    }

    if !d.earns_a_verdict() {
        out.push(Advice {
            id: "DLX-FIN-007",
            subject: "ledger",
            severity: Severity::Info,
            class: Class::Load,
            finding: msg(
                "{name} has {window} of history over {n} interval(s): a right-sizing verdict \
                 needs at least {need}, so none is published for it yet",
                &[
                    name(),
                    ("window", window_label(d.window_seconds)),
                    ("n", d.intervals.to_string()),
                    ("need", window_label(MIN_WINDOW_SECONDS)),
                ],
            ),
            action: None,
        });
        return sorted(out);
    }

    // --- right-sizing, now that the window earns it -------------------------
    let (Some(p95_cores), Some(max_cores)) = (d.cores_p95, d.cores_max) else {
        return sorted(out);
    };

    let idle = w.idle_stretch();
    if idle.earns_a_verdict() {
        out.push(Advice {
            id: "DLX-FIN-006",
            subject: "cpu",
            severity: Severity::Info,
            class: Class::Config,
            finding: msg(
                "{name} used at most {max} of a core over {window}: it is idle, not small",
                &[
                    name(),
                    ("max", cores(idle.cores_max)),
                    ("window", window_label(idle.seconds)),
                ],
            ),
            // It IS built now (F5a/F5b/F5c), so the action names the verb
            // instead of an unbuilt phase: an advice that tells an operator a
            // thing cannot be done, when it can, is worse than no advice.
            action: Some(msg(
                "decide whether it should be running at all: `container activate --install-units` \
                 holds its port while it sleeps, and the reclaim pass then stops it when it is \
                 idle",
                &[],
            )),
        });
    }

    match w.declared_cpus {
        Some(declared) if declared > 0.0 => {
            // The RECOMMENDATION has to clear the bar too, not only the p95.
            // Measured on the `spiky` fixture: a workload quiet at 0.05 of a
            // core with one three-core minute has a p95 far under half of the
            // four it was given, and the honest ceiling is still 3 — because
            // this engine has one ceiling and the peak governs it, not a
            // request/limit pair. Reporting «over-allocated, drop 4 to 3» on
            // that is the noise that teaches operators to ignore the report.
            let want = (p95_cores * HEADROOM).max(max_cores);
            if p95_cores <= declared * OVER_ALLOC_RATIO
                && want <= declared * OVER_ALLOC_RATIO
                && p95_cores > IDLE_CORES
            {
                out.push(Advice {
                    id: "DLX-FIN-001",
                    subject: "cpu",
                    severity: Severity::Info,
                    class: Class::Config,
                    finding: msg(
                        "{name} was given {declared} CPU(s) and its p95 over {window} is \
                         {p95} (peak {max})",
                        &[
                            name(),
                            ("declared", cores(declared)),
                            ("window", window_label(d.window_seconds)),
                            ("p95", cores(p95_cores)),
                            ("max", cores(max_cores)),
                        ],
                    ),
                    action: Some(msg(
                        "delonix container update --cpus {want} {name} — the peak plus \
                         headroom, measured, not guessed",
                        &[name(), ("want", cores(want))],
                    )),
                });
            }
            if max_cores >= declared * UNDER_ALLOC_RATIO {
                out.push(Advice {
                    id: "DLX-FIN-004",
                    subject: "cpu",
                    severity: Severity::Warn,
                    class: Class::Capacity,
                    finding: msg(
                        "{name} spent {window} with its peak at {max} of the {declared} CPU(s) \
                         it was given: it is running into its own ceiling",
                        &[
                            name(),
                            ("window", window_label(d.window_seconds)),
                            ("max", cores(max_cores)),
                            ("declared", cores(declared)),
                        ],
                    ),
                    action: Some(msg(
                        "delonix container update --cpus {want} {name}",
                        &[name(), ("want", cores(max_cores * HEADROOM))],
                    )),
                });
            }
        }
        _ => {
            if p95_cores > IDLE_CORES {
                out.push(Advice {
                    id: "DLX-FIN-008",
                    subject: "cpu",
                    severity: Severity::Info,
                    class: Class::Config,
                    finding: msg(
                        "{name} runs with no CPU ceiling and its p95 over {window} is {p95} \
                         (peak {max}): the evidence supports one",
                        &[
                            name(),
                            ("window", window_label(d.window_seconds)),
                            ("p95", cores(p95_cores)),
                            ("max", cores(max_cores)),
                        ],
                    ),
                    action: Some(msg(
                        "delonix container update --cpus {want} {name}",
                        &[
                            name(),
                            ("want", cores((p95_cores * HEADROOM).max(max_cores))),
                        ],
                    )),
                });
            }
        }
    }

    let (Some(p95_mem), Some(max_mem)) = (d.memory_p95, d.memory_max) else {
        return sorted(out);
    };

    match w.declared_memory {
        Some(declared) if declared > 0 => {
            let d_f = declared as f64;
            // Same bar as the CPU rule, and for the same reason.
            let want = ((max_mem as f64).max(p95_mem as f64 * HEADROOM)) as u64;
            if (p95_mem as f64) <= d_f * OVER_ALLOC_RATIO && (want as f64) <= d_f * OVER_ALLOC_RATIO
            {
                out.push(Advice {
                    id: "DLX-FIN-002",
                    subject: "memory",
                    severity: Severity::Info,
                    class: Class::Config,
                    finding: msg(
                        "{name} was given {declared} of memory and its p95 over {window} is \
                         {p95} (peak {max})",
                        &[
                            name(),
                            ("declared", mib(declared)),
                            ("window", window_label(d.window_seconds)),
                            ("p95", mib(p95_mem)),
                            ("max", mib(max_mem)),
                        ],
                    ),
                    action: Some(msg(
                        "delonix container update --memory {want} {name}",
                        &[name(), ("want", mib(want))],
                    )),
                });
            }
            if (max_mem as f64) >= d_f * UNDER_ALLOC_RATIO {
                out.push(Advice {
                    id: "DLX-FIN-003",
                    subject: "memory",
                    severity: Severity::Warn,
                    class: Class::Capacity,
                    finding: msg(
                        "{name} peaked at {max} of the {declared} it was given over {window}: \
                         the next burst is an OOM kill, not a slowdown",
                        &[
                            name(),
                            ("max", mib(max_mem)),
                            ("declared", mib(declared)),
                            ("window", window_label(d.window_seconds)),
                        ],
                    ),
                    action: Some(msg(
                        "delonix container update --memory {want} {name}",
                        &[name(), ("want", mib((max_mem as f64 * HEADROOM) as u64))],
                    )),
                });
            }
        }
        _ => {
            out.push(Advice {
                id: "DLX-FIN-008",
                subject: "memory",
                severity: Severity::Info,
                class: Class::Config,
                finding: msg(
                    "{name} runs with no memory ceiling and its peak over {window} is {max}: \
                     the evidence supports one",
                    &[
                        name(),
                        ("window", window_label(d.window_seconds)),
                        ("max", mib(max_mem)),
                    ],
                ),
                action: Some(msg(
                    "delonix container update --memory {want} {name}",
                    &[name(), ("want", mib((max_mem as f64 * HEADROOM) as u64))],
                )),
            });
        }
    }

    sorted(out)
}

/// Most severe first, and stable within a severity so two runs over the same
/// ledger print the same order.
fn sorted(mut out: Vec<Advice>) -> Vec<Advice> {
    out.sort_by_key(|a| match a.severity {
        Severity::Blocking => 0,
        Severity::Warn => 1,
        Severity::Info => 2,
    });
    out
}

/// Every finding this node's ledger earns, most severe first.
pub fn advise(workloads: &[WorkloadWindow]) -> Vec<Advice> {
    sorted(workloads.iter().flat_map(advise_one).collect())
}

/// Reads one window per container: the record says what it was allowed, the
/// ledger says what it took.
///
/// A record's `cpus` and `memory_max` are STRINGS (`"0.85"`, `"1686M"`, `""`),
/// and the distinction that matters here is empty-versus-zero: no ceiling was
/// declared is a different finding from a ceiling of nothing, so both parse to
/// `None` only when the field is absent or unreadable — never to a silent `0`
/// that would make every unbounded workload look over-allocated.
pub fn collect(
    state_root: &std::path::Path,
    containers: &[delonix_compute::Container],
) -> Vec<WorkloadWindow> {
    containers
        .iter()
        .map(|c| WorkloadWindow {
            id: c.id.clone(),
            name: c.name.clone(),
            declared_cpus: c.cpus.trim().parse::<f64>().ok().filter(|v| *v > 0.0),
            declared_memory: crate::try_mem_bytes(c.memory_max.trim()).filter(|v| *v > 0),
            running: c.pid.is_some(),
            accelerator: !crate::accelerator::held_by(c).is_empty(),
            samples: crate::finops::read(state_root, &c.id),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sample at `at`, with `cpu` microseconds burnt and `mem` bytes held,
    /// from a process that started at `start`.
    fn s(at: u64, start: u64, cpu: u64, mem: u64) -> Sample {
        Sample {
            at_unix: at,
            process_started_at_unix: Some(start),
            cpu_usage_usec: Some(cpu),
            memory_bytes: Some(mem),
            io_read_bytes: None,
            io_write_bytes: None,
            accelerator_busy: None,
        }
    }

    /// `n` samples a minute apart, each burning `cores` of a core.
    fn ledger(n: usize, cores: f64, mem: u64) -> Vec<Sample> {
        (0..n)
            .map(|i| {
                let secs = i as u64 * 60;
                s(
                    1_000_000 + secs,
                    1_000_000,
                    (secs as f64 * cores * 1_000_000.0) as u64,
                    mem,
                )
            })
            .collect()
    }

    fn ids(found: &[Advice]) -> Vec<&'static str> {
        found.iter().map(|a| a.id).collect()
    }

    fn window(samples: Vec<Sample>) -> WorkloadWindow {
        WorkloadWindow {
            id: "abc".into(),
            name: "api".into(),
            running: true,
            samples,
            ..Default::default()
        }
    }

    #[test]
    fn a_running_workload_with_no_samples_says_so_and_stops_there() {
        let w = window(Vec::new());
        assert_eq!(ids(&advise_one(&w)), vec!["DLX-FIN-005"]);
    }

    /// The rule the whole module is arranged around: not enough history, no
    /// right-sizing verdict — and the finding that says so never gates.
    #[test]
    fn a_short_window_earns_no_verdict_and_gates_nothing() {
        let mut w = window(ledger(5, 0.1, 100 << 20));
        w.declared_cpus = Some(4.0);
        w.declared_memory = Some(4 << 30);
        let found = advise_one(&w);
        assert_eq!(ids(&found), vec!["DLX-FIN-007"]);
        assert!(!found[0].class.gates());
    }

    /// Sixty-one samples a minute apart is an hour of window and sixty
    /// intervals — one sample past the threshold, so the boundary is tested
    /// rather than assumed.
    #[test]
    fn an_hour_of_history_is_exactly_enough() {
        let short = derive(&ledger(60, 0.1, 1 << 20));
        assert_eq!(short.window_seconds, 3540);
        assert!(!short.earns_a_verdict());
        let ok = derive(&ledger(61, 0.1, 1 << 20));
        assert_eq!(ok.window_seconds, 3600);
        assert_eq!(ok.intervals, 60);
        assert!(ok.earns_a_verdict());
    }

    /// The Cast AI case: 4 CPUs given, a tenth of one used.
    #[test]
    fn over_allocated_cpu_is_found_and_the_action_carries_a_measured_number() {
        let mut w = window(ledger(61, 0.1, 100 << 20));
        w.declared_cpus = Some(4.0);
        w.declared_memory = Some(4 << 30);
        let found = advise_one(&w);
        assert!(ids(&found).contains(&"DLX-FIN-001"));
        let cpu = found.iter().find(|a| a.id == "DLX-FIN-001").unwrap();
        assert!(cpu.finding.render().contains("p95 over 1.0h is 0.10"));
        assert!(cpu
            .action
            .as_ref()
            .unwrap()
            .render()
            .contains("--cpus 0.13"));
    }

    #[test]
    fn a_workload_at_its_cpu_ceiling_is_a_capacity_warning() {
        let mut w = window(ledger(61, 0.95, 100 << 20));
        w.declared_cpus = Some(1.0);
        let found = advise_one(&w);
        assert!(ids(&found).contains(&"DLX-FIN-004"));
        let hit = found.iter().find(|a| a.id == "DLX-FIN-004").unwrap();
        assert_eq!(hit.severity, Severity::Warn);
        assert!(hit.class.gates());
    }

    #[test]
    fn memory_near_its_ceiling_says_the_next_burst_is_an_oom() {
        let mut w = window(ledger(61, 0.5, 950 << 20));
        w.declared_memory = Some(1000 << 20);
        let found = advise_one(&w);
        let hit = found.iter().find(|a| a.id == "DLX-FIN-003").unwrap();
        assert!(hit.finding.render().contains("OOM kill"));
        assert_eq!(hit.severity, Severity::Warn);
    }

    #[test]
    fn over_allocated_memory_recommends_the_peak_plus_headroom() {
        let mut w = window(ledger(61, 0.5, 100 << 20));
        w.declared_memory = Some(1 << 30);
        let found = advise_one(&w);
        let hit = found.iter().find(|a| a.id == "DLX-FIN-002").unwrap();
        assert!(hit
            .action
            .as_ref()
            .unwrap()
            .render()
            .contains("--memory 130M"));
    }

    /// Idle is not "small": it gets its own id, and no `--cpus` recommendation,
    /// because the question is whether it should run at all.
    #[test]
    fn an_idle_workload_is_called_idle_and_not_over_allocated() {
        let mut w = window(ledger(61, 0.0, 10 << 20));
        w.declared_cpus = Some(2.0);
        let found = advise_one(&w);
        assert!(ids(&found).contains(&"DLX-FIN-006"));
        assert!(!ids(&found).contains(&"DLX-FIN-001"));
    }

    /// No ceiling declared must never read as a ceiling of zero.
    #[test]
    fn no_ceiling_declared_asks_for_one_instead_of_reporting_over_allocation() {
        let w = window(ledger(61, 0.4, 200 << 20));
        let found = advise_one(&w);
        let per_subject: Vec<_> = found
            .iter()
            .filter(|a| a.id == "DLX-FIN-008")
            .map(|a| a.subject)
            .collect();
        assert_eq!(per_subject, vec!["cpu", "memory"]);
        assert!(!ids(&found).contains(&"DLX-FIN-001"));
        assert!(!ids(&found).contains(&"DLX-FIN-002"));
    }

    /// A restart resets the counters. The rate must not be computed across it,
    /// and the window must shrink to the longest clean stretch.
    #[test]
    fn a_restart_splits_the_window_instead_of_inventing_a_rate() {
        let mut samples = ledger(61, 0.1, 100 << 20);
        // The workload restarts: new start time, counter back near zero.
        let last = samples.last().unwrap().at_unix;
        for i in 1..=20u64 {
            samples.push(s(last + i * 60, last + 30, i * 60 * 1_000_000, 100 << 20));
        }
        let d = derive(&samples);
        assert_eq!(d.resets, 1);
        // The longest clean stretch is still the first hour, not the 80 minutes
        // the file spans.
        assert_eq!(d.window_seconds, 3600);
        // And one core-second per second (the naive cross-reset rate) is not
        // anywhere in the rates.
        assert!(d.cores_max.unwrap() < 0.2);

        let mut w = window(samples);
        w.declared_cpus = Some(4.0);
        let found = advise_one(&w);
        assert!(ids(&found).contains(&"DLX-FIN-009"));
        assert!(found
            .iter()
            .find(|a| a.id == "DLX-FIN-009")
            .unwrap()
            .finding
            .render()
            .contains("longest clean stretch of 1.0h"));
    }

    /// p95 is nearest-rank: with 20 rates the 95th percentile is the 19th, and
    /// a single spike does not become the recommendation.
    /// The release signal reads the LAST interval, not the hour.
    #[test]
    fn the_latest_rate_is_the_last_clean_interval_alone() {
        // An hour of idleness followed by one busy minute: the p95 still says
        // idle, and the latest rate says awake. Both are true, and the
        // asymmetry between them is what makes "slow in, fast out" work.
        let mut samples = ledger(61, 0.0, 1 << 20);
        let last = samples.last().unwrap();
        samples.push(s(
            last.at_unix + 60,
            1_000_000,
            last.cpu_usage_usec.unwrap() + 45_000_000,
            1 << 20,
        ));
        assert_eq!(derive(&samples).cores_p95, Some(0.0));
        assert_eq!(latest_rate(&samples), Some(0.75));

        // Fewer than two samples, and a reset between the last two, are both
        // "no evidence of work" rather than a fabricated rate.
        assert_eq!(latest_rate(&samples[..1]), None);
        let mut restarted = ledger(3, 0.1, 1 << 20);
        let tail = restarted.last().unwrap().at_unix;
        restarted.push(s(tail + 60, tail + 30, 1_000, 1 << 20));
        assert_eq!(latest_rate(&restarted), None);
    }

    #[test]
    fn p95_is_nearest_rank_and_one_spike_does_not_set_the_ceiling() {
        let mut values: Vec<f64> = (0..19).map(|_| 0.1).collect();
        values.push(9.0);
        assert_eq!(p95(values), Some(0.1));
    }

    #[test]
    fn every_finding_carries_a_stable_id_of_the_fin_family() {
        let mut w = window(ledger(61, 0.1, 100 << 20));
        w.declared_cpus = Some(4.0);
        w.declared_memory = Some(4 << 30);
        for a in advise_one(&w) {
            assert!(a.id.starts_with("DLX-FIN-"), "{}", a.id);
            assert!(!a.subject.is_empty());
            assert!(!a.finding.render().contains('{'), "{}", a.finding.render());
            if let Some(action) = &a.action {
                assert!(!action.render().contains('{'), "{}", action.render());
            }
        }
    }

    /// Most severe first, across workloads as well as within one.
    #[test]
    fn findings_come_back_most_severe_first() {
        let mut tight = window(ledger(61, 0.95, 950 << 20));
        tight.name = "tight".into();
        tight.declared_cpus = Some(1.0);
        tight.declared_memory = Some(1000 << 20);
        let mut roomy = window(ledger(61, 0.1, 10 << 20));
        roomy.name = "roomy".into();
        roomy.declared_cpus = Some(4.0);
        roomy.declared_memory = Some(4 << 30);
        let found = advise(&[roomy, tight]);
        let first_info = found.iter().position(|a| a.severity == Severity::Info);
        let last_warn = found.iter().rposition(|a| a.severity == Severity::Warn);
        assert!(last_warn.unwrap() < first_info.unwrap());
    }
}
