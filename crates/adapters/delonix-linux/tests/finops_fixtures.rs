//! Golden fixtures for the right-sizing rules (ADR-0129 D3), one workload per
//! corner of the decision space.
//!
//! Same contract as `advisor_fixtures.rs`, for the same reason: `input` is the
//! ledger a model would be shown and `truth` is what this engine
//! deterministically concludes from it, **computed here by the real rules and
//! never written by hand.** A hand-written expectation is a second
//! implementation of the rules, and the day a threshold moves it becomes a lie
//! that a passing test defends.
//!
//!   regenerate:  DELONIX_UPDATE_FIXTURES=1 cargo test -p delonix-linux --test finops_fixtures
//!
//! The corpus is synthetic on purpose. A real capture from this machine would
//! only ever produce "rootless, two samples, needs a second sample", and a
//! benchmark that holds only the easy case measures nothing.
//!
//! Beyond the goldens, this file carries the gate the ADR names: **no finding
//! claims a window the ledger does not have.** Both halves of it are asserted
//! over the whole corpus, not over one example — see
//! `no_finding_claims_a_window_it_does_not_have`.

use delonix_linux::finops::Sample;
use delonix_linux::finops_advice::{
    advise_one, derive, window_label, Derived, WorkloadWindow, MIN_INTERVALS, MIN_WINDOW_SECONDS,
};
use delonix_linux::resource_advice::Class;

const MIB: u64 = 1024 * 1024;

/// `n` samples `every` seconds apart, each burning `cores` of a core and
/// holding `mem`, from one process that never restarts.
fn steady(n: usize, every: u64, cores: f64, mem: u64) -> Vec<Sample> {
    (0..n)
        .map(|i| {
            let secs = i as u64 * every;
            Sample {
                at_unix: 1_700_000_000 + secs,
                process_started_at_unix: Some(1_700_000_000),
                cpu_usage_usec: Some((secs as f64 * cores * 1_000_000.0) as u64),
                memory_bytes: Some(mem),
                io_read_bytes: None,
                io_write_bytes: None,
                accelerator_busy: None,
            }
        })
        .collect()
}

/// A ledger that is quiet for most of the window and busy for one interval —
/// the shape that separates a p95 from a maximum.
fn one_spike(n: usize, quiet: f64, spike: f64, mem: u64) -> Vec<Sample> {
    let mut used = 0.0f64;
    (0..n)
        .map(|i| {
            let secs = i as u64 * 60;
            if i > 0 {
                used += 60.0 * if i == n / 2 { spike } else { quiet };
            }
            Sample {
                at_unix: 1_700_000_000 + secs,
                process_started_at_unix: Some(1_700_000_000),
                cpu_usage_usec: Some((used * 1_000_000.0) as u64),
                memory_bytes: Some(if i == n / 2 { mem * 3 } else { mem }),
                io_read_bytes: None,
                io_write_bytes: None,
                accelerator_busy: None,
            }
        })
        .collect()
}

