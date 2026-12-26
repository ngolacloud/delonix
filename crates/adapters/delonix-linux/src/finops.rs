//! The usage ledger: the history this engine did not keep (ADR-0129 D2).
//!
//! [`regulate`](crate::regulate) is deliberately memoryless — it decides from the
//! last 10 and 60 seconds, which is right for "relieve contention NOW". A cost
//! decision cannot be: right-sizing from a 60-second window shrinks a nightly
//! batch job to its 3 a.m. idle footprint and then OOMs it at 2 a.m. the next
//! night. And `workload.usage` says so about itself — "the engine keeps no
//! history, and the tool does not pretend it does […] Window, quantiles and
//! retention belong to whoever keeps the samples."
//!
//! This is that keeper, and it is the only genuinely new part of ADR-0129: the
//! knobs, the restore bookkeeping, the hysteresis discipline and the
//! timer-plus-one-shot vehicle all already exist in `regulate` and
//! `system regulate`.
//!
//! **Cumulative counters, never rates.** One line per sample holds what the
//! kernel already counts, not a derived figure. The reader differences two
//! lines, so a missed tick loses RESOLUTION and never correctness — which is
//! what makes a timer-driven pass with no daemon behind it an honest sampler.
//! A counter that went backwards means the process restarted, and
//! [`Sample::counters_reset_since`] makes that visible instead of letting a
//! subtraction underflow into a vast fictional delta.
//!
//! **Quantities, never prices** (ADR-0129 D1). Core-seconds and byte-seconds
//! leave this module; a currency never enters it. Whoever bills multiplies
//! above this repo — guardrail #2.
//!
//! **Bounded, by decision.** A metering file that grows without a ceiling is
//! how a FinOps feature becomes the disk-full incident it was meant to prevent,
//! and this machine has already had one. Every append enforces a line cap, and
//! a workload that no longer exists stops being metered — the same sweep
//! `regulate::forget_gone` already does for its memos.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use delonix_compute::Container;
use serde::{Deserialize, Serialize};

/// Lines kept per workload when the caller states no cap. ~2.8 days at one
/// sample a minute: long enough for a daily cycle to be visible, which is the
/// shortest window a right-sizing claim needs.
pub const DEFAULT_MAX_SAMPLES: usize = 4096;

/// One reading of what the kernel already counts, for one workload.
///
/// Every field but the timestamp is an `Option`: a missing number is recorded
/// as absent and never as zero, the same promise `workload.usage` makes — "every
/// missing number is listed in `unmeasured` with its reason, never reported as
/// zero". A rootless leaf without a delegated `io` controller has no
/// `io.stat`, and a zero there would read as "no disk activity".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// When this reading was taken (Unix seconds).
    pub at_unix: u64,
    /// The Unix start time of the process the counters belong to. A change here
    /// means the counters restarted from zero; see [`Self::counters_reset_since`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_started_at_unix: Option<u64>,
    /// Cumulative CPU time, microseconds (`cpu.stat usage_usec`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_usage_usec: Option<u64>,
    /// `memory.current`, bytes — an instantaneous level, not a counter. Kept
    /// because the p95 of a LEVEL is exactly what a memory ceiling must cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// Cumulative bytes read from disk (`io.stat`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_read_bytes: Option<u64>,
    /// Cumulative bytes written to disk (`io.stat`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_write_bytes: Option<u64>,
    /// Was an accelerator this workload holds (a GPU) working at this instant?
    /// A level, like memory. Absent when it holds none, and when the one it
    /// holds could not be read; [`crate::accelerator`] says why those two must
    /// never be written as `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accelerator_busy: Option<bool>,
}

impl Sample {
    /// `true` when `self` cannot be differenced against `earlier` because the
    /// counters restarted in between.
    ///
    /// Two independent signals, and either one is enough: the process start time
    /// moved (a restart under the same name), or a cumulative counter went
    /// backwards (the cgroup was recreated). Without this check the subtraction
    /// underflows and reports a workload that used more CPU than the universe
    /// has had seconds — which is how a right-sizing recommendation becomes
    /// nonsense nobody can trace.
    pub fn counters_reset_since(&self, earlier: &Sample) -> bool {
        if let (Some(now), Some(before)) = (
            self.process_started_at_unix,
            earlier.process_started_at_unix,
        ) {
            if now != before {
                return true;
            }
        }
        let went_backwards = |now: Option<u64>, before: Option<u64>| match (now, before) {
            (Some(n), Some(b)) => n < b,
            _ => false,
        };
        went_backwards(self.cpu_usage_usec, earlier.cpu_usage_usec)
            || went_backwards(self.io_read_bytes, earlier.io_read_bytes)
            || went_backwards(self.io_write_bytes, earlier.io_write_bytes)
    }

