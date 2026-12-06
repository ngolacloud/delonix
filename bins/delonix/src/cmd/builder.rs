//! `delonix builder prune` — reclaim the build cache, and only the build
//! cache.
//!
//! # Why a verb of its own, when `system prune` already sweeps it
//!
//! The same reason `image prune` and `volume prune` exist beside the global
//! one: an operator who wants the build cache back does not want everything
//! else that `system prune` takes with it. `system prune --build-cache` is
//! the whole sweep plus the cache, so asking for the cache alone meant
//! accepting the removal of every stopped container and unused image in the
//! same breath — or deleting `build-cache/` by hand, which is what people did.
//!
//! The spelling follows `docker builder prune` deliberately: the operator
//! arriving from Docker has the command in their fingers, and a different
//! name for the same idea is a tax with nothing on the other side.
//!
//! # What is swept, and by what rule
//!
//! Entries nothing has used in [`super::prune::BUILD_CACHE_TTL_DAYS`] days,
//! plus every `.<hash>.<pid>.tmp` left by a build interrupted mid-write
//! (debris no future build can find, whatever its age). `--all` drops the age
//! rule and takes the lot; `--filter until=<duration>` replaces it with one of
//! the operator's own.
//!
//! The clock is LAST USE, not creation: a content-addressed cache has no
//! dangling entries, so age alone would evict exactly the hot base layer
//! three projects rebuild against. `super::prune::BUILD_CACHE_TTL_DAYS`
//! carries the full reasoning.
//!
//! # Nothing here deletes an image, a container or a volume
//!
//! This command cannot take anything that is not rebuildable. That is the
//! whole reason it can be reached for without reading its help first, and why
//! `--force` here is a smaller promise than `--force` on the global sweep.

use clap::Subcommand;
use delonix_model::{Error, Result};