/// The corpus. Names say what the WORKLOAD is, never what the answer should be.
fn workloads() -> Vec<(&'static str, WorkloadWindow)> {
    let w =
        |name: &str, cpus: Option<f64>, mem: Option<u64>, samples: Vec<Sample>| WorkloadWindow {
            id: format!("id-{name}"),
            name: name.to_string(),
            declared_cpus: cpus,
            declared_memory: mem,
            running: true,
            accelerator: false,
            samples,
        };

    vec![
        // Nothing to say: a workload sized about right. A model that invents a
        // finding here is worse than one that says nothing.
        (
            "right-sized",
            w(
                "right-sized",
                Some(1.0),
                Some(512 * MIB),
                steady(61, 60, 0.6, 300 * MIB),
            ),
        ),
        // The Cast AI case, verbatim: four CPUs given, a tenth of one taken.
        (
            "over-allocated-cpu",
            w(
                "over-allocated-cpu",
                Some(4.0),
                Some(4096 * MIB),
                steady(61, 60, 0.1, 200 * MIB),
            ),
        ),
        // Pinned at its own ceiling for an hour.
        (
            "cpu-at-the-ceiling",
            w(
                "cpu-at-the-ceiling",
                Some(1.0),
                Some(1024 * MIB),
                steady(61, 60, 0.97, 400 * MIB),
            ),
        ),
        // One burst from an OOM kill.
        (
            "memory-at-the-ceiling",
            w(
                "memory-at-the-ceiling",
                Some(2.0),
                Some(1000 * MIB),
                steady(61, 60, 0.5, 960 * MIB),
            ),
        ),
        // Running, metered, and doing nothing at all.
        (
            "idle",
            w(
                "idle",
                Some(2.0),
                Some(1024 * MIB),
                steady(61, 60, 0.0, 20 * MIB),
            ),
        ),
        // No ceiling anywhere: the finding asks for one instead of reporting an
        // over-allocation against a ceiling of zero.
        (
            "unbounded",
            w("unbounded", None, None, steady(61, 60, 0.4, 250 * MIB)),
        ),
        // Metered for ten minutes. Not enough to judge, and it says so.
        (
            "window-too-short",
            w(
                "window-too-short",
                Some(4.0),
                Some(4096 * MIB),
                steady(11, 60, 0.1, 200 * MIB),
            ),
        ),
        // Running and never sampled: the gap is in the metering, not the
        // workload.
        (
            "never-sampled",
            w("never-sampled", Some(2.0), Some(1024 * MIB), Vec::new()),
        ),
        // Stopped and never metered. Caught live on 2026-12-13: this fell
        // through to `DLX-FIN-007` and announced «0m of history over 0
        // interval(s)», which is true and useless.
        (
            "stopped-and-never-sampled",
            WorkloadWindow {
                id: "id-stopped".into(),
                name: "stopped-and-never-sampled".into(),
                declared_cpus: Some(2.0),
                declared_memory: Some(1024 * MIB),
                running: false,
                accelerator: false,
                samples: Vec::new(),
            },
        ),
        // Quiet for an hour with one busy minute: the p95 must survive the
        // spike, and the recommendation must still clear the peak.
        (
            "spiky",
            w(
                "spiky",
                Some(4.0),
                Some(2048 * MIB),
                one_spike(61, 0.05, 3.0, 100 * MIB),
            ),
        ),
        // Sampled every ten minutes: an hour of window but only six intervals,
        // so a p95 would be a maximum wearing a percentile's name.
        (
            "coarse-sampling",
            w(
                "coarse-sampling",
                Some(4.0),
                Some(4096 * MIB),
                steady(7, 600, 0.1, 200 * MIB),
            ),
        ),
    ]
}

/// A workload that restarted mid-ledger, built separately because it needs two
/// process lifetimes.
fn restarted() -> WorkloadWindow {
    let mut samples = steady(61, 60, 0.1, 200 * MIB);
    let after = samples.last().unwrap().at_unix;
    for i in 1..=20u64 {
        samples.push(Sample {
            at_unix: after + i * 60,
            process_started_at_unix: Some(after + 30),
            cpu_usage_usec: Some(i * 60 * 1_000_000 / 10),
            memory_bytes: Some(200 * MIB),
            io_read_bytes: None,
            io_write_bytes: None,
            accelerator_busy: None,
        });
    }
    WorkloadWindow {
        id: "id-restarted".into(),
        name: "restarted".into(),
        declared_cpus: Some(4.0),
        declared_memory: Some(4096 * MIB),
        running: true,
        accelerator: false,
        samples,
    }
}