    /// Core-seconds consumed between `earlier` and `self`, or `None` when the
    /// pair cannot be differenced.
    ///
    /// The quantity D1 publishes, and the one a consumption bill is computed
    /// from. No price: this is how much, never how much it costs.
    pub fn core_seconds_since(&self, earlier: &Sample) -> Option<f64> {
        if self.counters_reset_since(earlier) {
            return None;
        }
        let (now, before) = (self.cpu_usage_usec?, earlier.cpu_usage_usec?);
        Some((now - before) as f64 / 1_000_000.0)
    }

    /// Byte-seconds of memory held between `earlier` and `self` — memory
    /// integrated over time, by the trapezoid of two levels.
    ///
    /// Memory is a LEVEL, not a counter, so unlike CPU it cannot be differenced;
    /// the quantity a consumption bill needs is the area under it. Two samples
    /// give one trapezoid, which is why a sampler that misses a tick loses
    /// resolution and not correctness.
    pub fn byte_seconds_since(&self, earlier: &Sample) -> Option<f64> {
        let (now, before) = (self.memory_bytes?, earlier.memory_bytes?);
        let seconds = self.at_unix.checked_sub(earlier.at_unix)?;
        if seconds == 0 {
            return Some(0.0);
        }
        Some((now as f64 + before as f64) / 2.0 * seconds as f64)
    }
}

/// Where one workload's ledger lives.
pub fn ledger_path(state_root: &Path, id: &str) -> PathBuf {
    state_root
        .join("finops")
        .join("usage")
        .join(format!("{id}.jsonl"))
}

fn usage_dir(state_root: &Path) -> PathBuf {
    state_root.join("finops").join("usage")
}

/// Read what the kernel counts for one container, right now.
///
/// Reuses `container_usage` rather than reading the cgroup a second way: an
/// engine that disagreed with itself about the same cgroup would be worse than
/// one that measured nothing, since whoever read the two would have no way to
/// tell which was lying.
///
/// `accelerators` is read ONCE per pass by the caller, not once per container:
/// it is a subprocess, and it answers for the whole node.
pub fn observe(
    container: &Container,
    at_unix: u64,
    accelerators: &crate::accelerator::Reading,
) -> Sample {
    let usage = crate::container_usage(container);
    Sample {
        at_unix,
        process_started_at_unix: container
            .pid
            .and_then(crate::usage::process_started_at_unix),
        cpu_usage_usec: usage.cpu_usage_usec,
        memory_bytes: usage.mem_bytes,
        io_read_bytes: usage.io_read_bytes,
        io_write_bytes: usage.io_write_bytes,
        accelerator_busy: accelerators.busy(&crate::accelerator::held_by(container)),
    }
}

/// Append one sample, then enforce the line cap.
///
/// Appending and trimming in one call on purpose: a cap enforced by a separate
/// command is a cap that runs when somebody remembers, and the only process that
/// reliably runs is the one already writing.
pub fn append(
    state_root: &Path,
    id: &str,
    sample: &Sample,
    max_samples: usize,
) -> std::io::Result<()> {
    let dir = usage_dir(state_root);
    std::fs::create_dir_all(&dir)?;
    let path = ledger_path(state_root, id);
    let line = serde_json::to_string(sample)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        writeln!(f, "{line}")?;
    }
    trim(&path, max_samples)
}

/// Keep only the most recent `max_samples` lines.
///
/// Rewritten whole through a temporary file and a rename, never truncated in
/// place: a reader that opened the ledger mid-trim must see the old file or the
/// new one, never a half-written one.
fn trim(path: &Path, max_samples: usize) -> std::io::Result<()> {
    let max = max_samples.max(1);
    let content = std::fs::read_to_string(path)?;
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() <= max {
        return Ok(());
    }
    let keep = &lines[lines.len() - max..];
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, format!("{}\n", keep.join("\n")))?;
    std::fs::rename(&tmp, path)
}