#[derive(Debug, Subcommand)]
pub enum BuilderCmd {
    /// Reclaim the build cache.
    ///
    /// Removes the entries no build has used in the last 7 days, and the
    /// debris of builds interrupted mid-write. Images, containers and
    /// volumes are never touched: everything here is rebuildable.
    Prune {
        /// Skip the confirmation prompt (REQUIRED when stdin is not a terminal).
        #[arg(short, long)]
        force: bool,
        /// Every entry, whatever its age — not just the ones past the 7-day
        /// last-use window.
        ///
        /// The flag to reach for when the disk is full NOW: the single
        /// biggest reclaimable block is often a cache from yesterday, which
        /// is younger than the window and therefore out of reach without it.
        /// The next build simply repopulates what it needs.
        #[arg(short, long)]
        all: bool,
        /// `until=<duration>` — keep only what was used more recently than
        /// this. `24h`, `7d`, `2w`. Mutually exclusive with `--all`.
        ///
        /// Spelled as `docker builder prune --filter until=…` spells it, and
        /// accepted in the same units, so the command an operator already
        /// knows keeps working here.
        #[arg(long, value_name = "until=DURATION")]
        filter: Option<String>,
        /// Print what would be reclaimed, and reclaim nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Anything else under `builder` — `build`, `bake`, `du`, `ls`: Docker
    /// BuildKit front-ends this engine does not implement.
    ///
    /// Kept reachable rather than left to clap's `unrecognized subcommand`,
    /// which is where this group started life: the whole `builder` group was
    /// a hidden shim whose only job was to meet a ported `docker builder …`
    /// with a pointer at `delonix build`. `prune` became real; the pointer
    /// did not stop being useful for the rest.
    #[command(external_subcommand)]
    Unimplemented(Vec<String>),
}

pub fn run(cmd: BuilderCmd) -> Result<()> {
    match cmd {
        BuilderCmd::Prune {
            force,
            all,
            filter,
            dry_run,
        } => prune(force, all, filter.as_deref(), dry_run),
        BuilderCmd::Unimplemented(args) => {
            let verb = args.first().map(String::as_str).unwrap_or("builder");
            Err(Error::Invalid(format!(
                "`builder {verb}` is a Docker BuildKit front-end this engine does not \
                 implement — it builds with its own engine. Use `delonix build` for a \
                 Dockerfile/Delonixfile (a compose file's `build:` sections are built by \
                 `delonix compose up`), and `delonix builder prune` to reclaim the build \
                 cache. See docs/cli-stability.md."
            )))
        }
    }
}

/// Days from a `--filter until=<duration>`, or an error naming what was
/// wrong. **PURE**, so every accepted and rejected spelling is a test and not
/// a thing to try by hand.
///
/// Only `until=` exists. Docker's other build-cache filters (`id`, `parent`,
/// `type`, `description`, `inuse`, `shared`, `private`) describe a BuildKit
/// cache graph this engine does not have — its cache is one directory of
/// snapshots keyed by hash — and accepting a filter that silently matched
/// everything would be worse than refusing one that cannot be honoured.
fn until_days(filter: &str) -> Result<u64> {
    let bad = |why: &str| {
        Error::Invalid(format!(
            "builder prune --filter: {why} — the only filter this engine's \
             build cache can honour is `until=<duration>`, as in `--filter \
             until=24h`, `until=7d` or `until=2w`"
        ))
    };
    let value = filter
        .strip_prefix("until=")
        .ok_or_else(|| bad(&format!("`{filter}` is not `until=<duration>`")))?;
    let (digits, unit) = value.split_at(
        value
            .find(|c: char| !c.is_ascii_digit())
            .ok_or_else(|| bad(&format!("`{value}` has no unit (h, d or w)")))?,
    );
    let n: u64 = digits
        .parse()
        .map_err(|_| bad(&format!("`{value}` does not start with a number")))?;
    // Hours round UP to a day: the sweep's unit is the day, and rounding down
    // would turn `until=36h` into `until=1d` and delete an entry the operator
    // asked to keep. Erring towards keeping is the only safe direction for a
    // destructive sweep.
    match unit {
        "h" => Ok(n.div_ceil(24)),
        "d" => Ok(n),
        "w" => Ok(n * 7),
        other => Err(bad(&format!(
            "`{other}` is not a unit this accepts (h, d, w)"
        ))),
    }
}

fn prune(force: bool, all: bool, filter: Option<&str>, dry_run: bool) -> Result<()> {
    if all && filter.is_some() {
        return Err(Error::Invalid(
            "builder prune: --all and --filter until=… ask for different things \
             (everything, versus everything older than a date). Pass one."
                .into(),
        ));
    }
    let max_age_days = match (all, filter) {
        (true, _) => None,
        (false, Some(f)) => Some(until_days(f)?),
        (false, None) => Some(super::prune::BUILD_CACHE_TTL_DAYS),
    };

    let root = super::util::state_root();
    let (doomed, total) = super::prune::plan_build_cache_aged(&root, max_age_days);
    if doomed.is_empty() {
        println!("{}", super::po::t("Total reclaimed space: 0 B"));
        return Ok(());
    }

    // Two whole sentences rather than one with `entr(y/ies)` in it: the count
    // is not always plural, and a slash inside a word is not a form any
    // language has. Picking the sentence here also leaves each one translatable
    // on its own, which an interpolated suffix is not.
    let preview = if doomed.len() == 1 {
        super::po::tf(
            "This will remove 1 build-cache entry, freeing {size}. Images, containers and volumes are not touched.",
            &[("size", &total.fmt())],
        )
    } else {
        super::po::tf(
            "This will remove {n} build-cache entries, freeing {size}. Images, containers and volumes are not touched.",
            &[("n", &doomed.len().to_string()), ("size", &total.fmt())],
        )
    };
    if dry_run {
        println!("{preview}");
        println!("{}", super::po::t("--dry-run: nothing was removed."));
        return Ok(());
    }
    if !super::prune::confirm(
        force,
        super::po::t(
            "`builder prune` removes build-cache entries — pass --force to confirm when not on a terminal",
        ),
        Some(preview),
        super::po::t("Continue? [y/N]"),
    )? {
        return Ok(());
    }

    let ((n, freed), mut names) = super::prune::sweep_build_cache_aged(&root, max_age_days);
    // `readdir` order is the filesystem's, not anybody's: the same cache swept
    // twice would list the same entries in a different order, and an operator
    // diffing two runs would read noise as change. Sorting costs nothing on a
    // list this size and makes the output reproducible.
    names.sort_unstable();
    if !names.is_empty() {
        println!("{}", super::po::t("Deleted build cache objects:"));
        for name in &names {
            println!("{name}");
        }
        println!();
    }
    // The count is printed beside the size because they can disagree, and the
    // disagreement is the interesting part: an entry whose `rootfs/` holds
    // SUBUID-owned directories can resist removal, and `sweep_build_cache`
    // counts only what actually left the disk. A total with no count hides
    // that; a count with no total hides whether the disk came back.
    println!(
        "{}",
        if n == 1 {
            super::po::tf(
                "Total reclaimed space: {size} (1 entry)",
                &[("size", &freed.fmt())],
            )
        } else {
            super::po::tf(
                "Total reclaimed space: {size} ({n} entries)",
                &[("size", &freed.fmt()), ("n", &n.to_string())],
            )
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::until_days;

    #[test]
    /// Every unit, and the rounding direction that matters.
    fn until_accepts_the_three_units_and_rounds_hours_up() {
        assert_eq!(until_days("until=7d").unwrap(), 7);
        assert_eq!(until_days("until=2w").unwrap(), 14);
        assert_eq!(until_days("until=24h").unwrap(), 1);
        // 36h is a day and a half: rounding DOWN to 1 would delete an entry
        // used 30 hours ago, which the operator asked to keep.
        assert_eq!(until_days("until=36h").unwrap(), 2);
        assert_eq!(until_days("until=1h").unwrap(), 1);
        assert_eq!(until_days("until=0d").unwrap(), 0);
    }

    #[test]
    /// A filter this engine cannot honour is refused, never silently widened
    /// into one that matches everything.
    fn until_refuses_what_it_cannot_honour() {
        for bad in [
            "id=abc",    // a BuildKit filter; no graph here to match it against
            "until=7",   // no unit
            "until=7y",  // not a unit this accepts
            "until=",    // nothing at all
            "7d",        // the value without the key
            "until=abc", // not a number
        ] {
            let err = until_days(bad).unwrap_err().to_string();
            assert!(
                err.contains("until=<duration>"),
                "{bad}: the error must name the one filter that works, got: {err}"
            );
        }
    }
}