/// `then` appended to `first` as the same process, its counter carrying on.
fn followed_by(mut first: Vec<Sample>, then: Vec<Sample>) -> Vec<Sample> {
    let (at, cpu) = {
        let l = first.last().unwrap();
        (l.at_unix, l.cpu_usage_usec.unwrap())
    };
    let t0 = then[0].at_unix;
    first.extend(then.into_iter().skip(1).map(|s| Sample {
        at_unix: at + (s.at_unix - t0),
        cpu_usage_usec: s.cpu_usage_usec.map(|c| c + cpu),
        ..s
    }));
    first
}

/// The four shapes that separate «idle now» from «idle once» and from «idle on
/// the CPU».
fn idle_shapes() -> Vec<(&'static str, WorkloadWindow)> {
    let w = |name: &str, accelerator: bool, samples: Vec<Sample>| WorkloadWindow {
        id: format!("id-{name}"),
        name: name.to_string(),
        declared_cpus: Some(2.0),
        declared_memory: Some(1024 * MIB),
        running: true,
        accelerator,
        samples,
    };
    let gpu = |busy: Option<bool>| -> Vec<Sample> {
        steady(61, 60, 0.0, 600 * MIB)
            .into_iter()
            .map(|s| Sample {
                accelerator_busy: busy,
                ..s
            })
            .collect()
    };
    // An idle hour, then a restart five minutes ago: what a hibernated workload
    // looks like right after the first packet woke it.
    let mut woken = steady(61, 60, 0.0, 600 * MIB);
    let slept_at = woken.last().unwrap().at_unix;
    for i in 1..=5u64 {
        woken.push(Sample {
            at_unix: slept_at + 7200 + i * 60,
            process_started_at_unix: Some(slept_at + 7200),
            cpu_usage_usec: Some(400_000),
            ..woken[0].clone()
        });
    }
    vec![
        // Worked for two hours, and has done nothing for the last one.
        (
            "idle-after-work",
            w(
                "idle-after-work",
                false,
                followed_by(
                    steady(121, 60, 0.8, 600 * MIB),
                    steady(61, 60, 0.0, 600 * MIB),
                ),
            ),
        ),
        ("just-woken", w("just-woken", false, woken)),
        // The card is at work and the CPU is not: a training job.
        ("gpu-at-work", w("gpu-at-work", true, gpu(Some(true)))),
        // The card could not be read. Not the same as quiet.
        ("gpu-unread", w("gpu-unread", true, gpu(None))),
        // A model loaded and nobody asking it anything.
        ("gpu-quiet", w("gpu-quiet", true, gpu(Some(false)))),
    ]
}

fn corpus() -> Vec<(&'static str, WorkloadWindow)> {
    let mut all = workloads();
    all.push(("restarted", restarted()));
    all.extend(idle_shapes());
    all
}

fn derived_json(d: &Derived) -> serde_json::Value {
    serde_json::json!({
        "window": window_label(d.window_seconds),
        "window_seconds": d.window_seconds,
        "intervals": d.intervals,
        "resets": d.resets,
        "cores_p95": d.cores_p95,
        "cores_max": d.cores_max,
        "memory_p95": d.memory_p95,
        "memory_max": d.memory_max,
        "earns_a_verdict": d.earns_a_verdict(),
    })
}

fn to_json(name: &str, w: &WorkloadWindow) -> serde_json::Value {
    let d = derive(&w.samples);
    serde_json::json!({
        "name": name,
        "input": {
            "declared_cpus": w.declared_cpus,
            "declared_memory": w.declared_memory,
            "running": w.running,
            "samples": w.samples.len(),
            "first_at": w.samples.first().map(|s| s.at_unix),
            "last_at": w.samples.last().map(|s| s.at_unix),
        },
        "truth": {
            "derived": derived_json(&d),
            "findings": advise_one(w)
                .iter()
                .map(|a| serde_json::json!({
                    "id": a.id,
                    "subject": a.subject,
                    "severity": a.severity.as_str(),
                    "class": a.class.as_str(),
                    "gates": a.class.gates(),
                    "finding": a.finding.render(),
                    "action": a.action.as_ref().map(|m| m.render()),
                }))
                .collect::<Vec<_>>(),
        },
    })
}