/// Every sample for one workload, oldest first.
///
/// A line that does not parse is skipped rather than failing the read: a ledger
/// truncated by a full disk must still answer for the samples it does have, the
/// same way `AuditLog::tail` treats its own log.
pub fn read(state_root: &Path, id: &str) -> Vec<Sample> {
    let Ok(content) = std::fs::read_to_string(ledger_path(state_root, id)) else {
        return Vec::new();
    };
    content
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Drop samples older than `keep_after_unix` from every ledger.
///
/// The retention half of the bound: the line cap limits a busy workload's file,
/// this limits a quiet one's age. A ledger left with nothing is removed rather
/// than kept empty, so the sweep below does not have to special-case it.
pub fn retain_since(state_root: &Path, keep_after_unix: u64) -> std::io::Result<usize> {
    let dir = usage_dir(state_root);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(0);
    };
    let mut dropped = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut kept = Vec::new();
        for line in content.lines() {
            match serde_json::from_str::<Sample>(line) {
                Ok(s) if s.at_unix < keep_after_unix => dropped += 1,
                Ok(_) => kept.push(line),
                // An unparseable line is dropped with the old ones: it can never
                // become a sample again, and keeping it forever would make the
                // retention window unenforceable on a corrupted file.
                Err(_) => dropped += 1,
            }
        }
        if kept.is_empty() {
            let _ = std::fs::remove_file(&path);
        } else if kept.len() != content.lines().count() {
            let tmp = path.with_extension("jsonl.tmp");
            std::fs::write(&tmp, format!("{}\n", kept.join("\n")))?;
            std::fs::rename(&tmp, &path)?;
        }
    }
    Ok(dropped)
}

/// One row per workload: what the ledger holds for it, and the quantities its
/// oldest and newest samples bound.
///
/// The ONE shape of this data. `delonix system finops` prints it and the MCP's
/// `finops.usage` serves it (ADR-0129 F4) — written twice it would drift, and
/// an agent reading different numbers from the operator is the drift that
/// matters most.
///
/// A workload with fewer than two samples reports its count and NO quantity —
/// one sample bounds nothing, and publishing a zero there would read as "used
/// nothing", which is the `unmeasured`-not-zero promise this engine already
/// makes elsewhere.
pub fn rows(state_root: &Path, all: &[Container]) -> Vec<serde_json::Value> {
    all.iter()
        .map(|c| {
            let samples = read(state_root, &c.id);
            let mut row = serde_json::json!({
                "name": c.name,
                "id": c.id,
                "samples": samples.len(),
                "cpus": c.cpus,
                "memory_max": c.memory_max,
            });
            match (samples.first(), samples.last()) {
                (Some(first), Some(last)) if samples.len() >= 2 => {
                    row["window_seconds"] = serde_json::json!(last.at_unix - first.at_unix);
                    match last.core_seconds_since(first) {
                        Some(cs) => row["core_seconds"] = serde_json::json!(cs),
                        None => {
                            row["unmeasured"] = serde_json::json!(
                                "the workload restarted inside the window; its counters reset"
                            )
                        }
                    }
                    if let Some(bs) = last.byte_seconds_since(first) {
                        row["byte_seconds"] = serde_json::json!(bs);
                    }
                }
                _ if c.pid.is_none() => {
                    // A stopped workload is not a gap in the metering. Saying
                    // «needs a second sample» about it asks the operator for
                    // something nobody can give until it runs again.
                    row["unmeasured"] = serde_json::json!("not running: nothing to meter")
                }
                // NEVER metered and metered ONCE are different facts, and
                // collapsing them misleads (caught driving `finops.usage` live,
                // 2026-12-13: a running workload with zero samples was told
                // «one sample bounds no quantity», which says a sample exists).
                // An agent that reads «one sample» assumes the meter runs.
                (None, None) => {
                    row["unmeasured"] =
                        serde_json::json!("never metered: no sample of this workload exists")
                }
                _ => {
                    row["unmeasured"] = serde_json::json!("one sample so far: a quantity needs two")
                }
            }
            row
        })
        .collect()
}

