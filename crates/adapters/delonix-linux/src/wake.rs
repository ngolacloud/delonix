//! Waking a workload whose memory somebody else may have taken (ADR-0150 D4).
//!
//! A workload that went to sleep gave its resident set back, and the node was free
//! to lend it. When a client wakes it, the memory may not be there. The rule the
//! owner chose, in order:
//!
//! 1. enough is free: start;
//! 2. not enough, and putting workloads to sleep that have ALREADY earned it would
//!    cover the difference: do that, then start;
//! 3. otherwise wait, up to the caller's deadline, and then fail with the numbers.
//!
//! **A workload that is working is never stopped for another one.** That is why
//! step 2 takes the reclaim pass's own plan ([`crate::finops_reclaim`]) and nothing
//! wider: the same opt-in, the same hour of evidence, the same «no client
//! connected».

/// What to do about the memory a wake needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Room {
    Enough,
    /// Indexes, into the list given, of the idle workloads to put to sleep first.
    Sleep(Vec<usize>),
    Wait,
}

/// Decides between the three. PURE.
///
/// `need` is what the workload held when it went to sleep, `idle` what each eligible
/// workload would give back. The largest go first, so as few as possible are
/// stopped. When all of them together do not cover the difference NONE is stopped:
/// that would end processes without letting anybody start.
pub fn room(need: u64, free: u64, idle: &[u64]) -> Room {
    if free >= need {
        return Room::Enough;
    }
    let mut by_size: Vec<usize> = (0..idle.len()).filter(|i| idle[*i] > 0).collect();
    by_size.sort_by_key(|i| std::cmp::Reverse(idle[*i]));
    let mut have = free;
    let mut chosen = Vec::new();
    for i in by_size {
        have = have.saturating_add(idle[i]);
        chosen.push(i);
        if have >= need {
            return Room::Sleep(chosen);
        }
    }
    Room::Wait
}

/// Memory a new workload could take right now, in bytes: the smaller of what the
/// engine's budget and the host have left. `None` when neither can be read, and then
/// there is nothing to hold a wake back with.
pub fn free_memory() -> Option<u64> {
    let budget = crate::slice_path().and_then(|slice| {
        let read = |f: &str| std::fs::read_to_string(format!("{slice}/{f}")).ok();
        budget_free(
            &read("memory.max")?,
            &read("memory.current")?,
            &read("memory.stat").unwrap_or_default(),
        )
    });
    let host = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| host_available(&t));
    match (budget, host) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// What a cgroup has left under its ceiling. PURE. `None` with no ceiling (`max`).
///
/// Inactive page cache counts as free: the kernel drops it under pressure, and
/// counting it as used would make a node that merely READ files look full.
fn budget_free(max: &str, current: &str, stat: &str) -> Option<u64> {
    let max: u64 = max.trim().parse().ok()?;
    let current: u64 = current.trim().parse().ok()?;
    let cache: u64 = stat
        .lines()
        .find_map(|l| l.strip_prefix("inactive_file "))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    Some(max.saturating_sub(current.saturating_sub(cache)))
}

/// What a workload holds and cannot run without, in bytes: anonymous and shared
/// memory. `None` when its cgroup cannot be read.
///
/// Not `memory.current`: that includes the files it has read, which the kernel
/// drops when somebody needs the room. Asking for them back would keep a service
/// asleep for memory it does not need.
pub fn held(cgroup: &str) -> Option<u64> {
    held_in(&std::fs::read_to_string(format!("{cgroup}/memory.stat")).ok()?)
}

fn held_in(stat: &str) -> Option<u64> {
    let field = |name: &str| -> Option<u64> {
        stat.lines().find_map(|l| {
            let (key, value) = l.split_once(' ')?;
            (key == name).then(|| value.trim().parse().ok())?
        })
    };
    Some(field("anon")? + field("shmem").unwrap_or(0))
}

fn host_available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kib * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_that_fits_stops_nobody() {
        assert_eq!(room(100, 100, &[500]), Room::Enough);
        assert_eq!(room(0, 0, &[500]), Room::Enough);
    }

    #[test]
    fn as_few_idle_workloads_as_possible_make_room() {
        assert_eq!(room(100, 40, &[10, 70, 20]), Room::Sleep(vec![1]));
        assert_eq!(room(100, 20, &[10, 70, 20]), Room::Sleep(vec![1, 2]));
    }

    /// Stopping what does not help is the one outcome worse than waiting.
    #[test]
    fn nobody_is_stopped_when_it_would_not_be_enough() {
        assert_eq!(room(100, 10, &[10, 70]), Room::Wait);
        assert_eq!(room(100, 99, &[]), Room::Wait);
        assert_eq!(room(100, 99, &[0]), Room::Wait);
    }

    #[test]
    fn page_cache_nobody_uses_is_free_and_no_ceiling_is_no_answer() {
        let stat = "anon 10\ninactive_file 300\nactive_file 50\n";
        assert_eq!(budget_free("1000\n", "700\n", stat), Some(600));
        assert_eq!(budget_free("1000", "700", ""), Some(300));
        assert_eq!(budget_free("1000", "1200", ""), Some(0));
        assert_eq!(budget_free("max\n", "700", stat), None);
    }

    #[test]
    fn what_a_workload_holds_leaves_the_page_cache_out() {
        let stat = "anon 10\nfile 900\nshmem 5\nanon_thp 77\n";
        assert_eq!(held_in(stat), Some(15));
        assert_eq!(held_in("anon 10\n"), Some(10));
        assert_eq!(held_in("file 1\n"), None);
    }

    #[test]
    fn the_host_answer_is_mem_available() {
        let t = "MemTotal: 8000 kB\nMemFree: 1 kB\nMemAvailable:    2048 kB\n";
        assert_eq!(host_available(t), Some(2048 * 1024));
        assert_eq!(host_available("MemTotal: 8000 kB\n"), None);
    }
}