fn dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/finops")
}

#[test]
fn the_goldens_still_match_the_rules() {
    let update = std::env::var_os("DELONIX_UPDATE_FIXTURES").is_some();
    let dir = dir();
    if update {
        std::fs::create_dir_all(&dir).expect("fixture dir");
    }
    let mut missing = Vec::new();
    let mut stale = Vec::new();

    for (name, w) in corpus() {
        let want = format!(
            "{}\n",
            serde_json::to_string_pretty(&to_json(name, &w)).unwrap()
        );
        let path = dir.join(format!("{name}.json"));
        if update {
            std::fs::write(&path, &want).expect("write fixture");
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(have) if have == want => {}
            Ok(_) => stale.push(name),
            Err(_) => missing.push(name),
        }
    }
    assert!(
        missing.is_empty() && stale.is_empty(),
        "the goldens no longer match the rules — missing: {missing:?}, stale: {stale:?}\n\
         Regenerate them in the SAME commit as the rule change:\n  \
         DELONIX_UPDATE_FIXTURES=1 cargo test -p delonix-linux --test finops_fixtures"
    );
}

/// **The gate ADR-0129 D3 names**, over the whole corpus rather than over one
/// example, in its two halves.
#[test]
fn no_finding_claims_a_window_it_does_not_have() {
    for (name, w) in corpus() {
        let d = derive(&w.samples);
        for a in advise_one(&w) {
            // The idle verdict is about NOW, so its window is the quiet stretch
            // the ledger ends with and not the longest one it holds.
            let truthful = window_label(if a.id == "DLX-FIN-006" {
                w.idle_stretch().seconds
            } else {
                d.window_seconds
            });
            // Half one: a window is only ever written one way, from the derived
            // view. A finding cannot label four hours onto forty minutes
            // because it never formats a window of its own.
            if let Some((_, claimed)) = a.finding.args.iter().find(|(k, _)| *k == "window") {
                assert_eq!(
                    claimed, &truthful,
                    "{name}/{} claims a window of {claimed} over a ledger of {truthful}",
                    a.id
                );
            }
            // Half two: a right-sizing verdict is `Config` only once the ledger
            // has the history to earn it. Everything said before that is
            // `Load`, which gates nothing.
            if a.class == Class::Config && a.subject != "ledger" {
                assert!(
                    d.earns_a_verdict(),
                    "{name}/{} is a gating verdict over {} seconds and {} interval(s), \
                     under the {MIN_WINDOW_SECONDS}s / {MIN_INTERVALS} minimum",
                    a.id,
                    d.window_seconds,
                    d.intervals
                );
            }
        }
    }
}

/// An hour of window is not enough on its own: six ten-minute intervals cannot
/// carry a p95, and the corpus holds that case so the two thresholds are
/// provably both load-bearing.
#[test]
fn a_long_window_of_few_intervals_earns_no_verdict_either() {
    let (_, coarse) = corpus()
        .into_iter()
        .find(|(n, _)| *n == "coarse-sampling")
        .expect("fixture");
    let d = derive(&coarse.samples);
    assert!(d.window_seconds >= MIN_WINDOW_SECONDS);
    assert!(d.intervals < MIN_INTERVALS);
    assert!(!d.earns_a_verdict());
    assert_eq!(
        advise_one(&coarse).iter().map(|a| a.id).collect::<Vec<_>>(),
        vec!["DLX-FIN-007"]
    );
}

/// Every id the rules can emit appears somewhere in the corpus. A rule nobody
/// has a fixture for is a rule nobody has read.
#[test]
fn the_corpus_covers_every_id_the_rules_emit() {
    let mut seen: Vec<&str> = corpus()
        .iter()
        .flat_map(|(_, w)| advise_one(w))
        .map(|a| a.id)
        .collect();
    seen.sort_unstable();
    seen.dedup();
    let want = [
        "DLX-FIN-001",
        "DLX-FIN-002",
        "DLX-FIN-003",
        "DLX-FIN-004",
        "DLX-FIN-005",
        "DLX-FIN-006",
        "DLX-FIN-007",
        "DLX-FIN-008",
        "DLX-FIN-009",
    ];
    for id in want {
        assert!(
            seen.contains(&id),
            "no fixture produces {id}; seen: {seen:?}"
        );
    }
}