/// Remove the ledgers of workloads that no longer exist.
///
/// The same sweep `regulate::forget_gone` does for its memos, and for the same
/// reason: a workload can be removed between two ticks, and nothing else would
/// ever come back for its file.
pub fn forget_gone(state_root: &Path, live_ids: &[String]) -> usize {
    let dir = usage_dir(state_root);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".jsonl") else {
                return false;
            };
            !live_ids.iter().any(|live| live == id) && std::fs::remove_file(e.path()).is_ok()
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Zero samples and one sample are different facts, and a row must not
    /// collapse them (caught driving `finops.usage` live, 2026-12-13).
    ///
    /// Asserted by the WORD that distinguishes them, not by the presence of an
    /// `unmeasured` key: the old message said "one sample bounds no quantity"
    /// for a workload that had none, and an agent reading that assumes the meter
    /// is running.
    #[test]
    fn never_metered_and_metered_once_say_different_things() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut c = Container::new(
            "abc".into(),
            "web".into(),
            "alpine".into(),
            vec![],
            "64M".into(),
        );
        c.pid = Some(1); // running, so neither row can say "not running"

        let none = rows(root, std::slice::from_ref(&c));
        assert_eq!(none[0]["samples"], 0);
        assert_eq!(
            none[0]["unmeasured"],
            "never metered: no sample of this workload exists"
        );

        append(
            root,
            &c.id,
            &Sample {
                at_unix: 1_000,
                process_started_at_unix: Some(900),
                cpu_usage_usec: Some(0),
                memory_bytes: Some(1024),
                io_read_bytes: None,
                io_write_bytes: None,
                accelerator_busy: None,
            },
            DEFAULT_MAX_SAMPLES,
        )
        .unwrap();

        let one = rows(root, std::slice::from_ref(&c));
        assert_eq!(one[0]["samples"], 1);
        assert_eq!(
            one[0]["unmeasured"],
            "one sample so far: a quantity needs two"
        );
        assert!(
            one[0].get("core_seconds").is_none(),
            "one sample still bounds no quantity: {}",
            one[0]
        );
    }

    fn sample(at: u64, cpu: u64, mem: u64) -> Sample {
        Sample {
            at_unix: at,
            process_started_at_unix: Some(1000),
            cpu_usage_usec: Some(cpu),
            memory_bytes: Some(mem),
            io_read_bytes: Some(0),
            io_write_bytes: Some(0),
            accelerator_busy: None,
        }
    }

    #[test]
    fn a_sample_round_trips_through_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let s = sample(100, 5_000_000, 64 << 20);
        append(dir.path(), "abc", &s, DEFAULT_MAX_SAMPLES).unwrap();
        assert_eq!(read(dir.path(), "abc"), vec![s]);
    }

    #[test]
    fn a_missing_number_stays_absent_and_never_becomes_zero() {
        // A rootless leaf without a delegated io controller has no io.stat, and
        // a zero there would read as "no disk activity".
        let dir = tempfile::tempdir().unwrap();
        let s = Sample {
            at_unix: 1,
            process_started_at_unix: None,
            cpu_usage_usec: Some(10),
            memory_bytes: None,
            io_read_bytes: None,
            io_write_bytes: None,
            accelerator_busy: None,
        };
        append(dir.path(), "abc", &s, DEFAULT_MAX_SAMPLES).unwrap();
        let line = std::fs::read_to_string(ledger_path(dir.path(), "abc")).unwrap();
        assert!(!line.contains("ioReadBytes"), "{line}");
        assert!(!line.contains("io_read_bytes"), "{line}");
        assert_eq!(read(dir.path(), "abc")[0].io_read_bytes, None);
    }

    #[test]
    fn a_missed_tick_costs_resolution_and_not_correctness() {
        // The property that makes a timer-driven sampler with no daemon honest:
        // two samples an hour apart answer the same total as sixty one minute
        // apart, because what is stored is a counter and not a rate.
        let dense: Vec<Sample> = (0..61)
            .map(|i| sample(i * 60, i * 1_000_000, 1 << 20))
            .collect();
        let sparse = [dense[0].clone(), dense[60].clone()];

        let dense_total: f64 = dense
            .windows(2)
            .filter_map(|w| w[1].core_seconds_since(&w[0]))
            .sum();
        let sparse_total = sparse[1].core_seconds_since(&sparse[0]).unwrap();
        assert_eq!(dense_total, sparse_total);
        assert_eq!(sparse_total, 60.0);
    }

    #[test]
    fn a_restart_is_visible_instead_of_underflowing() {
        let before = sample(100, 9_000_000, 1 << 20);
        let mut after = sample(200, 1_000_000, 1 << 20);
        // Same pid lifetime, but the counter went backwards: the cgroup was
        // recreated. Subtracting would have underflowed into a vast fiction.
        assert!(after.counters_reset_since(&before));
        assert_eq!(after.core_seconds_since(&before), None);

        // And the other signal on its own: the counter grew, but the process
        // behind it is a different one.
        after.cpu_usage_usec = Some(20_000_000);
        after.process_started_at_unix = Some(1500);
        assert!(after.counters_reset_since(&before));
        assert_eq!(after.core_seconds_since(&before), None);
    }

    #[test]
    fn memory_is_integrated_as_an_area_because_a_level_cannot_be_differenced() {
        let a = sample(0, 0, 100);
        let b = sample(10, 0, 300);
        // Trapezoid: (100 + 300) / 2 * 10 seconds.
        assert_eq!(b.byte_seconds_since(&a), Some(2000.0));
        // Two readings at the same instant bound no area at all.
        assert_eq!(
            sample(5, 0, 100).byte_seconds_since(&sample(5, 0, 400)),
            Some(0.0)
        );
    }

    #[test]
    fn the_line_cap_keeps_the_most_recent_samples() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            append(dir.path(), "abc", &sample(i, i * 10, 1), 4).unwrap();
        }
        let kept = read(dir.path(), "abc");
        assert_eq!(kept.len(), 4);
        // The newest, not the oldest: a right-sizing decision reads from the end.
        assert_eq!(kept.first().unwrap().at_unix, 6);
        assert_eq!(kept.last().unwrap().at_unix, 9);
        // And the trim left no temporary file behind.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("finops").join("usage"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "a .tmp survived the trim");
    }

    #[test]
    fn a_cap_of_zero_is_read_as_one_rather_than_emptying_the_ledger() {
        // A cap of zero would make `append` a no-op that still costs a write:
        // the honest floor is the sample just taken.
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), "abc", &sample(1, 1, 1), 0).unwrap();
        assert_eq!(read(dir.path(), "abc").len(), 1);
    }

    #[test]
    fn retention_drops_what_is_older_and_removes_a_ledger_left_empty() {
        let dir = tempfile::tempdir().unwrap();
        for at in [10, 20, 30] {
            append(dir.path(), "keep", &sample(at, at, 1), 100).unwrap();
        }
        append(dir.path(), "gone", &sample(5, 5, 1), 100).unwrap();

        let dropped = retain_since(dir.path(), 20).unwrap();
        assert_eq!(dropped, 2, "the 10 of `keep` and the 5 of `gone`");
        assert_eq!(
            read(dir.path(), "keep")
                .iter()
                .map(|s| s.at_unix)
                .collect::<Vec<_>>(),
            vec![20, 30]
        );
        // A ledger with nothing left is removed, not kept as an empty file.
        assert!(!ledger_path(dir.path(), "gone").exists());
    }

    #[test]
    fn an_unparseable_line_is_skipped_on_read_and_dropped_on_retention() {
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), "abc", &sample(30, 1, 1), 100).unwrap();
        let path = ledger_path(dir.path(), "abc");
        let mut content = std::fs::read_to_string(&path).unwrap();
        content.push_str("{not json\n");
        std::fs::write(&path, &content).unwrap();

        // A ledger truncated by a full disk still answers for what it has.
        assert_eq!(read(dir.path(), "abc").len(), 1);
        assert_eq!(retain_since(dir.path(), 0).unwrap(), 1, "the broken line");
        assert_eq!(read(dir.path(), "abc").len(), 1);
    }

    #[test]
    fn a_workload_that_is_gone_stops_being_metered() {
        let dir = tempfile::tempdir().unwrap();
        append(dir.path(), "alive", &sample(1, 1, 1), 100).unwrap();
        append(dir.path(), "dead", &sample(1, 1, 1), 100).unwrap();
        let swept = forget_gone(dir.path(), &["alive".to_string()]);
        assert_eq!(swept, 1);
        assert!(ledger_path(dir.path(), "alive").exists());
        assert!(!ledger_path(dir.path(), "dead").exists());
    }

    #[test]
    fn the_sweeps_are_quiet_on_a_node_that_never_sampled() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(forget_gone(dir.path(), &[]), 0);
        assert_eq!(retain_since(dir.path(), 99).unwrap(), 0);
        assert!(read(dir.path(), "nothing").is_empty());
    }
}