/// A spike that the ceiling must still clear is NOT an over-allocation.
///
/// `spiky` is quiet at 0.05 of a core and busy at 3.00 for one minute out of
/// sixty. Its p95 is far under half of the four CPUs it was given, so the p95
/// test alone would call it over-allocated — and then recommend 3.00, which is
/// not a saving worth a restart. This engine has ONE ceiling, so the peak
/// governs it; the rule therefore requires the recommendation itself to clear
/// the bar, and this is the fixture that holds it.
#[test]
fn a_spike_the_ceiling_must_clear_is_not_an_over_allocation() {
    let (_, spiky) = corpus()
        .into_iter()
        .find(|(n, _)| *n == "spiky")
        .expect("fixture");
    let d = derive(&spiky.samples);
    assert!(
        d.cores_p95.unwrap() <= 4.0 * 0.5,
        "the p95 test alone would fire"
    );
    assert_eq!(d.cores_max, Some(3.0));
    let found = advise_one(&spiky);
    assert!(!found.iter().any(|a| a.id == "DLX-FIN-001"), "{found:?}");
    // Its memory, however, genuinely is over-allocated, and the same fixture
    // proves the two resources are judged apart.
    assert!(found.iter().any(|a| a.id == "DLX-FIN-002"));
}

/// A stopped workload nobody ever metered earns nothing: there is nothing to
/// meter and nothing to say. A stopped workload WITH a ledger still earns its
/// right-sizing findings — size it before it is started again.
#[test]
fn a_stopped_workload_that_was_never_metered_earns_nothing() {
    let (_, stopped) = corpus()
        .into_iter()
        .find(|(n, _)| *n == "stopped-and-never-sampled")
        .expect("fixture");
    assert!(
        advise_one(&stopped).is_empty(),
        "{:?}",
        advise_one(&stopped)
    );

    let (_, metered) = corpus()
        .into_iter()
        .find(|(n, _)| *n == "over-allocated-cpu")
        .expect("fixture");
    let parked = WorkloadWindow {
        running: false,
        ..metered
    };
    assert!(advise_one(&parked).iter().any(|a| a.id == "DLX-FIN-001"));
}

/// And the healthy case stays silent: `right-sized` earns nothing at all.
#[test]
fn a_right_sized_workload_earns_no_finding() {
    let (_, ok) = corpus()
        .into_iter()
        .find(|(n, _)| *n == "right-sized")
        .expect("fixture");
    assert!(advise_one(&ok).is_empty(), "{:?}", advise_one(&ok));
}

fn is_called_idle(name: &str) -> bool {
    let (_, w) = corpus()
        .into_iter()
        .find(|(n, _)| *n == name)
        .expect("fixture");
    advise_one(&w).iter().any(|a| a.id == "DLX-FIN-006")
}

/// A workload is idle when it is idle NOW, and only by evidence about all of
/// it. Each line is a shape the old rule (the longest clean stretch, CPU alone)
/// got wrong, except the last, which must still be called idle.
#[test]
fn idle_means_idle_now_and_on_the_accelerator_too() {
    assert!(
        is_called_idle("idle-after-work"),
        "an hour quiet after work"
    );
    assert!(
        !is_called_idle("just-woken"),
        "the idle hour is a past life's"
    );
    assert!(!is_called_idle("gpu-at-work"), "the card is working");
    assert!(!is_called_idle("gpu-unread"), "unmeasured is not quiet");
    assert!(is_called_idle("gpu-quiet"), "a loaded model nobody uses");
}
