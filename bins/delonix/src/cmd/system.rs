//! `delonix system` — the engine itself: events, state and disk usage.
//!
//! It is a GROUP, not standalone commands: `events`/`info`/`df` are about the
//! engine, not about a particular container or image — just like docker
//! (`docker system ...`). Whatever is per-object stays in the object's group
//! (`container stats`, `image ls`). `namespace` and `boot` moved in here
//! (B2 of the CLI restructuring, from top-level and from `net boot`): both
//! are properties of the ENGINE, not of one resource group.

use clap::Subcommand;
use delonix_linux::{self as runtime};
use delonix_model::{Error, Result};
use delonix_node::events;
use delonix_state::Store;

use super::util::{open_stores, state_root};

#[derive(Subcommand)]
pub enum SystemCmd {
    /// Engine events (create/start/die/remove/…), from oldest to most recent.
    ///
    /// With no daemon, the log is a shared append-only file — each command
    /// appends its own line (see `delonix_node::events`).
    Events {
        /// Follow continuously (Ctrl-C to exit).
        #[arg(short, long, visible_short_alias = 'w')]
        follow: bool,
        /// Show only the last N (default: all).
        #[arg(short = 'n', long)]
        tail: Option<usize>,
        /// Output format: `table` (default) or `json` (ADR-0005). With `-f`, `json` streams ONE OBJECT PER LINE (JSONL) — a JSON array would never close on a stream
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
    },
    /// Engine state: rootless?, cgroup delegation, network infra, counts.
    Info,
    /// What each capability promises, and the EVIDENCE for it.
    ///
    /// A maturity level without evidence is an opinion with a badge, so every
    /// row names something a reader can go and check — a gate that runs, a
    /// measurement with a date, a conformance number with its suite. A test
    /// refuses a row whose evidence is empty.
    Features(super::features::FeaturesArgs),
    /// Check the HOST prerequisites this engine needs, and say how to fix each.
    ///
    /// `info` reports state and `setup` fixes cgroup delegation. This answers a
    /// third question — «is this host able to do what the engine promises?» —
    /// and it exists because several of those promises fail SILENTLY when a
    /// prerequisite is missing. Read-only: it changes nothing.
    Doctor {
        /// Exit non-zero when a check fails, for a CI or provisioning gate.
        #[arg(long)]
        strict: bool,
    },
    /// Diagnose — and, with `--delegate`, fix — cgroup delegation.
    ///
    /// It is the prerequisite for `--memory`/`--cpus` to mean
    /// anything. Without it `container run` REFUSES them (exit 69) rather than
    /// start a container with no limit; `DELONIX_ALLOW_UNENFORCED_LIMITS=1` runs
    /// it unenforced. This command says which, and fixes it.
    Setup {
        /// Apply the fix instead of only reporting it. Writing the system-wide
        /// drop-in needs root; the per-session remedy never does.
        #[arg(long)]
        delegate: bool,
    },
    /// How much this host has, how much the engine can actually enforce, and
    /// what is under pressure right now.
    ///
    /// `info` says whether there IS delegation and `doctor` says whether the
    /// prerequisites are met. Neither says WHICH controllers were delegated,
    /// and that is the question behind a whole class of silent failures: a
    /// `--cpuset-cpus` or an `--io-max` on a host without those controllers
    /// would set no limit at all, so `container run` refuses it. This names
    /// those flags. Read-only.
    Resources {
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
        /// Exit non-zero on a `config` or `capacity` finding, for a fleet gate.
        ///
        /// Never on a `load` one: pressure is what this minute looks like, and
        /// a gate that goes red because somebody ran a build teaches everyone
        /// to ignore it.
        #[arg(long)]
        strict: bool,
    },
    /// The raw counters: containers/VMs/networks/volumes/images, memory, network, disk.
    ///
    /// Not an alias of `dash --json`: that one returns `DashData` (tiles,
    /// rows, problems — shaped for the TUI). This returns the `DashSummary`
    /// the dashboard and the Prometheus `/metrics` endpoint are already
    /// BOTH built from (`delonix-mgmt::dashstats::collect`) — the numbers,
    /// with no dashboard formatting, for a script that wants a snapshot
    /// without spinning up `serve api` and scraping it.
    Metrics {
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
    },
    /// Give the contended CPU back to the workloads that are waiting for it.
    ///
    /// Reads pressure, finds the workload CAUSING it (the biggest consumer —
    /// not the one with the highest stall, which is the victim), halves its
    /// `cpu.weight`, and gives it back when the contention passes. `cpu.weight`
    /// is a SHARE, not a cap: with nothing to compete against, a throttled
    /// workload still gets the whole machine. Nothing is ever killed or paused.
    ///
    /// Prints the plan and changes nothing unless `--apply` is given.
    Regulate {
        /// Carry the plan out. Without it this is a report.
        #[arg(long)]
        apply: bool,
        /// One decision and exit, for a systemd timer or a cron.
        #[arg(long)]
        once: bool,
        /// Seconds between decisions when looping.
        #[arg(long, default_value_t = 30)]
        interval: u64,
        /// Never take a workload's `cpu.weight` below this.
        #[arg(long, default_value_t = 20)]
        floor: u64,
        /// Install a systemd timer that runs one decision every `--interval`
        /// seconds, and exit.
        ///
        /// A timer and not a daemon, on purpose: this engine is daemonless by
        /// design, and a resident process would need its own ADR. What the
        /// timer fixes is the other half of the problem — a regulator nobody
        /// starts regulates nothing.
        #[arg(long = "install-timer")]
        install_timer: bool,
        /// Remove the timer this command installed, and exit.
        #[arg(long = "uninstall-timer")]
        uninstall_timer: bool,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
    },
    /// Meter what this node's workloads actually consume (ADR-0129).
    ///
    /// A ceiling can then be set from evidence instead of from a guess.
    ///
    /// Writes one line per workload per pass into a bounded usage ledger under
    /// the state root: CUMULATIVE counters, never rates, so the reader
    /// differences two lines and a missed pass costs resolution and never
    /// correctness. The engine keeps no history otherwise — `system regulate`
    /// decides from the last sixty seconds on purpose, and sixty seconds
    /// right-sizes a nightly batch job to its 03:00 footprint.
    ///
    /// Quantities only: core-seconds and byte-seconds leave here, a price never
    /// enters. What that costs is for whatever runs above this engine.
    ///
    /// Prints the ledger's state and writes nothing unless `--sample` is given.
    Finops {
        /// Sample every running workload and append what it has consumed.
        ///
        /// Without it this command reports what the ledger already holds and
        /// writes nothing. With it and WITHOUT `--once` it keeps sampling
        /// every `--interval` seconds until interrupted, the way `system
        /// regulate --apply` does; `--sample --once` is the single pass a
        /// timer fires.
        #[arg(long)]
        sample: bool,
        /// Hand an idle workload's share back to the pool, and give it back
        /// the moment it works again (ADR-0129 D4).
        ///
        /// The two SOFT knobs the regulator uses: `cpu.weight`, which is a
        /// share and not a ceiling, and `memory.high`, which slows and never
        /// kills. The memory ceiling and the CPU ceiling are never touched.
        ///
        /// And it STOPS an idle workload that carries an activation endpoint,
        /// which gives back its whole resident set; one without an endpoint is
        /// never stopped, since nothing would start it again.
        ///
        /// Slow in, fast out: a squeeze needs an hour of ledger, a release
        /// needs one interval of work. Idle means the hour that ENDS now, on
        /// the CPU and on any GPU the workload holds; a GPU that cannot be read
        /// counts as busy. A workload is never stopped while a client is
        /// connected to it. Shows the plan; `--apply` carries it
        /// out.
        #[arg(long)]
        reclaim: bool,
        /// Carry the reclaim plan out instead of only showing it.
        #[arg(long)]
        apply: bool,
        /// One pass and exit, for a systemd timer or a cron.
        #[arg(long)]
        once: bool,
        /// Seconds between passes when looping.
        #[arg(long, default_value_t = 60)]
        interval: u64,
        /// Install a systemd timer that takes one sample every `--interval`
        /// seconds, and exit.
        ///
        /// A timer and not a daemon, for the reason `system regulate` gives:
        /// this engine is daemonless by design. What the timer fixes is that a
        /// meter nobody starts meters nothing.
        ///
        /// It only meters. With `--reclaim --apply` the same timer also carries
        /// the reclaim plan out after each sample, so idle workloads hibernate
        /// without anybody asking. Installing it again without those two flags
        /// keeps the meter and turns that off.
        #[arg(long = "install-timer")]
        install_timer: bool,
        /// Remove the timer this command installed, and exit.
        #[arg(long = "uninstall-timer")]
        uninstall_timer: bool,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
    },
    /// Disk usage by area (images, containers, volumes, VM images).
    Df,
    /// Point-in-time capture of this node's whole state — `create` saves it
    /// into one archive, `restore` puts it back.
    ///
    /// Same vocabulary as `vm snapshot`/`volume snapshot`: a point-in-time
    /// capture, scoped here to the whole node instead of one resource.
    /// Renamed from the top-level `system backup`/`system restore` (which
    /// collided by name, not by scope, with the unrelated `backup` group —
    /// one resource's data, never the node's) — the two scopes stay exactly
    /// as separate as they always were, only the shared word is gone.
    Snapshot {
        #[command(subcommand)]
        action: SystemSnapshotCmd,
    },
    /// One redacted, offline file an operator can hand to whoever has to help.
    ///
    /// Collects the read-only reports this CLI already serves — `info`,
    /// `doctor --strict`, `features`, `df`, `resources`, `metrics`, the
    /// provider table and the four record listings — into one `tar.gz` with a
    /// manifest. It reads no file of its own, so `secrets/`, `auth.json`, the
    /// tunnel keyring and every volume's data are outside it by construction;
    /// what it does collect has every `KEY=value` value and every
    /// `scheme://user:password@host` password replaced, and the count of what
    /// was removed printed. It never reaches the network.
    SupportBundle {
        /// Where to write it (default: `delonix-support-<host>-<instant>.tar.gz`).
        #[arg(short = 'o', long = "output")]
        output: Option<String>,
        /// Also collect the last N events. Left out, the event log — the one
        /// report whose size is unbounded — is not collected at all.
        #[arg(long = "events", value_name = "N")]
        events: Option<usize>,
        /// Collect WITHOUT redacting. Environment values and URL passwords
        /// then sit in the file in the clear.
        #[arg(long = "no-redact")]
        no_redact: bool,
    },
    /// Upgrade this Delonix to a published release, or go back to the previous one.
    ///
    /// Replaces the `delonix` you are running and the servers installed beside
    /// it. The release has to carry the signature of the Delonix key. The new
    /// version is then checked on this node, and taken back if it does not work.
    /// Containers keep running.
    ///
    /// It changes no package and no host setting; `delonix system doctor` says
    /// what the host lacks. On macOS and Windows the same command upgrades the
    /// client and the engine inside its guests.
    Upgrade(super::upgrade::UpgradeArgs),
    /// Host virtualization: hypervisor, KVM, virtio — and what there is to tune.
    Virt {
        /// Apply the recommended tuning (needs root).
        #[arg(long)]
        tune: bool,
    },
    /// Reclaim space taken by what nothing uses any more.
    ///
    /// Removes stopped containers, unused images, CAS blobs nobody
    /// references, empty cgroups and — the biggest space saver — **orphan
    /// container directories** (from nodes/containers that died abruptly
    /// without `rm`, with no registry entry).
    Prune {
        /// Skip the confirmation prompt (REQUIRED when stdin is not a terminal).
        #[arg(short = 'f', long)]
        force: bool,
        /// Also remove unused images that DO have a tag (not just the dangling ones).
        #[arg(short, long)]
        all: bool,
        /// Also reclaim the ENTIRE build cache now, ignoring the 7-day
        /// last-use TTL that `prune` otherwise honours. Implied by `--all`.
        ///
        /// The build cache is rebuildable content and is often the single
        /// biggest reclaimable block, yet the TTL can hold a day-old 6 GiB out
        /// of reach: this is the on-demand counterpart of deleting the
        /// `build-cache/` directory by hand, which `system df` used to be the
        /// only way to suggest. The next build simply repopulates what it needs.
        #[arg(long = "build-cache")]
        build_cache: bool,
        /// SCHEDULED mode: reclaim only when the disk is at or above
        /// `--threshold`, and do nothing at all below it.
        ///
        /// This is the flag that makes `system prune` safe to put in a timer.
        /// Below the threshold it exits 0 having changed nothing, and that is
        /// SUCCESS, not a no-op to be fixed: pruning every night by habit
        /// deletes images that get pulled again in the morning, which costs
        /// bandwidth and start-up time and reclaims nothing that was a problem.
        ///
        /// It implies `--force` — an unattended sweep has nobody to answer a
        /// prompt — and it never touches volumes (see `volume prune`).
        ///
        /// It never removes a registered container either, running or
        /// stopped: it reclaims only debris (orphan directories, unreferenced
        /// blobs and layers, dangling images). A stopped container is not an
        /// unwanted one — after a reboot every `--restart always` container is
        /// stopped until its boot unit runs. Remove those with
        /// `container prune` or an interactive `system prune`.
        #[arg(long)]
        auto: bool,
        /// Occupancy percentage at or above which `--auto` acts.
        ///
        /// Measured the way `df` measures it, on the filesystem holding the
        /// engine's state. Keep it BELOW the threshold of whatever alerts on
        /// the same disk: the GC has to act before someone is woken up, and
        /// with equal numbers the alert always arrives first and the GC looks
        /// useless.
        #[arg(long, default_value_t = 75, requires = "auto", value_parser = clap::value_parser!(u8).range(1..=100))]
        threshold: u8,
        /// Print what this sweep WOULD take, split by category, and take
        /// nothing.
        ///
        /// The split is the reason it exists. `prune` mixes two different
        /// things in one verb — resources somebody DECLARED (stopped
        /// containers, tagged images) and debris that never had a record
        /// (orphan directories, unreferenced blobs) — and only the second is
        /// safe to hand to a timer. Whoever arms `--auto` has to be able to see
        /// which half it would touch first.
        ///
        /// Combines with `--auto`: it then also says whether the threshold gate
        /// would let the sweep run at all right now.
        ///
        /// The three network reapers (orphan slirps, ingress refs, host ports)
        /// are NOT previewed — they compute and act in one call inside
        /// `delonix-sdn`. None of them frees a byte of disk, so everything that
        /// reclaims space is in the report.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Active network connections per container (via conntrack).
    ///
    /// Who comes in, who goes out, and between containers. Refreshes
    /// continuously (see `--no-stream`).
    Monitor {
        /// Milliseconds between refreshes (minimum 300).
        #[arg(long, default_value_t = 1000)]
        interval: u64,
        /// One sample and exit (without clearing the screen or repeating).
        #[arg(long = "no-stream")]
        no_stream: bool,
    },
    /// Thermal governor for Delonix's CPU budget. Runs continuously (see
    /// `--once`).
    ///
    /// Lowers the budget when the CPU heats up and restores it when it cools
    /// down.
    Thermal {
        /// Temperature (°C) at or above which it cools down.
        #[arg(long, default_value_t = 85)]
        high: u64,
        /// Temperature (°C) below which it restores.
        #[arg(long, default_value_t = 70)]
        low: u64,
        /// Minimum CPU percentage it drops to.
        #[arg(long, default_value_t = 40)]
        floor: u64,
        /// Seconds between readings.
        #[arg(long, default_value_t = 5)]
        interval: u64,
        /// One reading and exit (for cron/scripts, instead of the loop).
        #[arg(long)]
        once: bool,
    },
    // A namespace has no record of its own — it exists while something is in
    // it — so there is deliberately no `create`/`rm`: an empty namespace would
    // be a resource with a lifecycle, and that is an ADR, not a listing. Said
    // in the `about` (one paragraph, so `about == long_about`) rather than a
    // second paragraph: the catalog looks the rendered string up VERBATIM, and
    // a multi-paragraph help comes out untranslated under `--l18n=pt`.
    /// Isolation namespaces: ls/describe — a namespace exists while something is in it, so there is no create/rm.
    Namespace {
        #[command(subcommand)]
        action: super::namespace::NamespaceCmd,
    },
    // Moved here from `net boot` (B2 of the CLI restructuring): this is about
    // the ENGINE surviving a reboot, not about SDN plumbing. Kept as a plain
    // comment and not a second doc paragraph — same reason as `Namespace`
    // above: `about == long_about` is what keeps the catalog lookup exact.
    /// Boot persistence: systemd units so containers come back up after a reboot.
    Boot {
        #[command(subcommand)]
        action: super::boot::BootCmd,
    },
}

#[derive(Subcommand)]
pub enum SystemSnapshotCmd {
    /// Save this node's state into one archive.
    ///
    /// By default it packs what CANNOT be reconstructed: the registries, IPAM,
    /// secrets, `auth.json`, cluster PKI, HTTPRoute config and the event log.
    /// The heavy, re-obtainable areas are opt-in, and the live plumbing of a
    /// running node (pidfiles, sockets, locks) never travels — a resurrected
    /// `holder.pid` makes the engine report a holder that does not exist.
    Create {
        /// Where to write the archive (default: `delonix-backup-<UTC>.tar.gz`
        /// in the current directory). Always created 0600.
        #[arg(short, long)]
        output: Option<String>,
        /// Also pack the volumes' DATA, via the same mapped snapshot
        /// `volumes snapshot` uses. This is the only area that can be hundreds
        /// of GiB.
        #[arg(long)]
        volumes: bool,
        /// Also pack the OCI images (blobs, layers and index) — content-addressed
        /// cache that a registry can serve again.
        #[arg(long)]
        images: bool,
        /// Also pack the VM disk images (gigabytes of qcow2 that `vm pull`
        /// re-fetches). Their metadata always travels.
        #[arg(long = "vm-images")]
        vm_images: bool,
        /// Also pack the vault MASTER KEY. Without it the secrets restore onto
        /// another node as bytes that never decrypt; with it, the archive IS
        /// the vault.
        #[arg(long = "include-master-key")]
        include_master_key: bool,
    },
    /// Put a node's state back from a `system snapshot create` archive.
    ///
    /// Destructive on purpose: the covered set becomes exactly what the archive
    /// holds. It verifies the whole archive BEFORE touching anything, refuses a
    /// format it does not know, refuses to run over live workloads without
    /// `--force`, and proves afterwards that the restored secrets decrypt.
    Restore {
        /// The archive written by `system snapshot create`.
        #[arg(value_hint = clap::ValueHint::FilePath)]
        archive: String,
        /// Restore even with containers/VMs still running (their registry is
        /// replaced underneath them).
        #[arg(short = 'f', long)]
        force: bool,
        /// Say what would change and stop, without writing anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
}

pub fn run(action: SystemCmd) -> Result<()> {
    match action {
        SystemCmd::Events {
            follow,
            tail,
            output,
        } => cmd_events(follow, tail, output),
        SystemCmd::Info => cmd_info(),
        SystemCmd::Features(a) => super::features::run(a),
        SystemCmd::Doctor { strict } => cmd_doctor(strict),
        SystemCmd::Setup { delegate } => cmd_setup(delegate),
        SystemCmd::Df => cmd_df(),
        SystemCmd::Snapshot { action } => match action {
            SystemSnapshotCmd::Create {
                output,
                volumes,
                images,
                vm_images,
                include_master_key,
            } => super::backup::cmd_backup(
                output,
                super::backup::Scope {
                    volumes,
                    images,
                    vm_images,
                    master_key: include_master_key,
                },
                &state_root(),
            ),
            SystemSnapshotCmd::Restore {
                archive,
                force,
                dry_run,
            } => super::backup::cmd_restore(&archive, force, dry_run, &state_root()),
        },
        SystemCmd::SupportBundle {
            output,
            events,
            no_redact,
        } => super::support_bundle::cmd_support_bundle(output, events, no_redact, &state_root()),
        SystemCmd::Upgrade(args) => super::upgrade::run(args),
        SystemCmd::Prune {
            all,
            build_cache,
            force,
            auto,
            threshold,
            dry_run,
        } => cmd_prune(all, build_cache, force, auto, threshold, dry_run),
        SystemCmd::Monitor {
            interval,
            no_stream,
        } => cmd_monitor(interval, no_stream),
        SystemCmd::Resources { output, strict } => cmd_resources(output, strict),
        SystemCmd::Metrics { output } => cmd_metrics(output),
        SystemCmd::Regulate {
            apply,
            once,
            interval,
            floor,
            install_timer,
            uninstall_timer,
            output,
        } => {
            if install_timer || uninstall_timer {
                cmd_regulate_timer(install_timer, interval, floor)
            } else {
                cmd_regulate(apply, once, interval, floor, output)
            }
        }
        SystemCmd::Finops {
            sample,
            reclaim,
            apply,
            once,
            interval,
            install_timer,
            uninstall_timer,
            output,
        } => {
            if install_timer || uninstall_timer {
                cmd_finops_timer(install_timer, reclaim, apply, interval)
            } else if reclaim {
                cmd_finops_reclaim(apply, output)
            } else {
                cmd_finops(sample, once, interval, output)
            }
        }
        SystemCmd::Virt { tune } => cmd_virt(tune),
        SystemCmd::Thermal {
            high,
            low,
            floor,
            interval,
            once,
        } => cmd_thermal(high, low, floor, interval, once),
        SystemCmd::Namespace { action } => super::namespace::run(action),
        SystemCmd::Boot { action } => super::boot::run(action),
    }
}

/// `system monitor` — active network connections per container, via conntrack.
///
/// Reads the host conntrack (`delonix_sdn::list_connections`), mapping each IP
/// to the name of the container that owns it, and classifies each connection: from
/// outside into a container (someone accessing), from a container to the outside (egress), or
/// between containers. Refreshes continuously unless `--no-stream`.
fn cmd_monitor(interval: u64, no_stream: bool) -> Result<()> {
    let (_images, store) = open_stores()?;
    loop {
        let conts = store.list().unwrap_or_default();
        let ip2name: std::collections::HashMap<String, String> = conts
            .iter()
            .filter(|c| c.is_live())
            .filter_map(|c| c.ip.clone().map(|ip| (ip, c.name.clone())))
            .collect();
        // `None` = unmeasured (conntrack absent, or EPERM in rootless): never
        // folded into a real `0` — the module's "unreadable is not zero" rule.
        let conns = delonix_sdn::list_connections(&ip2name);
        let conns_slice: &[delonix_sdn::Connection] = conns.as_deref().unwrap_or(&[]);
        if !no_stream {
            print!("\x1b[2J\x1b[H"); // clear the screen
        }
        println!(
            "delonix monitor — {} {}, {} {}\n",
            ip2name.len(),
            super::po::t("containers"),
            match &conns {
                Some(c) => c.len().to_string(),
                None => "—".to_string(),
            },
            super::po::t("active connections (conntrack)"),
        );
        if ip2name.is_empty() {
            println!(
                "  {}",
                super::output::dim(super::po::t("(no running containers with a network)"))
            );
        }
        let mut ext_in: Vec<&delonix_sdn::Connection> = conns_slice
            .iter()
            .filter(|c| c.kind == "external_in")
            .collect();
        let mut egress: Vec<&delonix_sdn::Connection> =
            conns_slice.iter().filter(|c| c.kind == "egress").collect();
        let internal: Vec<&delonix_sdn::Connection> = conns_slice
            .iter()
            .filter(|c| c.kind == "internal")
            .collect();
        ext_in.sort_by(|a, b| a.container.cmp(&b.container));
        egress.sort_by(|a, b| a.container.cmp(&b.container));
        if !ext_in.is_empty() {
            println!(
                "  ⬇ {}",
                super::po::t("INBOUND → CONTAINER (external access)")
            );
            for c in &ext_in {
                println!(
                    "    {:<22} ← {}:{}/{}",
                    c.container, c.peer, c.port, c.proto
                );
            }
            println!();
        }
        if !egress.is_empty() {
            println!("  ⬆ {}", super::po::t("CONTAINER → OUTBOUND (egress)"));
            for c in &egress {
                println!(
                    "    {:<22} → {}:{}/{}",
                    c.container, c.peer, c.port, c.proto
                );
            }
            println!();
        }
        if !internal.is_empty() {
            println!("  ⇄ {}", super::po::t("BETWEEN CONTAINERS"));
            for c in &internal {
                println!("    {} ↔ {}", c.container, c.peer);
            }
        }
        match &conns {
            // Unmeasured is not "zero connections": say so instead of a silent
            // empty list (neither the holder's nor the host's conntrack read) — #809.
            None => println!(
                "  {}",
                super::output::dim(super::po::t(
                    "(connection count unmeasured — conntrack could not be read in the network holder nor on the host: is the holder up and conntrack installed?)"
                ))
            ),
            Some(c) if c.is_empty() && !ip2name.is_empty() => println!(
                "  {}",
                super::output::dim(super::po::t("(no active connections right now)"))
            ),
            _ => {}
        }
        if no_stream {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(interval.max(300)));
    }
}

/// `system prune` — reclaims disk space.
///
/// Since the per-resource prunes exist, this is the COMPOSITION of them and no
/// longer a second implementation: it calls the same `prune::sweep_*` that
/// `container prune`/`image prune` call. Duplicating a destructive sweep is how
/// two answers to the same question start to diverge.
///
/// The order is not a preference: containers first (removing them is what makes
/// their images and blobs unreferenced), then images, then the empty `dlx-*`
/// networks. **Volumes are deliberately not here** — `docker system prune`
/// leaves them alone too, and removing a volume destroys data that nothing else
/// in this sweep does.
/// Whether the engine's filesystem is full enough for `--auto` to act, saying
/// out loud what it measured either way.
///
/// Both answers print. A scheduled job whose only output is silence is
/// indistinguishable from one that never ran — which is exactly the failure
/// mode a nightly reaper has to avoid, because nobody reads a journal that
/// says nothing.
///
/// Errors when the occupancy cannot be read at all. That is reaper rule 4 (no
/// visibility, defer) with the sign deliberately chosen: a sweep that cannot
/// see how full the disk is must not assume it is full and start deleting, and
/// must not assume it is empty and report success — it has to fail loudly so
/// the timer goes red and somebody looks.
fn above_threshold(threshold: u8) -> Result<bool> {
    let root = super::util::state_root();
    let Some(pct) = super::prune::filesystem_used_pct(&root) else {
        return Err(delonix_model::Error::Invalid(super::po::tf(
            "cannot read the occupancy of the filesystem holding {path} — refusing to reclaim \
             blind",
            &[("path", &root.display().to_string())],
        )));
    };
    if pct < threshold {
        println!(
            "{}",
            super::po::tf(
                "disk at {pct}%, below the {threshold}% threshold — nothing to do",
                &[
                    ("pct", &pct.to_string()),
                    ("threshold", &threshold.to_string()),
                ]
            )
        );
        return Ok(false);
    }
    println!(
        "{}",
        super::po::tf(
            "disk at {pct}%, at or above the {threshold}% threshold — reclaiming",
            &[
                ("pct", &pct.to_string()),
                ("threshold", &threshold.to_string()),
            ]
        )
    );
    Ok(true)
}

/// Renders a [`super::prune::PrunePlan`] as the two halves it is, never as one
/// total.
///
/// A single "would free 12 GiB" line is the number that gets an `--auto` into a
/// unit file, and it is the wrong number to decide on: most of it can sit
/// behind the half that destroys declared resources. So the totals are printed
/// per category and the categories are named, not implied by indentation.
fn print_plan(p: &super::prune::PrunePlan, auto: bool, would_run: bool) {
    if auto {
        println!(
            "{}",
            super::po::t(if would_run {
                "--auto: the threshold gate WOULD let this run now"
            } else {
                "--auto: the threshold gate would NOT let this run now (the report below is what \
                 it would take once it does)"
            })
        );
    }
    if p.is_empty() {
        println!("{}", super::po::t("Nothing to remove."));
        return;
    }

    // Half A: what someone created. Named one by one, since each is a decision.
    println!(
        "{}",
        super::output::bold(super::po::t(
            "Declared — resources someone created; a prune destroys them"
        ))
    );
    let mut declared = super::output::Tally::planned();
    declared
        .add(
            super::po::t("stopped containers"),
            p.containers.len() as u64,
        )
        .add(super::po::t("images"), p.images.len() as u64);
    print_half(&declared, p.bytes_a());
    let names = p
        .containers
        .iter()
        .map(|n| format!("container/{n}"))
        .chain(p.images.iter().map(|n| format!("image/{n}")));
    for name in names {
        println!("     {}", super::output::dim(&name));
    }
    println!();

    // Half B: what never had a record.
    println!(
        "{}",
        super::output::bold(super::po::t(
            "Debris — never had a record; safe for an unattended sweep"
        ))
    );
    let mut debris = super::output::Tally::planned();
    debris
        .add(super::po::t("orphan directories"), p.dirs as u64)
        .add(super::po::t("CAS blobs"), p.blobs as u64)
        .add(super::po::t("unpacked layers"), p.layers as u64)
        .add(super::po::t("build cache entries"), p.build_cache as u64)
        .add(super::po::t("cgroups"), p.cgroups as u64)
        .add(super::po::t("networks"), p.networks as u64);
    print_half(&debris, p.bytes_b());
    println!();

    let mut total = p.bytes_a();
    total.add(p.bytes_b());
    println!(
        "{}",
        super::output::bold(&super::po::tf(
            "Would free {size} if both halves run",
            &[("size", &total.fmt())]
        ))
    );
    super::prune::note_partial(total);
}

/// One half of a dry run's plan: its tally and its size, or a quiet `nothing`.
fn print_half(t: &super::output::Tally, size: super::prune::Reclaimed) {
    if t.is_empty() {
        println!("   {}", super::output::dim(super::po::t("nothing")));
        return;
    }
    t.print();
    println!("   {}", super::output::dim(&size.fmt()));
}

fn cmd_prune(
    all: bool,
    build_cache: bool,
    force: bool,
    auto: bool,
    threshold: u8,
    dry_run: bool,
) -> Result<()> {
    // `--all` is the aggressive cut, so it pulls the build cache in with it — the
    // one reclaimable block the default sweep leaves behind. `--build-cache`
    // asks for exactly that and nothing else.
    let build_cache = build_cache || all;
    // THE GATE COMES FIRST — before opening a store, before listing anything.
    // A scheduled sweep that is not going to act should cost nothing and, above
    // all, should not have started deciding what to delete.
    //
    // Under `--dry-run` the gate REPORTS instead of returning: "the timer would
    // not fire right now" is half the answer somebody arming `--auto` came for,
    // and stopping here would hide the other half.
    let would_run = !auto || above_threshold(threshold)?;
    if !would_run && !dry_run {
        return Ok(());
    }
    let (images, store) = open_stores()?;

    if dry_run {
        let p = super::prune::plan(&images, &store, all, build_cache, auto)?;
        print_plan(&p, auto, would_run);
        return Ok(());
    }

    // CONFIRM FIRST. This is destructive well beyond what its name suggests: the
    // help leads with "unused images", but the container sweep removes EVERY
    // stopped container — including ones merely `Created` and not yet started.
    // Docker asks. An operator who types `delonix system prune` expecting a disk
    // cleanup should not discover afterwards that a stopped container they were
    // about to `start` is gone.
    // `--auto` keeps every registered container. It runs from a timer, with
    // nobody to answer, and "not running" is not "unwanted": after a reboot
    // every `--restart always` container is stopped until its boot unit runs,
    // and a timer with `Persistent=true` fires right at boot. Measured on a
    // production host (2026-12-02): the hourly timer removed two containers
    // with no one asked. Stopped containers are the operator's call, made
    // with `container prune` or an interactive `system prune`.
    let doomed = if auto {
        Vec::new()
    } else {
        super::prune::doomed_containers(&store)?
    };
    let preview = (!doomed.is_empty()).then(|| {
        super::prune::listed(
            &super::prune::by_count(
                doomed.len(),
                super::po::t("1 stopped container will be removed:"),
                super::po::tf(
                    "{n} stopped containers will be removed:",
                    &[("n", &doomed.len().to_string())],
                ),
            ),
            &doomed,
        )
    });
    if !super::prune::confirm(
        // `--auto` IS the unattended mode: it runs from a timer, where there is
        // no terminal and nobody to answer. Requiring `--force` beside it would
        // be a second word for the same intent, and the kind of papercut that
        // ends with `--auto` in a unit file that fails every night.
        force || auto,
        super::po::t(
            "`system prune` removes every stopped container and unreferenced data — pass --force \
             to confirm when not on a terminal",
        ),
        preview,
        super::po::t("Unused images, CAS blobs and orphan directories go too. Continue? [y/N]"),
    )? {
        return Ok(());
    }

    let c = super::prune::sweep_containers(&images, &store, auto)?;
    // Per-container lock files (`.{id}.lock`) are never deleted on their own
    // (the id is unique and never reused, so an orphan can be reclaimed safely —
    // but only here, not mid-operation). They accumulate one per container ever
    // created and every `list()` scans them, so prune is where they go.
    let locks = store.gc_orphan_id_locks()?;
    let i = super::prune::sweep_images(&images, &store, all)?;
    let rmn = super::prune::sweep_networks(&store)?;
    // The IPAM leak this repo measured (391 leases, 47 with a live container —
    // 88% orphaned) has its own reaper (`network ipam prune`) — swept here too
    // so a scheduled `system prune --auto` closes it without a second timer.
    // Safe under the same grace-window rule as `infra::reap_orphan_refs`: a
    // lease first seen orphaned is only a candidate, never reclaimed on sight.
    // Liveness is `prune::lease_owners`, NOT the container ids alone: a pod
    // leases under `pod-<name>`, and a set without it hands a running pod's
    // address to the next container.
    let live_ids: std::collections::HashSet<String> =
        super::prune::lease_owners(&store)?.into_keys().collect();
    let leases_freed = delonix_sdn::ipam::reap_orphan_leases(&live_ids);

    // Build-cache entries nothing has asked for in a week. Debris in the same
    // sense as an orphan blob: rebuildable content that no longer earns the
    // space. See `prune::BUILD_CACHE_TTL_DAYS` for why it is last-USE and not age.
    let (bc, bc_bytes) = super::prune::sweep_build_cache(images.root(), build_cache);

    let mut total = c.freed;
    total.add(i.freed);
    total.add(bc_bytes);
    let mut tally = super::output::Tally::done();
    tally
        .add(super::po::t("stopped containers"), c.containers as u64)
        .add(super::po::t("images"), i.images as u64)
        .add(super::po::t("CAS blobs"), i.blobs as u64)
        .add(super::po::t("unpacked layers"), i.layers as u64)
        .add(super::po::t("build cache entries"), bc as u64)
        .add(super::po::t("orphan directories"), c.dirs as u64)
        .add(super::po::t("cgroups"), c.cgroups as u64)
        .add(super::po::t("host ports"), c.ports as u64)
        .add(super::po::t("networks"), rmn as u64)
        .add(super::po::t("IPAM leases"), leases_freed as u64)
        .add(super::po::t("slirp processes"), c.slirps as u64)
        .add(super::po::t("ingress references"), c.refs as u64)
        .add(super::po::t("container locks"), locks as u64);
    super::prune::print_freed(&tally, Some(total));
    super::prune::note_partial(total);
    // The `ORPHAN=yes` rows of `image ls` are tagged, so a default prune leaves
    // them — pointing that out here is what stops "prune did nothing" when the
    // disk is still full of images no container uses.
    if !all {
        let n = super::prune::unused_tagged_image_count(&images, &store)?;
        super::prune::hint_unused_tagged(
            n,
            "delonix system prune --all",
            Some("delonix system prune --all --dry-run"),
        );
    }
    Ok(())
}

/// `system virt` — detects virtualization and says what to tune. Without `--tune`
/// it changes nothing: it lists the recommendations and the command to apply them.
fn cmd_virt(tune: bool) -> Result<()> {
    use delonix_node::virt;
    let v = virt::detect();
    if !v.virtualized {
        println!(
            "{}",
            super::po::t(
                "Delonix runs on physical hardware (bare-metal) — no virtualization detected."
            )
        );
        println!(
            "  {}",
            super::po::t(
                "No VM tuning to apply; the runtime already talks to the hardware directly."
            )
        );
        return Ok(());
    }
    let kvm = if v.is_kvm {
        super::po::t("   ← native KVM: maximum-performance path available")
    } else {
        ""
    };
    println!(
        "{}: {}{kvm}",
        super::po::t("Detected virtualization"),
        v.hypervisor.to_uppercase()
    );
    println!(
        "  {}: {}",
        super::po::t("KVM acceleration (/dev/kvm)"),
        if v.kvm_accel {
            super::po::t("yes (nested virtualization possible)")
        } else {
            super::po::t("no")
        }
    );
    let join = |xs: &[String], vazio: &str| {
        if xs.is_empty() {
            vazio.to_string()
        } else {
            xs.join(", ")
        }
    };
    println!(
        "  {}: {}",
        super::po::t("virtio-net network"),
        join(&v.virtio_net, super::po::t("(none)"))
    );
    println!(
        "  {}: {}",
        super::po::t("virtio-blk disk"),
        join(&v.virtio_blk, super::po::t("(none)"))
    );
    println!(
        "  {}: {}",
        super::po::t("Devices on the virtio bus"),
        v.virtio_count
    );
    println!();
    if !v.virtio_net.is_empty() {
        println!(
            "  ✓ {}",
            super::po::tf(
                "Paravirtualized network (virtio-net: {ifs}) — segmentation/checksum offloads on the host.",
                &[("ifs", &v.virtio_net.join(", "))]
            )
        );
    }
    // The concrete tuning: I/O scheduler 'none' on virtio-blk disks — in a
    // KVM guest, scheduling on both sides only adds latency.
    let mut pending: Vec<String> = Vec::new();
    for dev in &v.virtio_blk {
        match virt::blk_scheduler(dev) {
            Some((cur, true)) if tune => match virt::set_blk_scheduler_none(dev) {
                Ok(_) => println!(
                    "  ✓ /dev/{dev}: {}",
                    super::po::tf(
                        "I/O scheduler '{cur}' → 'none' (the KVM host already schedules)",
                        &[("cur", &cur)]
                    )
                ),
                Err(e) => println!(
                    "  ✗ /dev/{dev}: {}",
                    super::po::tf(
                        "could not change the scheduler ({err}) — run as root",
                        &[("err", &e.to_string())]
                    )
                ),
            },
            Some((cur, true)) => pending.push(format!(
                "/dev/{dev}: {}",
                super::po::tf(
                    "I/O scheduler '{cur}' → 'none' (avoids double scheduling in a KVM guest)",
                    &[("cur", &cur)]
                )
            )),
            Some((cur, false)) => println!(
                "  ✓ /dev/{dev}: {}",
                super::po::tf("I/O scheduler already optimal ({cur})", &[("cur", &cur)])
            ),
            None => {}
        }
    }
    if !tune {
        if pending.is_empty() {
            println!(
                "\n{}",
                super::po::t("No pending tuning — this VM is already optimized for Delonix.")
            );
        } else {
            println!(
                "\n{}",
                super::po::t(
                    "Recommended tuning (run `sudo delonix system virt --tune` to apply):"
                )
            );
            for p in &pending {
                println!("  • {p}");
            }
        }
    }
    Ok(())
}

/// `system thermal` — thermal governor over Delonix's cgroup slice.
fn cmd_thermal(high: u64, low: u64, floor: u64, interval: u64, once: bool) -> Result<()> {
    use delonix_linux::{self as runtime};
    if high <= low {
        return Err(delonix_model::Error::Invalid(
            super::po::t("--high must be greater than --low").into(),
        ));
    }
    // It used to refuse rootless outright, on the assumption that the ceiling
    // it lowers is always the root `delonix.slice`. It is not: rootless now
    // gets its ceiling on the delegated base the workloads already live in, and
    // writing `cpu.max` there needs no privilege at all. What it still needs is
    // a delegation BOUNDARY — an SSH session scope has none, and there the
    // refusal is real and says so.
    if runtime::slice_path().is_none() {
        return Err(delonix_model::Error::Invalid(
            super::po::t(
                "no cgroup to govern: this session has no delegation boundary (see `system setup`)",
            )
            .into(),
        ));
    }
    let mut scale = 100u64; // % of Delonix's CPU budget
    runtime::set_slice_cpu_pct(scale);
    eprintln!(
        "{}: high={high}°C low={low}°C floor={floor}% (Ctrl-C {})",
        super::po::t("thermal governor"),
        super::po::t("to exit")
    );
    loop {
        let temp = runtime::max_cpu_temp_c().unwrap_or(0);
        if temp >= high && scale > floor {
            scale = floor.max(scale.saturating_sub(20));
            runtime::set_slice_cpu_pct(scale);
            let fan = if runtime::boost_fans() {
                super::po::t(" + fans at max")
            } else {
                ""
            };
            println!(
                "{temp}°C ≥ {high}°C — {}: {}{fan}",
                super::po::t("cooling down"),
                super::po::tf("Delonix CPU at {pct}%", &[("pct", &scale.to_string())])
            );
        } else if temp <= low && scale < 100 {
            scale = 100.min(scale + 20);
            runtime::set_slice_cpu_pct(scale);
            println!(
                "{temp}°C ≤ {low}°C — {}: {}",
                super::po::t("restoring"),
                super::po::tf("Delonix CPU at {pct}%", &[("pct", &scale.to_string())])
            );
        } else if once {
            println!(
                "{temp}°C (high={high}/low={low}) — {} ({})",
                super::po::tf("Delonix CPU at {pct}%", &[("pct", &scale.to_string())]),
                super::po::t("no change")
            );
        }
        if once {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(interval.max(1)));
    }
}

/// The engine's event log, for humans (`table`) or for machines (`json`).
///
/// `-o json` closes a gap that was pure friction: the log is ALREADY
/// `events.jsonl` on disk, and the only reader of it re-rendered every record
/// into a padded human line. Anyone automating on top of the engine — the
/// audience `cli-stability.md` promises `-o json` to — had to either parse
/// columns or reach behind the CLI into the state directory, which is not a
/// contract this project makes.
///
/// **`-f` streams JSONL, not an array**, and that is deliberate: a JSON array
/// has to close, and a follow never does. One object per line is what a stream
/// consumer (`jq -c`, a log shipper) can read incrementally, and it is the same
/// shape the file itself already has. The non-following form keeps the ADR-0005
/// array contract that every other `-o json` in this CLI honours.
fn cmd_events(
    follow: bool,
    tail: Option<usize>,
    output: super::output::OutputFormat,
) -> Result<()> {
    use super::output::OutputFormat;
    let root = state_root();
    let output = super::config::resolve_output(&root, output);
    let evs = events::read(&root);
    let start = tail.map(|n| evs.len().saturating_sub(n)).unwrap_or(0);
    let shown = &evs[start..];
    match output {
        OutputFormat::Table => {
            for e in shown {
                println!("{}", e.to_line());
            }
        }
        // In follow mode the backlog is streamed as JSONL too, so a consumer
        // never has to switch parsers halfway through the same invocation.
        OutputFormat::Json if follow => {
            for e in shown {
                print_event_line(e);
            }
        }
        OutputFormat::Json => super::output::print_json(shown)?,
    }
    if !follow {
        return Ok(());
    }
    // `-f`: polls the file's growth. With no daemon there is no push — but the
    // cost is one `stat` per second, and the log is the only source of truth.
    let mut offset = events::size(&root);
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let (novos, next) = events::read_from(&root, offset);
        offset = next;
        for e in novos {
            match output {
                OutputFormat::Table => println!("{}", e.to_line()),
                OutputFormat::Json => print_event_line(&e),
            }
        }
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
}

/// One event as a single JSON line (JSONL). A record that fails to serialize is
/// SKIPPED rather than printed half-formed: a consumer reading line by line
/// would take a truncated object as a parse error for the whole stream.
fn print_event_line(e: &delonix_node::events::Event) {
    match serde_json::to_string(e) {
        Ok(s) => println!("{s}"),
        // Unreachable today (`Event` is a u64 and five strings), and it says so
        // instead of swallowing: a dropped audit record is exactly what an event
        // log exists NOT to have, so if the type ever grows a field that can
        // fail to serialize, the operator hears about it rather than reading a
        // stream with a hole in it.
        Err(err) => eprintln!("delonix: event skipped, it did not serialize: {err}"),
    }
}

/// Recursive sum of a directory's size (apparent, like `du`).
/// Recursive disk usage of a directory, `du`-style — the number behind
/// `system df` and the `system prune` reclaim figures.
///
/// BUG FIXED HERE: this was one of THREE private copies of the same walk, all
/// of which summed the *apparent* size and counted hardlinked files once per
/// name, while describing themselves as `du`. Against real `du` on a ~94 GiB
/// store the error measured **+4.9 %** — and it is the number `system df`
/// prints when an operator is deciding whether the disk is filling up, which
/// on this engine has already caused a real kubelet disk-pressure incident.
///
/// Now delegates to `delonix-volume`'s corrected walk (allocated blocks,
/// `(dev, ino)` deduplication), the single implementation shared with the
/// volume quota and the dashboard/Prometheus collector, so the three can no
/// longer drift. Symlinks are still not followed and not counted.
fn dir_size(p: &std::path::Path) -> u64 {
    delonix_volume::measure(p).bytes
}

pub(crate) fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if b < 1024 {
        return format!("{b} B");
    }
    let (mut v, mut i) = (b as f64, 0);
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", U[i])
}

/// `system regulate --install-timer` / `--uninstall-timer`.
///
/// A `systemd` timer running `--apply --once`, which is what the daemonless
/// design leaves available and what closes the gap between «there is a
/// regulator» and «something runs it». Rootless installs a USER unit (no
/// privilege at all); as root it goes system-wide.
///
/// `Persistent=false` on purpose: a decision missed while the machine was off
/// is not a decision worth catching up on — pressure from last week is not
/// pressure.
/// One timer this engine installs: a `Type=oneshot` service plus the timer that
/// fires it. Daemonless by design (guardrail #1) — a timer leaves nothing
/// running between fires, which is the shape ADR-0021 established and
/// `system regulate` first shipped.
struct TimerUnit<'a> {
    /// Unit stem: `delonix-<stem>.service` / `.timer`.
    stem: &'a str,
    /// The command that wrote it, quoted back in the file's own header.
    written_by: &'a str,
    /// The command that undoes it.
    revert: &'a str,
    service_description: &'a str,
    timer_description: &'a str,
    /// Everything after the executable on `ExecStart`.
    exec_args: Vec<String>,
    /// Why a fire missed while the machine was off is not caught up on. A
    /// sentence per unit, because the reason differs: contention from last week
    /// is not contention, while a missed SAMPLE costs resolution and not
    /// correctness.
    persistent_rationale: &'a str,
    /// Error context carried on an I/O failure (ADR-0043).
    context: &'static str,
}

/// Where a unit of ours goes, and whether `systemctl` needs `--user`.
///
/// Rootless (the engine's normal mode) has no business writing to
/// `/etc/systemd/system`, and could not: the unit goes under the invoking
/// user's own `~/.config/systemd/user`, which is also the only place
/// `systemctl --user` reads. Shared with the ACTIVATION units of ADR-0129 F5a,
/// so the timer and the socket cannot land in different places on the same
/// host.
pub(crate) fn systemd_unit_dir() -> (std::path::PathBuf, bool) {
    if runtime::is_rootless() {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        (
            std::path::PathBuf::from(home).join(".config/systemd/user"),
            true,
        )
    } else {
        (std::path::PathBuf::from("/etc/systemd/system"), false)
    }
}

/// One `systemctl` call, in the scope [`systemd_unit_dir`] chose. `true` on a
/// zero exit; a missing `systemctl` is a `false`, never a panic, because every
/// caller has something to say when the units are written but not enabled.
pub(crate) fn systemctl(user_mode: bool, args: &[&str]) -> bool {
    let mut c = std::process::Command::new("systemctl");
    if user_mode {
        c.arg("--user");
    }
    c.args(args)
        .status()
        .map(|st| st.success())
        .unwrap_or(false)
}

/// `--install-timer` / `--uninstall-timer`, for any [`TimerUnit`].
///
/// Shared by `system regulate` and `system finops` rather than written twice:
/// the second copy was eighty lines that differed only in the unit name, two
/// descriptions and the `ExecStart`, and
/// `the_regulate_timer_units_are_unchanged` pins the text the regulator already
/// shipped so sharing this cannot have moved it.
fn install_timer_unit(unit: &TimerUnit<'_>, install: bool, interval: u64) -> Result<()> {
    let (dir, user_mode) = systemd_unit_dir();
    let timer_unit = format!("delonix-{}.timer", unit.stem);
    let service = dir.join(format!("delonix-{}.service", unit.stem));
    let timer = dir.join(&timer_unit);
    let systemctl = |args: &[&str]| -> bool { systemctl(user_mode, args) };

    if !install {
        systemctl(&["disable", "--now", &timer_unit]);
        let gone = std::fs::remove_file(&timer).is_ok() | std::fs::remove_file(&service).is_ok();
        systemctl(&["daemon-reload"]);
        println!(
            "{}",
            if gone {
                super::po::t("timer removed")
            } else {
                super::po::t("no timer was installed")
            }
        );
        return Ok(());
    }

    let exe = delonix_node::own_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "delonix".into());
    std::fs::create_dir_all(&dir).map_err(|e| delonix_model::Error::Runtime {
        context: unit.context,
        message: format!("{}: {e}", dir.display()),
    })?;
    let interval = interval.max(1);
    std::fs::write(&service, service_unit_text(unit, &exe)).map_err(|e| {
        delonix_model::Error::Runtime {
            context: unit.context,
            message: format!("{}: {e}", service.display()),
        }
    })?;
    std::fs::write(&timer, timer_unit_text(unit, interval)).map_err(|e| {
        delonix_model::Error::Runtime {
            context: unit.context,
            message: format!("{}: {e}", timer.display()),
        }
    })?;

    systemctl(&["daemon-reload"]);
    let started = systemctl(&["enable", "--now", &timer_unit]);
    println!(
        "{}",
        super::po::tf(
            "timer installed at {path} (every {interval}s)",
            &[
                ("path", &timer.display().to_string()),
                ("interval", &interval.to_string())
            ]
        )
    );
    if !started {
        eprintln!(
            "delonix: {}",
            super::po::t("units written but `systemctl enable --now` failed — enable it by hand")
        );
    }
    Ok(())
}

/// PURE, so the units can be asserted on without writing anything.
fn service_unit_text(unit: &TimerUnit<'_>, exe: &str) -> String {
    let TimerUnit {
        written_by,
        revert,
        service_description,
        exec_args,
        ..
    } = unit;
    // One `ExecStart` per command: a oneshot runs them in order and stops at the
    // first that fails.
    let exec: String = exec_args
        .iter()
        .map(|args| format!("ExecStart={exe} {args}\n"))
        .collect();
    format!(
        "# Written by `{written_by}`.\n\
         # Revert: {revert}\n\
         [Unit]\n\
         Description={service_description}\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         {exec}"
    )
}

/// PURE, for the same reason as [`service_unit_text`].
fn timer_unit_text(unit: &TimerUnit<'_>, interval: u64) -> String {
    let TimerUnit {
        written_by,
        timer_description,
        persistent_rationale,
        ..
    } = unit;
    format!(
        "# Written by `{written_by}`.\n\
         [Unit]\n\
         Description={timer_description} every {interval}s\n\
         \n\
         [Timer]\n\
         OnBootSec={interval}s\n\
         OnUnitActiveSec={interval}s\n\
         AccuracySec=1s\n\
         {persistent_rationale}\n\
         Persistent=false\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n"
    )
}

/// The unit `--install-timer` writes: the meter alone, or the meter followed by
/// a reclaim pass.
///
/// ONE timer and not two. The reclaim pass is only as good as the sample it
/// reads, and two timers would leave the order of the two to chance. It also
/// means re-installing without `--reclaim` is how hibernation is switched off
/// and the meter kept.
fn finops_unit(reclaim: bool) -> TimerUnit<'static> {
    let sample = "system finops --sample --once".to_string();
    // Deliberately different from the regulator's: a sample missed while the
    // machine was off is not worth catching up on either, but for the opposite
    // reason — the counters are cumulative, so the next sample still accounts
    // for everything that happened. Nothing is lost but resolution.
    let persistent_rationale =
        "# A sample missed while the machine was off needs no catching up:\n\
         # the counters are cumulative, so the next pass still accounts\n\
         # for the whole gap — only the resolution inside it is lost.";
    let meter = TimerUnit {
        stem: "finops",
        written_by: "delonix system finops --install-timer",
        revert: "delonix system finops --uninstall-timer",
        service_description: "Delonix usage meter (one sample)",
        timer_description: "Delonix usage meter",
        exec_args: vec![sample.clone()],
        persistent_rationale,
        context: "finops timer",
    };
    if !reclaim {
        return meter;
    }
    TimerUnit {
        written_by: "delonix system finops --install-timer --reclaim --apply",
        service_description: "Delonix usage meter and idle reclaim (one pass)",
        timer_description: "Delonix usage meter and idle reclaim",
        exec_args: vec![sample, "system finops --reclaim --apply".to_string()],
        ..meter
    }
}

fn cmd_finops_timer(install: bool, reclaim: bool, apply: bool, interval: u64) -> Result<()> {
    // A timer that stops workloads is asked for in full, with the same word that
    // lets a hand-typed pass do it. Half of the request is refused rather than
    // read as either of the two things it could mean.
    if install && reclaim != apply {
        return Err(delonix_model::Error::Invalid(super::po::t(
            "a timer that reclaims idle workloads needs both flags: --install-timer --reclaim --apply (without them the timer only meters)",
        ).into()));
    }
    install_timer_unit(&finops_unit(reclaim), install, interval)?;
    if install && reclaim {
        println!(
            "{}",
            super::po::t("an idle workload is now squeezed on its own, and one with an activation endpoint is stopped until its next connection")
        );
    }
    Ok(())
}

/// `system finops [--sample] [--once]`.
///
/// The read path and the write path in one verb on purpose: an operator asking
/// "what has this node been using" and a timer taking a sample want the same
/// ledger, and a separate read command would be a second place to teach about
/// the same file.
fn cmd_finops(
    sample: bool,
    once: bool,
    interval: u64,
    output: super::output::OutputFormat,
) -> Result<()> {
    let root = state_root();
    let output = super::config::resolve_output(&root, output);
    let json = output == super::output::OutputFormat::Json;
    let (max_samples, retention_days) = super::config::finops_bounds(&root);
    // Only the writing mode loops. A report has nothing to wait for: the ledger
    // changes when a pass writes and at no other time, so repeating it would
    // reprint identical lines every interval — measured doing exactly that
    // while building this (2026-12-13). `--once` is how a timer asks the
    // writing mode for the single pass it fires.
    let repeat = sample && !once;

    loop {
        let (_, store) = open_stores()?;
        let all = store.list()?;
        // Sweeping is a WRITE, and it belongs to the pass that writes: a report
        // asked for nothing to be deleted. A workload removed between two
        // passes would otherwise leave a ledger nobody ever comes back for —
        // the same sweep the regulator does for its memos.
        let swept = if sample {
            let live: Vec<String> = all.iter().map(|c| c.id.clone()).collect();
            delonix_linux::finops::forget_gone(&root, &live)
        } else {
            0
        };

        let now = delonix_node::now_unix();
        let mut sampled = 0usize;
        if sample {
            let running = || all.iter().filter(|c| c.pid.is_some());
            let held: Vec<_> = running().map(delonix_linux::accelerator::held_by).collect();
            let accelerators =
                delonix_linux::accelerator::Reading::take(held.iter().map(Vec::as_slice));
            for c in running() {
                let s = delonix_linux::finops::observe(c, now, &accelerators);
                delonix_linux::finops::append(&root, &c.id, &s, max_samples)?;
                sampled += 1;
            }
            // Retention is enforced by the pass that writes, not by a command
            // somebody has to remember: `0` days keeps nothing, which is the off
            // switch for an operator who wants no ledger at all.
            let horizon = now.saturating_sub(retention_days.saturating_mul(86_400));
            delonix_linux::finops::retain_since(&root, horizon)?;
        }

        let rows = delonix_linux::finops::rows(&root, &all);
        // The findings come from the SAME ledger the rows print, and from a
        // pure function over it (ADR-0129 D3): the evidence and the verdict
        // reach the operator together, because a recommendation whose numbers
        // nobody can see is one they have to take on faith.
        let windows = delonix_linux::finops_advice::collect(&root, &all);
        let findings = delonix_linux::finops_advice::advise(&windows);
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "schema": "delonix.finops.ledger/v1",
                    "at_unix": now,
                    "counters": "cumulative; two samples give a quantity, one gives nothing",
                    "max_samples": max_samples,
                    "retention_days": retention_days,
                    "sampled_now": sampled,
                    "forgotten": swept,
                    "workloads": rows,
                    "findings": findings.iter().map(|f| serde_json::json!({
                        "id": f.id,
                        "subject": f.subject,
                        "severity": f.severity.as_str(),
                        "class": f.class.as_str(),
                        "gates": f.class.gates(),
                        // English here, always, for the reason `system
                        // resources` gives: a machine consumer that has to
                        // guess the locale of a field breaks when somebody's
                        // shell changes. The stable `id` is the key.
                        "finding": f.finding.render(),
                        "action": f.action.as_ref().map(|a| a.render()),
                    })).collect::<Vec<_>>(),
                }))
                .unwrap_or_default()
            );
        } else {
            print_finops_table(&rows, sampled, max_samples, retention_days);
            print_finops_findings(&findings);
        }

        if !repeat {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(interval.max(1)));
    }
}

/// Hand idle shares back to the pool, and give them back the moment the
/// workload works again (ADR-0129 D4).
///
/// Reads the SAME ledger `--sample` writes and turns no knob the regulator does
/// not already turn. The window that earns a squeeze comes from
/// `finops_advice`, so the operator can see the evidence for a reclaim by
/// running the plain command — there is no second, hidden verdict.
fn cmd_finops_reclaim(apply: bool, output: super::output::OutputFormat) -> Result<()> {
    use delonix_linux::{finops_advice, finops_reclaim, regulate};

    let root = state_root();
    let output = super::config::resolve_output(&root, output);
    let json = output == super::output::OutputFormat::Json;

    let (_, store) = open_stores()?;
    let running: Vec<_> = store
        .list()?
        .into_iter()
        .filter(|c| c.pid.is_some())
        .collect();
    let live: Vec<String> = running.iter().map(|c| c.id.clone()).collect();
    let swept = finops_reclaim::forget_gone(&root, &live);

    let windows = finops_advice::collect(&root, &running);
    let candidates =
        finops_reclaim::candidates(&root, &running, &windows, delonix_node::now_unix());

    // Planned BEFORE the knobs, and whatever it claims is then taken OUT of the
    // knob plan: squeezing a cgroup that is about to disappear is work for
    // nothing, and it would leave a claim file behind on a workload the next
    // pass can no longer see.
    let hibernations =
        finops_reclaim::plan_hibernation(&candidates, &finops_reclaim::armed_pods(&running));
    let sleeping: std::collections::BTreeSet<&str> = hibernations
        .iter()
        .flat_map(|h| h.members.iter().map(|(id, _)| id.as_str()))
        .collect();
    let knob_candidates: Vec<finops_reclaim::Candidate> = candidates
        .iter()
        .filter(|c| !sleeping.contains(c.workload.id.as_str()))
        .cloned()
        .collect();

    let actions = finops_reclaim::plan(&root, &knob_candidates);
    let mut done = Vec::new();
    for a in &actions {
        let Some(w) = candidates
            .iter()
            .map(|c| &c.workload)
            .find(|w| w.id == a.id())
        else {
            continue;
        };
        if apply {
            match finops_reclaim::apply(&root, w, a) {
                Ok(()) => {
                    delonix_node::events::emit(
                        &root,
                        "finops",
                        &format!("{} {}", a.verb(), a.knob().as_str()),
                        &w.id,
                        &w.name,
                        Some(a.reason()),
                    );
                    done.push((a, true));
                }
                Err(e) => {
                    eprintln!("delonix: could not {} {}: {e}", a.verb(), w.name);
                    done.push((a, false));
                }
            }
        } else {
            done.push((a, false));
        }
    }

    let mut slept: Vec<(&finops_reclaim::Hibernation, bool)> = Vec::new();
    for h in &hibernations {
        if !apply {
            slept.push((h, false));
            continue;
        }
        // One at a time against a socket that is waking something right now.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let stopped = super::hibernate::NodeLock::acquire(deadline)
            .and_then(|lock| super::hibernate::sleep(&lock, &store, h));
        match stopped {
            Ok(()) => {
                slept.push((h, true));
            }
            Err(e) => {
                eprintln!("delonix: could not stop {}: {e}", h.name);
                slept.push((h, false));
            }
        }
    }

    if json {
        let doc = serde_json::json!({
            "schema": "delonix.finops.reclaim/v1",
            "applied": apply,
            "forgotten": swept,
            "knobs": ["cpu.weight", "memory.high"],
            "workloads": candidates.iter().map(|c| serde_json::json!({
                "id": c.workload.id,
                "name": c.workload.name,
                "cpu_weight": c.workload.cpu_weight,
                "memory_current": c.workload.memory_current,
                "memory_high": c.workload.memory_high,
                "declared_memory": c.declared_memory,
                "idle_over_the_window": c.idle_over_the_window,
                "working_now": c.working_now,
                "activation_public": c.activation_public,
                "inbound_connections": c.inbound_connections,
                "kept_awake_by": c.kept_awake_by.map(finops_reclaim::KeptAwake::as_str),
                "finops_holds_cpu": finops_reclaim::holds(&root, &c.workload.id, regulate::Knob::CpuWeight),
                "finops_holds_memory": finops_reclaim::holds(&root, &c.workload.id, regulate::Knob::MemoryHigh),
                "regulator_holds_cpu": c.workload.original_weight.is_some(),
                "regulator_holds_memory": c.workload.memory_regulated,
            })).collect::<Vec<_>>(),
            "actions": done.iter().map(|(a, ok)| match a {
                regulate::Action::Throttle { id, name, knob, from, to, reason } => serde_json::json!({
                    "action": "squeeze", "id": id, "name": name, "knob": knob.as_str(),
                    "from": from, "to": to, "reason": reason, "applied": ok,
                }),
                regulate::Action::Restore { id, name, knob, to, reason } => serde_json::json!({
                    "action": "release", "id": id, "name": name, "knob": knob.as_str(),
                    "to": to, "reason": reason, "applied": ok,
                }),
            }).collect::<Vec<_>>(),
            // Its own key, not an `actions` entry: those two turn a SOFT knob
            // that cannot kill anything, and a stop is a different kind of act.
            // An agent reading `actions` must not find a stop among them.
            "hibernations": slept.iter().map(|(h, ok)| serde_json::json!({
                "action": "hibernate", "kind": if h.is_pod { "pod" } else { "container" },
                "id": h.id, "name": h.name,
                "members": h.members.iter().map(|(id, _)| id).collect::<Vec<_>>(),
                "public": h.public, "gives_back_bytes": h.gives_back,
                "reason": h.reason, "applied": ok,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
        return Ok(());
    }

    if candidates.is_empty() {
        println!("{}", super::po::t("no workloads on this node to meter"));
        return Ok(());
    }
    for c in &candidates {
        let held = match (
            finops_reclaim::holds(&root, &c.workload.id, regulate::Knob::CpuWeight),
            finops_reclaim::holds(&root, &c.workload.id, regulate::Knob::MemoryHigh),
        ) {
            (false, false) => String::new(),
            (cpu, mem) => {
                let mut which = Vec::new();
                if cpu {
                    which.push("cpu.weight");
                }
                if mem {
                    which.push("memory.high");
                }
                format!("  [{}]", which.join(" "))
            }
        };
        println!(
            "  {:<22}cpu.weight {:<5}{:>9} mem  {}{}",
            c.workload.name,
            c.workload.cpu_weight,
            human(c.workload.memory_current),
            if c.working_now {
                super::po::t("working")
            } else if let Some(why) = c.kept_awake_by {
                match why {
                    finops_reclaim::KeptAwake::StaleLedger => super::po::t(
                        "no verdict: its newest sample is too old, is the meter running?",
                    ),
                    finops_reclaim::KeptAwake::Accelerator => super::po::t(
                        "idle on the CPU, but its accelerator is working or cannot be read",
                    ),
                    finops_reclaim::KeptAwake::ClientConnected => {
                        super::po::t("idle over the window, but a client is connected")
                    }
                    finops_reclaim::KeptAwake::ConnectionsUnread => {
                        super::po::t("idle over the window, but its connections cannot be read")
                    }
                    finops_reclaim::KeptAwake::PodMember => {
                        super::po::t("idle over the window, but another member of its pod is not")
                    }
                }
            } else if c.idle_over_the_window {
                super::po::t("idle over the window")
            } else {
                super::po::t("no verdict yet")
            },
            held
        );
    }
    if done.is_empty() && slept.is_empty() {
        println!("  {}", super::po::t("nothing to do"));
    }
    // The SAME shape `system regulate` prints, deliberately: these are the same
    // two knobs, turned for the opposite reason, and an operator reading both
    // commands should not have to learn two layouts to compare them.
    for (a, applied) in &done {
        let knob = a.knob();
        let show = |v: u64| match knob {
            regulate::Knob::MemoryHigh if v == regulate::MEMORY_NO_LIMIT => "max".to_string(),
            regulate::Knob::MemoryHigh => human(v),
            regulate::Knob::CpuWeight => v.to_string(),
        };
        let (verb, target, reason) = match a {
            regulate::Action::Throttle {
                name,
                from,
                to,
                reason,
                ..
            } => (
                super::po::t("squeeze"),
                format!("{name}: {} {} → {}", knob.as_str(), show(*from), show(*to)),
                reason,
            ),
            regulate::Action::Restore {
                name, to, reason, ..
            } => (
                super::po::t("release"),
                format!("{name}: {} → {}", knob.as_str(), show(*to)),
                reason,
            ),
        };
        let mark = if *applied {
            super::po::t("applied now")
        } else if apply {
            super::po::t("FAILED")
        } else {
            super::po::t("would apply (use --apply)")
        };
        println!("  {verb} {target}  [{mark}]");
        println!("    {reason}");
    }
    for (h, applied) in &slept {
        let mark = if *applied {
            super::po::t("applied now")
        } else if apply {
            super::po::t("FAILED")
        } else {
            super::po::t("would apply (use --apply)")
        };
        // What it gives back and what wakes it, on the line that proposes it:
        // a stop whose undo is not named reads as an outage, not a saving.
        println!(
            "  {} {}  [{mark}]",
            super::po::t("hibernate"),
            super::po::tf(
                "{name}: stop it, {amount} back, woken by {public}",
                &[
                    (
                        "name",
                        &if h.is_pod {
                            format!("pod/{}", h.name)
                        } else {
                            h.name.clone()
                        }
                    ),
                    ("amount", &human(h.gives_back)),
                    ("public", &h.public)
                ]
            )
        );
        println!("    {}", h.reason);
    }
    Ok(())
}

/// The table a human reads.
///
/// No `(s)`, no bare zeros and no sentence dumped into a column: the elegance of
/// the output is a feature of this product, not decoration. A count of nothing
/// prints `-`, the long reason lives in the JSON, and the table carries a short
/// word for it.
/// The verdicts, under the evidence. Silence when there is nothing to say: a
/// right-sized node prints its rows and stops, and an empty «findings» header
/// is the kind of zero the house style refuses.
fn print_finops_findings(findings: &[delonix_linux::resource_advice::Advice]) {
    if findings.is_empty() {
        return;
    }
    println!();
    println!("{}", super::po::t("findings"));
    for f in findings {
        println!("  {:<14}{:<9}{}", f.id, f.subject, say(&f.finding));
        if let Some(a) = &f.action {
            println!("  {:<14}{:<9}→ {}", "", "", say(a));
        }
    }
}

fn print_finops_table(
    rows: &[serde_json::Value],
    sampled: usize,
    max_samples: usize,
    retention_days: u64,
) {
    if rows.is_empty() {
        println!("{}", super::po::t("no workloads on this node to meter"));
        return;
    }
    println!(
        "{:<24} {:>8} {:>10} {:>14}  {}",
        super::po::t("WORKLOAD"),
        super::po::t("SAMPLES"),
        super::po::t("WINDOW"),
        super::po::t("CORE-SECONDS"),
        super::po::t("WHY NOT"),
    );
    for row in rows {
        let name = row["name"].as_str().unwrap_or("?");
        let samples = row["samples"].as_u64().unwrap_or(0);
        let samples = if samples == 0 {
            "-".to_string()
        } else {
            samples.to_string()
        };
        // The SAME label the findings use. Printing `3600s` here and «1.0h»
        // six lines below, for the one window, is the kind of seam that makes
        // a reader check whether they are even the same number.
        let window = row
            .get("window_seconds")
            .and_then(serde_json::Value::as_u64)
            .map(delonix_linux::finops_advice::window_label)
            .unwrap_or_else(|| "-".to_string());
        let cores = row
            .get("core_seconds")
            .and_then(serde_json::Value::as_f64)
            .map(|c| format!("{c:.1}"))
            .unwrap_or_else(|| "-".to_string());
        // The short form of whatever `unmeasured` says at length in the JSON.
        let why = match row.get("unmeasured").and_then(serde_json::Value::as_str) {
            Some(text) if text.starts_with("the workload restarted") => {
                super::po::t("restarted in window")
            }
            Some(text) if text.starts_with("not running") => super::po::t("not running"),
            // Zero samples and one sample are different facts: «needs a second
            // sample» about a workload with none says a first one exists.
            Some(text) if text.starts_with("never metered") => super::po::t("never metered"),
            Some(_) => super::po::t("needs a second sample"),
            None => "",
        };
        // `trim_end`: with nothing to explain the row must not carry the two
        // spaces of an empty last column into the terminal.
        println!(
            "{}",
            format!("{name:<24} {samples:>8} {window:>10} {cores:>14}  {why}").trim_end()
        );
    }
    if sampled == 1 {
        println!("{}", super::po::t("sampled one running workload"));
    } else if sampled > 1 {
        println!(
            "{}",
            super::po::tf(
                "sampled {n} running workloads",
                &[("n", &sampled.to_string())]
            )
        );
    }
    println!(
        "{}",
        super::po::tf(
            "ledger: {max} samples per workload, {days} days",
            &[
                ("max", &max_samples.to_string()),
                ("days", &retention_days.to_string())
            ]
        )
    );
}

fn cmd_regulate_timer(install: bool, interval: u64, floor: u64) -> Result<()> {
    install_timer_unit(
        &TimerUnit {
            stem: "regulate",
            written_by: "delonix system regulate --install-timer",
            revert: "delonix system regulate --uninstall-timer",
            service_description: "Delonix resource regulator (one decision)",
            timer_description: "Delonix resource regulator",
            exec_args: vec![format!("system regulate --apply --once --floor {floor}")],
            persistent_rationale:
                "# A decision missed while the machine was off is not worth catching\n\
                 # up on: pressure from last week is not pressure.",
            context: "regulate timer",
        },
        install,
        interval,
    )
}

/// `system regulate` — the deterministic half of resource management.
///
/// The decision lives in `delonix_linux::regulate` and is pure; this reads
/// the host, prints, and (with `--apply`) writes. Same split as `resources`,
/// and for the same reason: a rule inside a `println!` cannot be tested and
/// cannot be reused by anything else.
fn cmd_regulate(
    apply: bool,
    once: bool,
    interval: u64,
    floor: u64,
    output: super::output::OutputFormat,
) -> Result<()> {
    let output = super::config::resolve_output(&state_root(), output);
    use delonix_linux::regulate;

    let root = state_root();
    let json = output == super::output::OutputFormat::Json;
    // A sampling window, not an instant: `cpu.stat` is a counter since the
    // container started, so a single read ranks workloads by how much CPU they
    // burned since last Tuesday.
    let window = std::time::Duration::from_secs(1);

    loop {
        let (_, store) = open_stores()?;
        let running: Vec<_> = store
            .list()?
            .into_iter()
            .filter(|c| c.pid.is_some())
            .collect();
        // A workload can exit while still throttled — the recovery tick that
        // would have removed its memo never comes. Swept here, every tick.
        let live: Vec<String> = running.iter().map(|c| c.id.clone()).collect();
        regulate::forget_gone(&root, &live);
        // The other pass's claims are swept here too: whichever of the two runs
        // on a timer, a claim on a workload that no longer exists is a claim on
        // nothing, and only one of them may be installed.
        delonix_linux::finops_reclaim::forget_gone(&root, &live);

        let mut workloads = regulate::sample(&running, window);
        for w in &mut workloads {
            w.original_weight = regulate::recorded_original(&root, &w.id);
            w.memory_regulated = regulate::memory_is_regulated(&root, &w.id);
        }

        let (avg10, avg60) = regulate::stall("cpu")
            .map(|p| (p.avg10, p.avg60))
            .unwrap_or((0.0, 0.0));
        let (mem10, mem60) = regulate::stall("memory")
            .map(|p| (p.avg10, p.avg60))
            .unwrap_or((0.0, 0.0));
        // THE ARBITER (ADR-0129 D4). The regulator memoises the value it
        // FINDS as the original. If a FinOps squeeze got there first, it would
        // bank the squeezed weight and its own restore would pin the workload
        // to it forever — the claim is gone by then and nothing remembers the
        // real value. So FinOps gives the knob back BEFORE anything is read for
        // a throttle, and the regulator acts on the restored value.
        //
        // Only at the high-water mark, which is the only moment `plan_cpu` and
        // `plan_memory` WRITE a throttle and therefore the only moment the
        // defect can happen. Releasing on a calm host would undo the whole
        // point of the reclaim pass, every tick.
        let mut yields = Vec::new();
        if avg10 >= regulate::HIGH_WATER || mem10 >= regulate::HIGH_WATER {
            yields = delonix_linux::finops_reclaim::yield_to_regulator(&root, &workloads);
            for a in &yields {
                let Some(w) = workloads.iter().find(|w| w.id == a.id()) else {
                    continue;
                };
                if apply {
                    if let Err(e) = delonix_linux::finops_reclaim::apply(&root, w, a) {
                        eprintln!("delonix: could not hand {} back: {e}", w.name);
                        continue;
                    }
                    delonix_node::events::emit(
                        &root,
                        "finops",
                        &format!("yield {}", a.knob().as_str()),
                        &w.id,
                        &w.name,
                        Some(a.reason()),
                    );
                }
            }
            // In memory too, and in BOTH modes: a dry run that planned from the
            // squeezed values would preview a decision the real pass would
            // never take.
            for a in &yields {
                if let Some(w) = workloads.iter_mut().find(|w| w.id == a.id()) {
                    match a.knob() {
                        regulate::Knob::CpuWeight => {
                            if let regulate::Action::Restore { to, .. } = a {
                                w.cpu_weight = *to;
                            }
                        }
                        regulate::Knob::MemoryHigh => w.memory_high = None,
                    }
                }
            }
        }

        // Two resources, two decisions, and never the same workload blamed for
        // both by accident: the biggest CPU consumer is rarely the biggest
        // memory holder.
        let mut actions = regulate::plan_cpu(avg10, avg60, &workloads, floor);
        actions.extend(regulate::plan_memory(mem10, mem60, &workloads));

        let mut done = Vec::new();
        for a in &actions {
            let Some(w) = workloads.iter().find(|w| w.id == a.id()) else {
                continue;
            };
            if apply {
                match regulate::apply(&root, w, a) {
                    Ok(()) => {
                        // The event log is the only record a daemonless engine
                        // leaves of a decision nobody watched happen.
                        delonix_node::events::emit(
                            &root,
                            "regulate",
                            &format!("{} {}", a.verb(), a.knob().as_str()),
                            &w.id,
                            &w.name,
                            Some(a.reason()),
                        );
                        done.push((a, true));
                    }
                    Err(e) => {
                        eprintln!("delonix: could not {} {}: {e}", a.verb(), w.name);
                        done.push((a, false));
                    }
                }
            } else {
                done.push((a, false));
            }
        }

        if json {
            let doc = serde_json::json!({
                "applied": apply,
                "finops_yielded": yields.iter().map(|a| serde_json::json!({
                    "id": a.id(), "knob": a.knob().as_str(), "reason": a.reason(),
                })).collect::<Vec<_>>(),
                "cpu_stall": { "avg10": avg10, "avg60": avg60 },
                "memory_stall": { "avg10": mem10, "avg60": mem60 },
                "workloads": workloads.iter().map(|w| serde_json::json!({
                    "id": w.id,
                    "name": w.name,
                    "cpu_weight": w.cpu_weight,
                    "cpu_share_pct": w.cpu_share_pct,
                    "original_weight": w.original_weight,
                    "memory_current": w.memory_current,
                    "memory_high": w.memory_high,
                    "memory_regulated": w.memory_regulated,
                })).collect::<Vec<_>>(),
                "actions": done.iter().map(|(a, ok)| match a {
                    regulate::Action::Throttle { id, name, knob, from, to, reason } => serde_json::json!({
                        "action": "throttle", "id": id, "name": name, "knob": knob.as_str(),
                        "from": from, "to": to, "reason": reason, "applied": ok,
                    }),
                    regulate::Action::Restore { id, name, knob, to, reason } => serde_json::json!({
                        "action": "restore", "id": id, "name": name, "knob": knob.as_str(),
                        "to": to, "reason": reason, "applied": ok,
                    }),
                }).collect::<Vec<_>>(),
            });
            println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
        } else {
            println!(
                "{}",
                super::po::tf(
                    "stalled: cpu {avg10}%/{avg60}%, memory {mem10}%/{mem60}% (10s/60s) · {n} workload(s)",
                    &[
                        ("avg10", &format!("{avg10:.1}")),
                        ("avg60", &format!("{avg60:.1}")),
                        ("mem10", &format!("{mem10:.1}")),
                        ("mem60", &format!("{mem60:.1}")),
                        ("n", &workloads.len().to_string())
                    ]
                )
            );
            for a in &yields {
                println!(
                    "  {}",
                    super::po::tf(
                        "finops handed {knob} of {name} back before this decision",
                        &[
                            ("knob", a.knob().as_str()),
                            (
                                "name",
                                &workloads
                                    .iter()
                                    .find(|w| w.id == a.id())
                                    .map(|w| w.name.clone())
                                    .unwrap_or_default()
                            ),
                        ]
                    )
                );
            }
            for w in &workloads {
                println!(
                    "  {:<22}{:>6.1}% cpu  {:>9} mem  cpu.weight {}{}{}",
                    w.name,
                    w.cpu_share_pct,
                    human(w.memory_current),
                    w.cpu_weight,
                    match w.original_weight {
                        Some(o) if o != w.cpu_weight => format!(" (was {o})"),
                        _ => String::new(),
                    },
                    match w.memory_high {
                        Some(h) => format!("  memory.high {}", human(h)),
                        None => String::new(),
                    }
                );
            }
            if done.is_empty() {
                println!("  {}", super::po::t("nothing to do"));
            }
            for (a, applied) in &done {
                let knob = a.knob();
                // A byte count and a weight are not the same kind of number,
                // and `memory.high` has a value that is not a number at all.
                let show = |v: u64| match knob {
                    regulate::Knob::MemoryHigh if v == regulate::MEMORY_NO_LIMIT => {
                        "max".to_string()
                    }
                    regulate::Knob::MemoryHigh => human(v),
                    regulate::Knob::CpuWeight => v.to_string(),
                };
                let (verb, target, reason) = match a {
                    regulate::Action::Throttle {
                        name,
                        from,
                        to,
                        reason,
                        ..
                    } => (
                        super::po::t("throttle"),
                        format!("{name}: {} {} → {}", knob.as_str(), show(*from), show(*to)),
                        reason,
                    ),
                    regulate::Action::Restore {
                        name, to, reason, ..
                    } => (
                        super::po::t("restore"),
                        format!("{name}: {} → {}", knob.as_str(), show(*to)),
                        reason,
                    ),
                };
                let mark = if *applied {
                    super::po::t("applied now")
                } else if apply {
                    super::po::t("FAILED")
                } else {
                    super::po::t("would apply (use --apply)")
                };
                println!("  {verb} {target}  [{mark}]");
                println!("    {reason}");
            }
        }

        if once {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(interval.max(1)));
    }
}

/// Renders one advisory sentence THROUGH the catalogue.
///
/// The engine hands over a template and its holes precisely so this can come out
/// in Portuguese without the engine crate knowing that Portuguese exists. Shared
/// by `resources` and `doctor`, which print the same findings.
fn say(m: &delonix_linux::resource_advice::Message) -> String {
    let args: Vec<(&str, &str)> = m.args.iter().map(|(k, v)| (*k, v.as_str())).collect();
    super::po::tf(m.template, &args)
}

/// `system resources` — capacity, what is enforceable, and current pressure.
///
/// Three questions in one screen, because they are only useful together: a
/// ceiling nobody can enforce is not a ceiling, and a controller that IS
/// delegated tells you nothing about whether the machine is currently stalled
/// on it.
///
/// Every judgement comes from `resource_advice`, which is pure and tested; this
/// function reads the host and prints. The split is not tidiness: the same
/// findings, with the same stable ids, have to reach an MCP client and a fleet
/// gate, and a rule that lives inside a `println!` reaches neither.
fn cmd_resources(output: super::output::OutputFormat, strict: bool) -> Result<()> {
    use delonix_linux::resource_advice as advice;

    let root = state_root();
    let output = super::config::resolve_output(&root, output);
    let snap = advice::collect(&root);
    let findings = advice::advise(&snap);
    let inference = advice::local_inference(&snap);

    // Per workload: what it asked for, and what its own cgroup says now. The
    // host-level findings answer «can this host enforce anything»; this answers
    // the question after it, which on a mixed host has a different answer — a
    // container started before a delegation was fixed keeps running without the
    // ceiling it asked for, and nothing said so.
    let views: Vec<_> = open_stores()
        .and_then(|(_, store)| Ok(store.list()?))
        .map(|cs| {
            cs.into_iter()
                .filter(|c| c.pid.is_some())
                .map(|c| delonix_linux::workload_view::view(&c))
                .collect()
        })
        .unwrap_or_default();

    let pressure: [(&str, Option<runtime::Psi>); 3] = [
        ("cpu", snap.psi_cpu),
        ("memory", snap.psi_memory),
        ("io", snap.psi_io),
    ];
    let worst = runtime::bottleneck(&pressure);
    let failed = strict && findings.iter().any(|f| f.class.gates());

    if output == super::output::OutputFormat::Json {
        let doc = serde_json::json!({
            "host": {
                "cpus": snap.cpus,
                "memory_bytes": snap.mem_total,
                "memory_available_bytes": snap.mem_available,
                "swap_bytes": snap.swap_total,
                "swap_used_bytes": snap.swap_used,
                "state_root": root.to_string_lossy(),
                "state_root_free_bytes": snap.disk_free,
                "cpu_temperature_c": snap.cpu_temp_c,
                "gpu": snap.gpu.as_ref().map(|g| serde_json::json!({
                    "name": g.name,
                    "vram_total_mib": g.vram_total_mib,
                    "vram_free_mib": g.vram_free_mib,
                    "cdi_spec": g.cdi_spec,
                    "drives_display": g.drives_display,
                })),
            },
            "control": {
                "rootless": snap.rootless,
                "cgroup_base": snap.cgroup_base,
                "delegated": snap.delegated,
                "aggregate_slice": snap.aggregate_slice,
            },
            "pressure": pressure.iter().map(|(r, p)| {
                serde_json::json!({
                    "resource": r,
                    "avg10": p.map(|p| p.avg10),
                    "avg60": p.map(|p| p.avg60),
                    "avg300": p.map(|p| p.avg300),
                })
            }).collect::<Vec<_>>(),
            "bottleneck": worst,
            "advice": findings.iter().map(|f| serde_json::json!({
                "id": f.id,
                "subject": f.subject,
                "severity": f.severity.as_str(),
                "class": f.class.as_str(),
                // English in the JSON, always: a machine consumer that has to
                // guess the locale of a field breaks when somebody's shell
                // changes. The stable `id` is the key, this is for humans.
                "finding": f.finding.render(),
                "action": f.action.as_ref().map(|a| a.render()).unwrap_or_default(),
            })).collect::<Vec<_>>(),
            "local_inference": {
                "verdict": inference.verdict.as_str(),
                "largest_model_b_q4": inference.largest_model_b,
                "reasons": inference.reasons,
            },
            "workloads": views.iter().map(|v| serde_json::json!({
                "id": v.id,
                "name": v.name,
                "cgroup": v.cgroup,
                "limits": v.limits.iter().map(|l| serde_json::json!({
                    "flag": l.flag,
                    "requested": l.requested,
                    "expected": l.expected,
                    "actual": l.actual,
                    "applied": l.applied(),
                    "diagnosis": l.diagnosis(),
                })).collect::<Vec<_>>(),
                "pressure": v.psi.iter().map(|(r, p)| serde_json::json!({
                    "resource": r,
                    "avg10": p.map(|p| p.avg10),
                    "avg60": p.map(|p| p.avg60),
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
        return strict_exit(failed);
    }

    // Whole-row templates as msgids, not one `po::t` per word. A bare "total"
    // or "free" reused across rows is a gender collision waiting to happen in
    // Portuguese (*livre* vs *livres*, *usada* vs *usado*), and it also lets a
    // translator move the padding, which a fixed `{:<20}` around a translated
    // label never allows.
    println!("{}", super::po::t("host"));
    println!(
        "  {}",
        super::po::tf("cpus:               {n}", &[("n", &snap.cpus.to_string())])
    );
    println!(
        "  {}",
        super::po::tf(
            "memory:             {total} total, {available} available",
            &[
                ("total", &human(snap.mem_total)),
                ("available", &human(snap.mem_available))
            ]
        )
    );
    if snap.swap_total > 0 {
        println!(
            "  {}",
            super::po::tf(
                "swap:               {total} total, {used} used",
                &[
                    ("total", &human(snap.swap_total)),
                    ("used", &human(snap.swap_used))
                ]
            )
        );
    }
    println!(
        "  {}",
        super::po::tf(
            "state root:         {path} ({free} free)",
            &[
                ("path", &root.display().to_string()),
                ("free", &human(snap.disk_free))
            ]
        )
    );
    if let Some(t) = snap.cpu_temp_c {
        println!(
            "  {}",
            super::po::tf(
                "cpu temperature:    {celsius} °C",
                &[("celsius", &t.to_string())]
            )
        );
    }
    if let Some(g) = &snap.gpu {
        println!(
            "  {}",
            super::po::tf(
                "gpu:                {name} ({free} MiB of {total} MiB free)",
                &[
                    ("name", g.name.as_deref().unwrap_or("?")),
                    ("free", &g.vram_free_mib.to_string()),
                    ("total", &g.vram_total_mib.to_string())
                ]
            )
        );
    }

    println!();
    println!(
        "{}",
        super::po::t("control — what the engine can actually enforce here")
    );
    println!(
        "  {}",
        super::po::tf(
            "mode:               {mode}",
            &[("mode", if snap.rootless { "rootless" } else { "root" })]
        )
    );
    println!(
        "  {}",
        super::po::tf(
            "cgroup base:        {path}",
            &[(
                "path",
                snap.cgroup_base
                    .as_deref()
                    .unwrap_or(super::po::t("none — no delegation boundary found"))
            )]
        )
    );
    for c in runtime::RESOURCE_CONTROLLERS {
        let on = snap.delegated.iter().any(|d| d == c);
        let flags = runtime::flags_of_controller(c).join(", ");
        let (label, ansi) = if on {
            (super::po::t("enforced"), super::output::color::GREEN)
        } else {
            // Not «IGNORED»: `container run` refuses a flag whose controller is
            // not delegated (`controller_limits_decision`), it does not drop it.
            (super::po::t("REFUSED"), super::output::color::YELLOW)
        };
        // Pad BEFORE colouring: `{:<10}` counts the ANSI bytes as width and
        // would push the flags column ten characters right on a terminal and
        // nowhere in a pipe — the same table, two different shapes.
        let cell = format!("{label:<10}");
        let cell = if super::output::color_enabled() {
            format!("{ansi}{cell}{}", super::output::color::RESET)
        } else {
            cell
        };
        println!("  {c:<10}{cell}{flags}");
    }

    println!();
    println!(
        "{}",
        super::po::t("pressure — share of time some task was stalled (avg10 / avg60 / avg300)")
    );
    for (r, p) in &pressure {
        match p {
            Some(p) => {
                let mark = if worst == Some(r) {
                    format!("   ← {}", super::po::t("the bottleneck right now"))
                } else {
                    String::new()
                };
                println!(
                    "  {r:<10}{:>6.2}% / {:>6.2}% / {:>6.2}%{mark}",
                    p.avg10, p.avg60, p.avg300
                );
            }
            // No PSI is a kernel build choice, not a fault of this host.
            None => println!(
                "  {r:<10}{}",
                super::po::t("unavailable (kernel without CONFIG_PSI)")
            ),
        }
    }

    if !views.is_empty() {
        println!();
        println!(
            "{}",
            super::po::t("workloads — what each asked for, and its own stall (10s cpu/mem/io)")
        );
        for v in &views {
            let stall = |r: &str| {
                v.psi
                    .iter()
                    .find(|(n, _)| *n == r)
                    .and_then(|(_, p)| *p)
                    .map(|p| format!("{:.0}%", p.avg10))
                    .unwrap_or_else(|| "-".into())
            };
            println!(
                "  {:<22}{:>5} {:>5} {:>5}",
                v.name,
                stall("cpu"),
                stall("memory"),
                // Present even where the io CONTROLLER is not delegated: the
                // kernel accounts the stall whether or not anybody can cap it,
                // so this is the only honest answer to «who waits for the disk»
                // on a rootless host.
                stall("io")
            );
            for l in &v.limits {
                let mark = if l.applied() {
                    super::po::t("in force")
                } else {
                    super::po::t("IGNORED")
                };
                println!(
                    "      {:<16}{:<10}{:<10}{}",
                    l.flag,
                    l.requested,
                    mark,
                    l.diagnosis()
                );
            }
        }
    }

    if !findings.is_empty() {
        println!();
        println!("{}", super::po::t("findings"));
        for f in &findings {
            println!("  {:<14}{:<9}{}", f.id, f.subject, say(&f.finding));
            if let Some(a) = &f.action {
                println!("  {:<14}{:<9}→ {}", "", "", say(a));
            }
        }
    }

    println!();
    println!(
        "{}",
        super::po::tf(
            "local model inference: {verdict}",
            &[("verdict", inference.verdict.as_str())]
        )
    );
    for r in &inference.reasons {
        println!("  {r}");
    }

    strict_exit(failed)
}

/// `system metrics` — the same `DashSummary` `dash --json` and the
/// Prometheus `/metrics` endpoint already collect, printed directly. One
/// collector, three consumers (`cmd/dash.rs`, `delonix-mgmt`'s HTTP server,
/// this) — never a second aggregation that could disagree with the other two.
fn cmd_metrics(output: super::output::OutputFormat) -> Result<()> {
    let root = state_root();
    let output = super::config::resolve_output(&root, output);
    let summary = super::engine_vms::engine(&root).dash_summary(true, true);
    if output == super::output::OutputFormat::Json {
        let out = serde_json::to_string_pretty(&summary)
            .map_err(|e| Error::Invalid(format!("system metrics: {e}")))?;
        println!("{out}");
        return Ok(());
    }
    let mut d = super::output::Describe::new();
    d.field(
        "Containers",
        format!(
            "{}/{} running",
            summary.containers_running, summary.containers_total
        ),
    );
    d.field(
        "VMs",
        format!("{}/{} running", summary.vms_running, summary.vms_total),
    );
    d.field("Networks", summary.networks_total.to_string());
    d.field("Volumes", summary.volumes_total.to_string());
    d.field("Images", summary.images_total.to_string());
    d.field("Secrets", summary.secrets_total.to_string());
    d.field(
        "Memory",
        format!(
            "{} / {}",
            super::output::fmt_size(summary.memory_bytes_used),
            if summary.memory_bytes_limit == 0 {
                "unlimited".to_string()
            } else {
                super::output::fmt_size(summary.memory_bytes_limit)
            }
        ),
    );
    match (summary.network_rx_bytes, summary.network_tx_bytes) {
        (Some(rx), Some(tx)) => d.field(
            "Network",
            format!(
                "rx {} / tx {}",
                super::output::fmt_size(rx),
                super::output::fmt_size(tx)
            ),
        ),
        _ => d.field("Network", "not measured"),
    };
    if summary.network_unmeasured_containers > 0 {
        d.field(
            "Unmeasured",
            format!(
                "{} container(s) (host/none networking)",
                summary.network_unmeasured_containers
            ),
        );
    }
    if summary.storage_bytes_images.is_some() {
        d.section("Disk");
        d.sub_opt(
            "images",
            summary.storage_bytes_images.map(super::output::fmt_size),
        );
        d.sub_opt(
            "volumes",
            summary.storage_bytes_volumes.map(super::output::fmt_size),
        );
        d.sub_opt(
            "vm images",
            summary.storage_bytes_vm_images.map(super::output::fmt_size),
        );
        d.sub_opt(
            "containers",
            summary
                .storage_bytes_containers
                .map(super::output::fmt_size),
        );
    }
    d.print();
    Ok(())
}

/// `--strict` turns findings into an exit code without printing a second
/// verdict: the lines above already said what is wrong, and a gate that
/// repeats itself is a gate people stop reading.
fn strict_exit(failed: bool) -> Result<()> {
    if failed {
        return Err(Error::Invalid(
            super::po::t("strict: a config or capacity finding is open").into(),
        ));
    }
    Ok(())
}

/// The areas `system df` names, as `(label, directory)`.
///
/// **`other` is not decoration — it is the whole point.** This list used to be
/// five hardcoded rows, and a store of 190 GiB reported 105: `build-cache`
/// (23 GiB), `vms/` (59 GiB of live VM overlay disks) and `images-build`
/// (2.6 GiB) were simply not on it. Nothing said so; the table just summed to
/// less, and the one command an operator runs to answer «where did my disk go»
/// answered with 55 % of the disk.
///
/// So the table is closed by construction now: whatever sits at the top of the
/// state root and is not a named area lands in `other`, and the TOTAL always
/// matches the store. A subsystem added tomorrow shows up as a number somebody
/// can ask about, instead of disappearing.
const DF_AREAS: &[(&str, &str)] = &[
    ("images", "blobs"),
    ("layers", "layers"),
    // ADR-0125: each image's owners, built once and stacked by its containers.
    ("image owners", "owners-layers"),
    ("containers", "containers"),
    ("volumes", "volumes"),
    ("VM images", "vm-images"),
    ("VM disks", "vms"),
    ("build cache", "build-cache"),
    ("image builds", "images-build"),
];

/// One row of `system df`: the label, the bytes, and whether it is a pure cache.
pub(crate) struct DfRow {
    pub label: String,
    pub bytes: u64,
    /// `false` when the walk hit directories this uid cannot read — rootless
    /// subuid trees are the NORMAL case here, not an edge — so `bytes` is a
    /// floor. A TOTAL that claims to account for the whole store while quietly
    /// under-reporting is the same dishonest number this change exists to
    /// remove, one level up.
    pub complete: bool,
}

/// Measures every area plus whatever the named ones do not cover.
///
/// Split out of `cmd_df` so the closure property — the rows sum to the store —
/// is testable against a temporary root instead of against this machine.
pub(crate) fn df_rows(root: &std::path::Path) -> Vec<DfRow> {
    let mut rows: Vec<DfRow> = DF_AREAS
        .iter()
        .map(|(label, dir)| {
            let path = root.join(dir);
            // An area that does not exist yet is EMPTY, not unreadable. `measure`
            // counts a failed `read_dir` as an unreadable directory — right for
            // a `chmod 700` subuid tree, wrong for a directory nobody created —
            // and the first live run printed `volumes ≥ 0 B` with the rootless
            // warning under it on a root that simply had no `volumes/`.
            if !path.exists() {
                return DfRow {
                    label: (*label).to_string(),
                    bytes: 0,
                    complete: true,
                };
            }
            let u = delonix_volume::measure(&path);
            DfRow {
                label: (*label).to_string(),
                bytes: u.bytes,
                complete: u.is_complete(),
            }
        })
        .collect();
    // Everything else at the top level, in ONE bucket. Files count too: a stray
    // multi-gigabyte artefact in the root is exactly what this must not hide.
    let named: std::collections::HashSet<&str> = DF_AREAS.iter().map(|(_, d)| *d).collect();
    let mut other = 0u64;
    let mut other_complete = true;
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if named.contains(name.as_str()) {
                continue;
            }
            let p = e.path();
            other += if p.is_dir() {
                let u = delonix_volume::measure(&p);
                other_complete &= u.is_complete();
                u.bytes
            } else {
                // ALLOCATED bytes (`st_blocks` × 512), not `len()`. The gate
                // below caught this: `dir_size` measures `du`-style and a loose
                // 2 KiB file bills 4 KiB, so mixing the two made the rows sum to
                // 2048 less than the store. A total that does not add up is
                // exactly the defect this whole change exists to remove.
                use std::os::unix::fs::MetadataExt;
                std::fs::metadata(&p)
                    .map(|m| m.blocks().saturating_mul(512))
                    .unwrap_or(0)
            };
        }
    }
    rows.push(DfRow {
        label: "other".to_string(),
        bytes: other,
        complete: other_complete,
    });
    rows
}

fn cmd_df() -> Result<()> {
    let root = state_root();
    let (_, store) = open_stores()?;
    let live: std::collections::HashSet<String> = store.list()?.into_iter().map(|c| c.id).collect();

    let containers_dir = root.join("containers");
    let mut orphan = 0u64;
    let mut orphan_n = 0usize;
    if let Ok(rd) = std::fs::read_dir(&containers_dir) {
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let name = e.file_name().to_string_lossy().into_owned();
                if !live.contains(&name) {
                    orphan += dir_size(&e.path());
                    orphan_n += 1;
                }
            }
        }
    }

    println!(
        "{:<16}  {:>10}  {:>12}",
        super::po::t("AREA"),
        super::po::t("SIZE"),
        super::po::t("RECLAIMABLE")
    );
    let rows = df_rows(&root);
    let mut total = 0u64;
    let mut build_cache = 0u64;
    for row in &rows {
        total += row.bytes;
        if row.label == "build cache" {
            build_cache = row.bytes;
        }
        // `-` and not `0 B`: for every area but `containers` this command has
        // not MEASURED what could be reclaimed, and printing a zero would read
        // as «nothing to gain here».
        let recl = if row.label == "containers" {
            human(orphan)
        } else {
            "-".to_string()
        };
        let label = super::po::t_dyn(&row.label);
        let size = if row.complete {
            human(row.bytes)
        } else {
            format!("≥ {}", human(row.bytes))
        };
        println!("{label:<16}  {size:>10}  {recl:>12}");
    }
    let partial = rows.iter().any(|r| !r.complete);
    println!(
        "{:<16}  {:>10}  {:>12}",
        super::po::t("TOTAL"),
        if partial {
            format!("≥ {}", human(total))
        } else {
            human(total)
        },
        ""
    );
    if partial {
        println!(
            "  {}",
            super::po::t(
                "part of the tree was unreadable from outside the user namespace (rootless \
                 subuid): the marked figures are lower bounds",
            )
        );
    }
    if orphan_n > 0 {
        println!(
            "\n{}",
            super::po::tf(
                "{n} orphan container dir(s) — {size} reclaimable.\nLeftovers from abruptly killed containers (a normal `rm` cleans them).",
                &[("n", &orphan_n.to_string()), ("size", &human(orphan))]
            )
        );
    }
    // Said only when it is worth saying. The build cache is a PURE cache — the
    // backup classifier already treats it as one, and it never travels — but it
    // has no GC and `system prune` does not touch it, so an operator staring at
    // a full disk needs to be told which command does not solve this.
    if build_cache > 512 * 1024 * 1024 {
        println!(
            "\n{}",
            super::po::tf(
                "build cache: {size}, a pure cache with no GC — `system prune` does NOT touch it. To reclaim it, delete `{path}`; the next build repopulates what it needs.",
                &[
                    ("size", &human(build_cache)),
                    ("path", &root.join("build-cache").display().to_string())
                ]
            )
        );
    }
    Ok(())
}

/// `system info` — what the engine IS on this machine. Without it, diagnosing
/// "why the limits don't apply" or "why `-p` fails"
/// forces reading code.
/// One host prerequisite: what it is, whether it holds, and how to fix it.
struct Check {
    name: &'static str,
    /// `Some(true)` holds, `Some(false)` does not, `None` could not be measured
    /// — which is a THIRD answer and never folded into «fails». A sysctl this
    /// user cannot read is not a sysctl set to zero.
    ok: Option<bool>,
    /// What was actually read, so the verdict can be checked rather than trusted.
    detail: String,
    /// Empty when it holds. When it does not, the exact command to fix it.
    fix: String,
    /// Whether failing this one breaks a SAFETY promise rather than a feature.
    /// The distinction drives the ordering: a silently inert isolation boundary
    /// outranks a port that will not bind, because the second one tells you.
    silent: bool,
}

/// Reads one sysctl as text. `pub(crate)` because `cmd::scaffold` asks it for
/// `net.ipv4.ip_unprivileged_port_start` when it refuses a privileged port: a
/// second reader of the same file is a second number that can disagree.
pub(crate) fn read_sysctl(name: &str) -> Option<String> {
    let path = format!("/proc/sys/{}", name.replace('.', "/"));
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

/// Usage percentage of the conntrack table, from the two sysctls that already
/// exist for it. Pure so the threshold can be tested without a real table.
///
/// `None` on anything unreadable/zero — never folded into a percentage, the
/// same "unreadable is not zero" rule the rest of this module already keeps.
fn conntrack_usage_pct(max: Option<&str>, count: Option<&str>) -> Option<u64> {
    let max: u64 = max?.trim().parse().ok()?;
    let count: u64 = count?.trim().parse().ok()?;
    if max == 0 {
        return None;
    }
    Some(count.saturating_mul(100) / max)
}

fn check_conntrack_table() -> Check {
    let max = read_sysctl("net.netfilter.nf_conntrack_max");
    let count = read_sysctl("net.netfilter.nf_conntrack_count");
    let pct = conntrack_usage_pct(max.as_deref(), count.as_deref());
    Check {
        name: "conntrack table",
        ok: pct.map(|p| p < 80),
        detail: match (&count, &max, pct) {
            (Some(c), Some(m), Some(p)) => format!("{c}/{m} ({p}%)"),
            _ => "nf_conntrack sysctls unreadable — is nf_conntrack loaded?".to_string(),
        },
        fix: "raise net.netfilter.nf_conntrack_max (install.sh --production tunes this) \
— a full table makes the kernel drop NEW connections silently, which reads as random \
network loss from the workload's side, never as a resource error"
            .to_string(),
        silent: true,
    }
}

/// Usage percentage of the ARP/neighbour table against `gc_thresh3` (the hard
/// ceiling — past it the kernel starts dropping entries under memory pressure
/// rather than growing the table). `entries` is the line count of `/proc/net/arp`
/// minus its header, read the same way the rest of this module reads `/proc`.
fn neigh_usage_pct(gc_thresh3: Option<&str>, entries: Option<u64>) -> Option<u64> {
    let thresh: u64 = gc_thresh3?.trim().parse().ok()?;
    let entries = entries?;
    if thresh == 0 {
        return None;
    }
    Some(entries.saturating_mul(100) / thresh)
}

fn check_neigh_table() -> Check {
    let thresh = read_sysctl("net.ipv4.neigh.default.gc_thresh3");
    let entries = std::fs::read_to_string("/proc/net/arp")
        .ok()
        .map(|s| s.lines().count().saturating_sub(1) as u64);
    let pct = neigh_usage_pct(thresh.as_deref(), entries);
    Check {
        name: "ARP/neighbour table",
        ok: pct.map(|p| p < 80),
        detail: match (entries, &thresh, pct) {
            (Some(e), Some(t), Some(p)) => format!("{e}/{t} ({p}%)"),
            _ => "gc_thresh3 or /proc/net/arp unreadable".to_string(),
        },
        fix: "raise net.ipv4.neigh.default.gc_thresh{1,2,3} (install.sh --production \
tunes this) — a full table drops ARP entries under a dense network and neighbours \
become unreachable with no error from this engine"
            .to_string(),
        silent: true,
    }
}

/// Width of the ephemeral port range this host hands out for outbound/SNAT
/// connections. `"32768\t60999"` (the kernel default) is ~28k ports; below
/// [`NARROW_PORT_RANGE`] is a host somebody already tuned down, which a busy
/// node can exhaust under many simultaneous outbound connections.
const NARROW_PORT_RANGE: u32 = 10_000;

fn ephemeral_port_range_width(range: Option<&str>) -> Option<u32> {
    let (lo, hi) = range?.split_once(char::is_whitespace)?;
    let lo: u32 = lo.trim().parse().ok()?;
    let hi: u32 = hi.trim().parse().ok()?;
    hi.checked_sub(lo)
}

fn check_ephemeral_port_range() -> Check {
    let range = read_sysctl("net.ipv4.ip_local_port_range");
    let width = ephemeral_port_range_width(range.as_deref());
    Check {
        name: "ephemeral port range (outbound/SNAT capacity)",
        ok: width.map(|w| w >= NARROW_PORT_RANGE),
        detail: match (&range, width) {
            (Some(r), Some(w)) => format!("{r} ({w} ports)"),
            _ => "ip_local_port_range unreadable".to_string(),
        },
        fix: format!(
            "widen net.ipv4.ip_local_port_range — a busy node with many outbound/SNAT \
connections at once exhausts a narrow range and new connections fail with \
EADDRNOTAVAIL, which looks like a network problem, not a port budget. \
(current width is below {NARROW_PORT_RANGE})"
        ),
        silent: true,
    }
}

#[cfg(test)]
mod doctor_resource_checks_tests {
    use super::*;

    #[test]
    fn conntrack_zero_or_absent_never_counts_as_zero_percent() {
        assert_eq!(conntrack_usage_pct(Some("0"), Some("0")), None);
        assert_eq!(conntrack_usage_pct(None, Some("5")), None);
        assert_eq!(conntrack_usage_pct(Some("100"), None), None);
    }

    #[test]
    fn conntrack_real_percentage() {
        assert_eq!(conntrack_usage_pct(Some("262144"), Some("785")), Some(0));
        assert_eq!(conntrack_usage_pct(Some("1000"), Some("850")), Some(85));
    }

    #[test]
    fn neigh_real_percentage() {
        assert_eq!(neigh_usage_pct(Some("1024"), Some(3)), Some(0));
        assert_eq!(neigh_usage_pct(Some("100"), Some(90)), Some(90));
        assert_eq!(neigh_usage_pct(None, Some(1)), None);
    }

    #[test]
    fn width_of_the_ephemeral_port_range() {
        // This kernel's real default, measured: "32768\t60999".
        assert_eq!(
            ephemeral_port_range_width(Some("32768\t60999")),
            Some(28231)
        );
        assert!(ephemeral_port_range_width(Some("32768\t60999")).unwrap() >= NARROW_PORT_RANGE);
        // A genuinely narrow range, already tuned down by someone.
        assert_eq!(ephemeral_port_range_width(Some("60000\t61000")), Some(1000));
        assert!(ephemeral_port_range_width(Some("60000\t61000")).unwrap() < NARROW_PORT_RANGE);
        assert_eq!(ephemeral_port_range_width(Some("garbage")), None);
        assert_eq!(ephemeral_port_range_width(None), None);
    }
}

fn have_tool(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|d| {
                let p = d.join(bin);
                p.is_file() && {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::metadata(&p)
                        .map(|m| m.permissions().mode() & 0o111 != 0)
                        .unwrap_or(false)
                }
            })
        })
        .unwrap_or(false)
}

/// The run flags cgroup delegation gates, named for the user. ONLY flags that
/// `container run` actually has — `--pids-limit`/`--memory-swap`/`--cpuset-mems`/
/// `--io-max` are Docker's spellings this engine deliberately does NOT ship
/// (`main.rs::advisory_flag_tests`), so advisory text must never print them. The
/// `delegation_labels_name_only_real_flags` test holds this honest. The `pids`
/// controller IS delegated and used (a default `pids.max`), but there is no
/// per-`run` pids flag to advertise — compose's `deploy.resources.limits.pids`
/// is where a pids cap is set.
pub(crate) const DELEGATION_CHECK_LABEL: &str = "cgroup2 delegation (--memory/--cpus)";
pub(crate) const DELEGATION_LIMITS_APPLY: &str = "APPLY — --memory/--cpus take effect";
/// What `container run` does with `--memory`/`--cpus` without delegation: it
/// REFUSES them (`preflight_resource_limits`, exit 69). This said «accepted and
/// ignored», the behaviour before that refusal existed, in a session where
/// `run -m` refused (found validating #1222).
pub(crate) const DELEGATION_LIMITS_REFUSED: &str = "REFUSED — `container run` refuses --memory/--cpus here (DELONIX_ALLOW_UNENFORCED_LIMITS=1 runs it with no limit)";

/// `system doctor` — the host prerequisites, measured.
///
/// # Why this is a command and not a paragraph in the README
///
/// Several of this engine's promises fail SILENTLY when the host is not ready,
/// and each one has already cost somebody a session:
///
/// - **`br_netfilter`.** Namespace isolation lives in nftables chains on the
///   `forward` hook. Traffic between two containers on the SAME bridge only
///   reaches that layer if `br_netfilter` carries it there. Without the module
///   the chains ARE installed, the sets ARE populated, every command reports
///   success — and the boundary does not exist. Measured 2026-08-12 in a clean
///   VM: `teamA` reached `teamB`. It is the most expensive silent failure this
///   engine can have, because the thing that fails reads as applied.
/// - **cgroup delegation.** Without it `-m`/`--cpus` cannot be enforced, and
///   `container run` refuses them (exit 69): this says why before the refusal.
/// - **subuid/subgid.** Without a range the userns maps a single uid, and
///   images that need more than one user break in confusing ways.
///
/// It does NOT refuse anything and does NOT change anything. Whether the engine
/// should REFUSE to promise isolation on a host without `br_netfilter` is a
/// policy decision the AGENTS.md deliberately leaves open: warning is the floor,
/// refusing would be genuinely fail-closed and would break everyone running that
/// way today. This is the floor, and it breaks nobody.
fn cmd_doctor(strict: bool) -> Result<()> {
    let rootless = runtime::is_rootless();
    let mut checks: Vec<Check> = Vec::new();

    // The silent safety one goes first, on purpose.
    let module = std::path::Path::new("/sys/module/br_netfilter").is_dir();
    let call = read_sysctl("net.bridge.bridge-nf-call-iptables");
    let (ok, detail) = match (module, call.as_deref()) {
        (true, Some("1")) => (
            Some(true),
            "module loaded, bridge-nf-call-iptables=1".to_string(),
        ),
        (true, Some(other)) => (
            Some(false),
            format!("module loaded but bridge-nf-call-iptables={other}"),
        ),
        // The sysctl only EXISTS once the module is loaded, so «module absent»
        // and «cannot read the sysctl» are the same observation here.
        (false, _) => (Some(false), "module not loaded".to_string()),
        (true, None) => (None, "module loaded, sysctl unreadable".to_string()),
    };
    checks.push(Check {
        name: "br_netfilter (namespace isolation)",
        ok,
        detail,
        fix: "sudo modprobe br_netfilter && sudo sysctl -w net.bridge.bridge-nf-call-iptables=1 \
(persist: scripts/install.sh, which writes /etc/modules-load.d and /etc/sysctl.d)"
            .to_string(),
        silent: true,
    });

    let limits = runtime::cgroup_limits_apply();
    checks.push(Check {
        name: DELEGATION_CHECK_LABEL,
        ok: Some(limits),
        detail: runtime::current_cgroup_v2().unwrap_or_else(|| "<unknown>".into()),
        fix: "systemd-run --user --scope -p Delegate=yes -- delonix … \
(or, if that still lacks `cpu`: sudo delonix system setup --delegate)"
            .to_string(),
        silent: true,
    });

    // Three more promises this engine's dataplane depends on that fail
    // SILENTLY under load, never at check time: a table that is fine at rest
    // fills up only once real traffic arrives, and the kernel does not raise
    // an error when it drops for it — the workload just sees packet loss it
    // cannot explain. `install.sh --production` already tunes all three;
    // this is the runtime half that was missing — telling an operator BEFORE
    // the pressure, not after.
    checks.push(check_conntrack_table());
    checks.push(check_neigh_table());
    checks.push(check_ephemeral_port_range());

    if rootless {
        // Read the user's own line rather than assuming the login name matches.
        let user = std::env::var("USER").unwrap_or_default();
        let subid = std::fs::read_to_string("/etc/subuid").ok().map(|t| {
            t.lines()
                .filter(|l| !user.is_empty() && l.starts_with(&format!("{user}:")))
                .count()
        });
        checks.push(Check {
            name: "subuid range (more than one uid inside the container)",
            ok: subid.map(|n| n > 0),
            detail: match subid {
                Some(n) => format!("{n} line(s) for '{user}' in /etc/subuid"),
                None => "/etc/subuid unreadable".to_string(),
            },
            fix: format!(
                "sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 {user}"
            ),
            silent: true,
        });
    }

    // NOT a pass/fail check, and the first version got it wrong twice: it tested
    // `== 0` (so this host's perfectly working `80` read as broken) and printed
    // ✗ FAILED next to a `fix` that said OPTIONAL. The default (1024) is the
    // SAFE one — lowering it lets every local program bind 80-1023 — so calling
    // it a failure is how a doctor teaches people to ignore its output. It
    // reports the threshold and what it means.
    let low = read_sysctl("net.ipv4.ip_unprivileged_port_start");
    let threshold = low.as_deref().and_then(|v| v.parse::<u32>().ok());
    checks.push(Check {
        name: "lowest publishable port",
        ok: Some(true),
        detail: match threshold {
            Some(1024) => {
                "1024 (the default) — publishing below it needs `--low-ports` or root".to_string()
            }
            Some(v) => format!("{v} — `-p {v}:…` and up work without root"),
            None => "ip_unprivileged_port_start unreadable".to_string(),
        },
        fix: String::new(),
        silent: false,
    });

    for (bin, why) in [
        ("slirp4netns", "rootless networking"),
        ("nft", "firewall and isolation"),
        ("ip", "every network operation"),
    ] {
        checks.push(Check {
            name: "tool",
            ok: Some(have_tool(bin)),
            detail: format!("{bin} — {why}"),
            fix: format!("install {bin} (see scripts/install.sh)"),
            silent: false,
        });
    }

    let mut failed = 0usize;
    let mut unknown = 0usize;
    for c in &checks {
        let (mark, label) = match c.ok {
            Some(true) => ("✓", super::po::t("ok")),
            Some(false) => ("✗", super::po::t("FAILED")),
            None => ("?", super::po::t("unknown")),
        };
        let name = if c.name == "tool" { &c.detail } else { c.name };
        println!("  {mark} {label:<8} {name}");
        if c.name != "tool" {
            println!("      {}", super::output::dim(&c.detail));
        }
        match c.ok {
            Some(false) => {
                failed += 1;
                println!("      → {}", c.fix);
            }
            None => {
                unknown += 1;
                // An unmeasurable check gets the fix printed too: the reader
                // still has to decide, and hiding it would make «unknown» read
                // as «fine».
                println!("      → {}", c.fix);
            }
            Some(true) => {}
        }
    }

    println!();
    // The count of SILENT failures is called out separately, because that is
    // the number that decides whether this host is lying to its operator.
    let silent_failed = checks
        .iter()
        .filter(|c| c.ok == Some(false) && c.silent)
        .count();
    if failed == 0 && unknown == 0 {
        println!("{}", super::po::t("every prerequisite holds."));
    } else {
        println!(
            "{}",
            super::po::tf(
                "{failed} failing, {unknown} unmeasurable — {silent} break a promise SILENTLY (success is reported and the thing does not happen).",
                &[
                    ("failed", &failed.to_string()),
                    ("unknown", &unknown.to_string()),
                    ("silent", &silent_failed.to_string()),
                ],
            )
        );
    }
    // The resource findings, from the SAME rules `system resources` prints.
    // Two lists of problems with the same host, in two commands, is how an
    // operator ends up reading one and missing the other — and this is the one
    // people run when something is wrong. Only the stable classes appear here:
    // `doctor` answers «is this host able to do what the engine promises», and
    // this minute's CPU pressure is not an answer to that.
    let resource_findings: Vec<_> = {
        use delonix_linux::resource_advice as advice;
        advice::advise(&advice::collect(&state_root()))
            .into_iter()
            .filter(|f| f.class.gates())
            .collect()
    };
    if !resource_findings.is_empty() {
        println!();
        println!("{}", super::po::t("resources (delonix system resources)"));
        for f in &resource_findings {
            println!("  {:<14}{:<9}{}", f.id, f.subject, say(&f.finding));
            if let Some(a) = &f.action {
                println!("  {:<14}{:<9}→ {}", "", "", say(a));
            }
        }
    }

    if strict && (failed > 0 || !resource_findings.is_empty()) {
        return Err(delonix_model::Error::Invalid(super::po::tf(
            "{n} host prerequisite(s) not met, {r} resource finding(s) open",
            &[
                ("n", &failed.to_string()),
                ("r", &resource_findings.len().to_string()),
            ],
        )));
    }
    Ok(())
}

fn cmd_info() -> Result<()> {
    let (_, store) = open_stores()?;
    let cs = store.list()?;
    let running = cs
        .iter()
        .filter(|c| matches!(c.status, delonix_model::records::Status::Running))
        .count();

    println!("Delonix Engine {}", env!("CARGO_PKG_VERSION"));
    println!(
        "  {:<19} {}",
        super::po::t("state root:"),
        state_root().display()
    );
    let rootless = delonix_linux::is_rootless();
    println!(
        "  {:<19} {}",
        super::po::t("mode:"),
        if rootless {
            super::po::t("rootless (daemonless)")
        } else {
            super::po::t("root (daemonless)")
        }
    );
    // This is the #1 question when the limits "don't work" — so it has to be
    // answered about THIS session, not about the host in general.
    //
    // BUG FIXED HERE: it used to read `/sys/fs/cgroup/cgroup.controllers` and
    // `/sys/fs/cgroup/cgroup.subtree_control` — the files of the HOST'S ROOT
    // cgroup, which on any systemd machine list `memory` regardless. So this
    // reported `cgroup2 delegated: yes` unconditionally, including on the plain
    // SSH session where all five limits were measured to be silently inert. The
    // one command a user runs to diagnose "why aren't my limits working" gave the
    // confidently wrong answer.
    //
    // `cgroup_limits_apply` asks the engine's own question, about the base
    // `spawn` would actually use.
    let delegated = delonix_linux::cgroup_limits_apply();
    println!(
        "  {:<19} {}",
        super::po::t("cgroup2 delegated:"),
        if delegated {
            super::po::t("yes")
        } else {
            super::po::t("no — memory/cpu/pids are NOT enforced (run under systemd-run --user --scope -p Delegate=yes)")
        }
    );
    let infra = delonix_sdn::infra::status();
    println!(
        "  {:<19} {}",
        super::po::t("network infra:"),
        match infra.holder_pid {
            Some(p) => super::po::tf("up (holder pid {pid})", &[("pid", &p.to_string())]),
            None => super::po::t("down (comes up on demand)").to_string(),
        }
    );
    println!(
        "  {:<19} {} ({running} {})",
        super::po::t("containers:"),
        cs.len(),
        super::po::t("running")
    );
    println!(
        "  {:<19} {}",
        super::po::t("events:"),
        events::read(&state_root()).len()
    );
    Ok(())
}

/// Shortcut for the `Store` — `system` deals in counts, not lifecycle.
#[allow(dead_code)]
fn store_only() -> Result<Store> {
    Ok(Store::open(Store::default_root())?)
}

/// Is this cgroup a LOGIN session scope — the case where the system-wide
/// drop-in does not help?
///
/// **Pure, and the subtle half of the whole command.** systemd puts an SSH or
/// tty login in `user-<uid>.slice/session-<n>.scope`, a SIBLING of
/// `user@<uid>.service`, so `Delegate=yes` on the latter never reaches it —
/// measured on this host, where the session scope's `cgroup.subtree_control` is
/// `root:root` while the user manager's is the user's own. Telling someone in
/// that shell to write a drop-in and log back in is the answer that wastes an
/// afternoon.
///
/// A scope UNDER `user@.service` (`systemd-run --user --scope`, an app scope) is
/// a different animal: it inherits the delegation and needs no warning.
pub(crate) fn is_login_session_scope(cgroup: &str) -> bool {
    cgroup
        .rsplit('/')
        .find(|c| !c.is_empty())
        .map(|leaf| leaf.starts_with("session-") && leaf.ends_with(".scope"))
        .unwrap_or(false)
}

/// The system-wide drop-in that gives every user's `user@.service` a delegated
/// cgroup. System scope, so it needs root — and it is the only half that
/// persists across reboots.
pub(crate) const DELEGATE_DROPIN: &str =
    "/etc/systemd/system/user@.service.d/50-delonix-delegate.conf";
/// The line of [`DELEGATE_BODY`] that does the work, named on its own so the
/// `container run` refusal quotes the SAME controller list the drop-in writes
/// (a test holds the two together).
pub(crate) const DELEGATE_LINE: &str = "Delegate=cpu cpuset io memory pids";
const DELEGATE_BODY: &str = "# Written by `delonix system setup --delegate`.\n\
                             # Gives each user's systemd manager a delegated cgroup subtree, so\n\
                             # rootless containers can carry --memory/--cpus AND a\n\
                             # Kubernetes node can boot (its entrypoint refuses without `cpu`).\n\
                             #\n\
                             # The controllers are NAMED rather than `Delegate=yes`: on this host\n\
                             # `yes` produced only `memory pids`, which passes every check the\n\
                             # engine makes and still kills a kind node at boot.\n\
                             [Service]\n\
                             Delegate=cpu cpuset io memory pids\n";

/// `system setup [--delegate]` — the one command for cgroup delegation.
///
/// It exists because the engine's honest warning ("no delegation, limits will
/// not apply") left the user with a research problem: the fix is a systemd
/// drop-in whose location, scope and reboot semantics are not obvious, and the
/// answer differs for the CURRENT shell and for future ones.
///
/// **Two remedies, because there are two problems**, and this is the part every
/// StackOverflow answer gets half of. A drop-in on `user@.service` fixes user
/// services and future logins. It does NOT fix the shell you are typing in over
/// SSH: a `session-N.scope` is a SIBLING of `user@.service`, not a child, so it
/// inherits nothing from it — measured on this host, not assumed. For the live
/// session the only answer is a delegated scope of your own.
/// The cgroup v2 controllers actually available in `cgroup`.
///
/// **Reading them is the half the diagnostic was missing.** `cgroup_limits_apply`
/// answers "can I make a child and write `subtree_control`" — which is necessary
/// and says nothing about WHICH knobs exist. A host can pass that check with only
/// `memory pids` delegated, and then a Kubernetes node dies at boot with
/// `UserNS: cpu controller needs to be delegated` while `system setup` reports
/// everything fine. Measured on this host.
fn delegated_controllers(cgroup: &str) -> Vec<String> {
    std::fs::read_to_string(format!("{cgroup}/cgroup.controllers"))
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Controllers whose ABSENCE stops a Kubernetes node from booting.
///
/// Only `cpu`. Measured: `kindest/node`'s entrypoint exits with
/// `UserNS: cpu controller needs to be delegated` and nothing else in that list
/// is checked by it. This is deliberately narrower than "what a node would
/// like" — see [`NICE_CONTROLLERS`].
const FATAL_CONTROLLERS: &[&str] = &["cpu"];

/// Controllers a node uses when they are there and lives without when they are
/// not.
///
/// `cpuset` and `io` are missing on plenty of hosts where a node boots fine —
/// on Ubuntu 24.04 the root passes them down but `user.slice` does not.
/// Optional for a NODE, and only for a node: `container run` REFUSES
/// `--cpuset`/`--io-weight`/`--device-*` without them (see
/// [`refused_flags`]), so the report must not call them «optional» to
/// someone who asks for those limits.
const NICE_CONTROLLERS: &[&str] = &["cpuset", "io", "memory", "pids"];

/// The controllers `container run` refuses flags for when they are absent
/// (`preflight_controller_limits`). `memory`/`cpu` are not here: their refusal
/// hangs off whether there is delegation at all, which the `limits:` line says.
const REFUSING_CONTROLLERS: &[&str] = &["cpuset", "io"];

/// The `container run` flags refused on a host whose container cgroup has only
/// `have`. **Pure**; the flag names come from `flags_of_controller`, the same
/// source the refusal itself quotes.
pub(crate) fn refused_flags(have: &[String]) -> Vec<&'static str> {
    REFUSING_CONTROLLERS
        .iter()
        .filter(|c| !have.iter().any(|h| h == *c))
        .flat_map(|c| runtime::flags_of_controller(c).iter().copied())
        .collect()
}

/// Splits the missing controllers into the ones that BREAK a Kubernetes node
/// and the ones that merely limit it. **Pure**, so the rule is testable without
/// a cgroup tree.
///
/// The previous version returned one flat list and the caller printed the `cpu`
/// error text next to it — so a host missing only `cpuset`/`io` was told
/// `cluster create` would fail with a message quoting a controller it actually
/// had. Two different facts wearing the same sentence.
pub(crate) fn missing_controllers(have: &[String]) -> (Vec<&'static str>, Vec<&'static str>) {
    let absent = |set: &[&'static str]| -> Vec<&'static str> {
        set.iter()
            .copied()
            .filter(|c| !have.iter().any(|h| h == c))
            .collect()
    };
    (absent(FATAL_CONTROLLERS), absent(NICE_CONTROLLERS))
}

/// Whose delegation `system setup` reports on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupSubject {
    /// A rootless run: this process's own cgroup.
    Rootless,
    /// Root with nobody behind it (a root login, a unit): `delonix.slice`.
    Root,
    /// Root through `sudo`, on behalf of the user who typed it.
    ///
    /// That user runs the rootless containers. Root's own view answers nothing
    /// about them: the `sudo` process sits in THEIR session scope, and the
    /// root probes ask about `delonix.slice`, a base they never use — so a
    /// host whose `user@.service` lacks `io` was told «Nothing to do.».
    Sudo(u32),
}

/// **Pure.** A `SUDO_UID` of `0` (sudo from a root shell) is plain root, and
/// so is one that does not parse.
pub(crate) fn setup_subject(rootless: bool, sudo_uid: Option<&str>) -> SetupSubject {
    if rootless {
        return SetupSubject::Rootless;
    }
    match sudo_uid.and_then(|s| s.trim().parse::<u32>().ok()) {
        Some(uid) if uid != 0 => SetupSubject::Sudo(uid),
        _ => SetupSubject::Root,
    }
}

/// What the diagnosis concluded, before anything is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Nothing the drop-in adds is missing.
    NothingToDo,
    /// Something is missing that the drop-in on `user@.service` brings.
    DropinFixes,
    /// Something is wrong that the drop-in does not touch (root without
    /// cgroup v2, `delonix.slice` not handing controllers down).
    OtherCause,
}

/// What `system setup` does about the drop-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DropinStep {
    /// Print the diagnosis; write nothing.
    Report,
    /// Write the drop-in.
    Write,
    /// `--delegate` was asked for a drop-in that is needed, without root.
    NeedsRoot,
}

/// **Pure**, and the reason it exists: `--delegate` as root used to be
/// decided INSIDE the diagnosis branches, and only one of them — rootless
/// view, limits apply, `cpu` missing — reached the write. Under `sudo` the
/// process is root, so the root view ran, and it returned «Nothing to do.»
/// (or «delegation is not the blocker») without writing. The command the
/// `container run` refusal and the docs point at almost never wrote the file.
///
/// Now the diagnosis only reports, and this decides once: as root,
/// `--delegate` writes whatever the diagnosis said — the operator asked for
/// the file, and it is idempotent.
pub(crate) fn dropin_step(delegate: bool, subject: SetupSubject, needed: bool) -> DropinStep {
    match (delegate, subject) {
        (false, _) => DropinStep::Report,
        (true, SetupSubject::Rootless) if needed => DropinStep::NeedsRoot,
        (true, SetupSubject::Rootless) => DropinStep::Report,
        (true, SetupSubject::Root | SetupSubject::Sudo(_)) => DropinStep::Write,
    }
}

fn cmd_setup(delegate: bool) -> Result<()> {
    let subject = setup_subject(
        runtime::is_rootless(),
        std::env::var("SUDO_UID").ok().as_deref(),
    );
    // Reports only. No branch in here writes or returns early past the
    // decision below — that is what kept `sudo … --delegate` from writing.
    let verdict = match subject {
        SetupSubject::Sudo(uid) => diagnose_invoking_user(uid),
        SetupSubject::Rootless | SetupSubject::Root => {
            diagnose_this_process(subject == SetupSubject::Rootless)
        }
    };
    let needed = verdict == Verdict::DropinFixes;
    match dropin_step(delegate, subject, needed) {
        DropinStep::Write => write_delegate_dropin(subject),
        DropinStep::NeedsRoot => Err(Error::Invalid(
            super::po::t(
                "--delegate writes under /etc/systemd/system and needs root: re-run it with \
                 sudo. (This run changed nothing.)",
            )
            .to_string(),
        )),
        DropinStep::Report => {
            match verdict {
                Verdict::NothingToDo => println!("\n{}", super::po::t("Nothing to do.")),
                Verdict::DropinFixes if subject == SetupSubject::Rootless => println!(
                    "\n{}",
                    super::po::t(
                        "To write the drop-in: sudo delonix system setup --delegate. (This run \
                         changed nothing.)"
                    )
                ),
                Verdict::DropinFixes => println!(
                    "\n{}",
                    super::po::t("Re-run with --delegate to write it. (This run changed nothing.)")
                ),
                Verdict::OtherCause => {}
            }
            Ok(())
        }
    }
}

/// The `controllers:`/`missing:`/`absent:`/`refused:` lines, shared by both
/// views so they cannot word the same fact two ways. Returns the missing
/// controllers that break a Kubernetes node.
fn print_controller_lines(have: &[String], refused: &[&str]) -> Vec<&'static str> {
    println!(
        "  controllers: {}",
        if have.is_empty() {
            "<none readable>".to_string()
        } else {
            have.join(" ")
        }
    );
    let (fatal, nice) = missing_controllers(have);
    if !fatal.is_empty() {
        println!(
            "  missing:  {}  {}",
            fatal.join(" "),
            super::po::t("← a Kubernetes node CANNOT boot without this")
        );
    }
    if !nice.is_empty() {
        println!(
            "  absent:   {}  {}",
            nice.join(" "),
            super::po::t("← a Kubernetes node boots without them")
        );
    }
    if !refused.is_empty() {
        println!(
            "  refused:  {}  {}",
            refused.join(" "),
            super::po::t(
                "← `container run` REFUSES these here (exit 69): the container's cgroup has no \
                 controller for them. A `systemd-run --user --scope` does not bring it — a scope \
                 only gets what user@.service has."
            )
        );
    }
    fatal
}

/// The follow-up the drop-in needs, for `uid` when it is known. The msgid
/// carries a literal `user@<uid>.service` in every language, so the real uid
/// is substituted after translation.
fn restart_follow_up(uid: Option<u32>) -> String {
    let text = super::po::t(
        "then `systemctl daemon-reload` and `systemctl restart user@<uid>.service` (it ends \
         that user's sessions) or reboot — daemon-reload alone is not enough",
    );
    match uid {
        Some(uid) => text.replace("<uid>", &uid.to_string()),
        None => text.to_string(),
    }
}

/// The report as root through `sudo`: about `uid`'s user manager, where that
/// user's rootless containers get their cgroup — not about root's.
fn diagnose_invoking_user(uid: u32) -> Verdict {
    let manager = runtime::user_manager_cgroup(uid);
    println!("{}", super::po::t("cgroup delegation"));
    println!(
        "  mode:     root (sudo) — {}",
        super::po::tf(
            "reporting for uid {uid}, who runs the rootless containers",
            &[("uid", &uid.to_string())]
        )
    );
    println!("  cgroup:   {manager}");
    if !std::path::Path::new(&manager).is_dir() {
        println!(
            "\n{}",
            super::po::tf(
                "user@{uid}.service is not running (no session, no linger), so there is nothing \
                 to read. The drop-in applies the next time it starts.",
                &[("uid", &uid.to_string())]
            )
        );
        return Verdict::DropinFixes;
    }
    println!(
        "            {}",
        super::po::t(
            "(what a container under user@.service gets — a desktop session or `systemd-run \
             --user --scope`; an SSH session scope gets none of it)"
        )
    );
    let have = runtime::user_leaf_controllers(uid);
    let refused = refused_flags(&have);
    let fatal = print_controller_lines(&have, &refused);
    if fatal.is_empty() && refused.is_empty() {
        return Verdict::NothingToDo;
    }
    println!(
        "\n{}\n\n     {DELEGATE_DROPIN}\n       [Service]\n       {DELEGATE_LINE}\n\n     {}",
        super::po::tf(
            "What fixes this for uid {uid} is the drop-in (root, once per host):",
            &[("uid", &uid.to_string())]
        ),
        restart_follow_up(Some(uid)),
    );
    Verdict::DropinFixes
}

/// The report about this process's own cgroup: rootless, or root with nobody
/// behind it.
fn diagnose_this_process(rootless: bool) -> Verdict {
    let ok = runtime::cgroup_limits_apply();
    let cur = runtime::current_cgroup_v2().unwrap_or_else(|| "<unknown>".into());

    println!("{}", super::po::t("cgroup delegation"));
    println!("  mode:     {}", if rootless { "rootless" } else { "root" });
    println!("  cgroup:   {cur}");
    println!(
        "  limits:   {}",
        if ok {
            super::po::t(DELEGATION_LIMITS_APPLY)
        } else {
            super::po::t(DELEGATION_LIMITS_REFUSED)
        }
    );

    // Asked of what a container leaf would REALLY get, not of `cur`: the same
    // probe `container run` refuses on, so the two cannot disagree.
    let refused = refused_flags(&runtime::leaf_controllers());
    let fatal = print_controller_lines(&delegated_controllers(&cur), &refused);

    if ok && fatal.is_empty() {
        if refused.is_empty() {
            // `cpuset`/`io` absent is the NORMAL state on a stock Ubuntu and a
            // Kubernetes node boots without them — but that is only «nothing to
            // do» while nobody asks for the limits they carry.
            return Verdict::NothingToDo;
        }
        if !rootless {
            println!(
                "\n{}",
                super::po::t(
                    "Running as root and delonix.slice does not hand these controllers down: \
                     check that /sys/fs/cgroup/cgroup.controllers lists them."
                )
            );
            return Verdict::OtherCause;
        }
        println!(
            "\n{}\n\n     {DELEGATE_DROPIN}\n       [Service]\n       {DELEGATE_LINE}\n\n     {}",
            super::po::t(
                "Container limits work, but not the refused flags above. Only this fixes them \
                 (root, once per host):"
            ),
            restart_follow_up(None),
        );
        return Verdict::DropinFixes;
    }
    // Limits apply but a controller a k8s node needs is absent. Reporting
    // "nothing to do" here — which is what this did — sends the operator into a
    // 90-second timeout and a dead node with no connection to this command.
    if ok && !fatal.is_empty() {
        println!(
            "\n{}",
            super::po::t(
                "Container limits work, but `cpu` is not delegated here. `delonix cluster create` \
                 (kind mode) will fail: the node's entrypoint exits with `UserNS: cpu controller \
                 needs to be delegated`.",
            )
        );
        // THE FREE FIX FIRST. A delegated scope needs no root, no reboot and no
        // change to the machine, and on a stock Ubuntu it is usually enough —
        // `user@.service` already ships `Delegate=pids memory cpu`, and what is
        // missing is only that THIS shell's slice does not pass `cpu` down.
        // Leading with the /etc drop-in sent people to change the whole machine
        // for something a prefix on one command already solves.
        println!(
            "\n  1. {}\n     systemd-run --user --scope -p Delegate=yes -- delonix cluster create …\n     {}",
            super::po::t("Try this first — no root, no reboot, works right now:"),
            super::po::t("(check it with: systemd-run --user --scope -p Delegate=yes -- delonix system setup)"),
        );
        println!(
            "\n  2. {}\n     {DELEGATE_DROPIN}\n     {}",
            super::po::t(
                "Only if the above still says `cpu` is missing (needs root, survives reboot):"
            ),
            restart_follow_up(None),
        );
        return Verdict::DropinFixes;
    }
    if !rootless {
        // As root the engine owns `delonix.slice` outright; a missing delegation
        // there is a different problem (cgroup v1, or no cgroup2 mount) and this
        // drop-in would not touch it.
        println!(
            "\n{}",
            super::po::t(
                "Running as root: delegation is not the blocker. Check that cgroup v2 is \
                 mounted (`stat -fc %T /sys/fs/cgroup` should say `cgroup2fs`)."
            )
        );
        return Verdict::OtherCause;
    }

    println!(
        "\n{}",
        super::po::t("Two fixes, for two different problems:")
    );
    println!(
        "\n  1. {}\n     systemd-run --user --scope -p Delegate=yes -- delonix container run ...",
        super::po::t("THIS shell, right now (no root):")
    );
    if is_login_session_scope(&cur) {
        println!(
            "     {}",
            super::po::t(
                "(you are in an SSH/login session scope — a SIBLING of user@.service, so \
                 fix 2 alone will NOT reach it)"
            )
        );
    }
    println!(
        "\n  2. {}\n     {DELEGATE_DROPIN}",
        super::po::t("every FUTURE user session (needs root, survives reboot):")
    );
    Verdict::DropinFixes
}

/// Writes the system-wide delegation drop-in. The ONE place it is written, so
/// the remedy cannot drift between the diagnoses that lead here.
fn write_delegate_dropin(subject: SetupSubject) -> Result<()> {
    // `dropin_step` never sends a rootless run here; this is the last guard.
    // SAFETY: geteuid() has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Err(Error::Invalid(
            super::po::t(
                "--delegate writes under /etc/systemd/system and needs root: re-run it with \
                 sudo. (This run changed nothing.)",
            )
            .to_string(),
        ));
    }
    let dir = std::path::Path::new(DELEGATE_DROPIN)
        .parent()
        .expect("drop-in path has a parent");
    std::fs::create_dir_all(dir).map_err(|e| Error::Runtime {
        context: "create_dir_all",
        message: format!("{}: {e}", dir.display()),
    })?;
    std::fs::write(DELEGATE_DROPIN, DELEGATE_BODY).map_err(|e| Error::Runtime {
        context: "write",
        message: format!("{DELEGATE_DROPIN}: {e}"),
    })?;
    println!("\n{DELEGATE_DROPIN} {}", super::po::t("written"));
    // Best effort on purpose: the file on disk is the durable half. A failing
    // `daemon-reload` (no systemd in a container image, for instance) must not
    // make a successful write report as failure.
    let reloaded = std::process::Command::new("systemctl")
        .arg("daemon-reload")
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    println!(
        "{}",
        if reloaded {
            super::po::t("systemctl daemon-reload: ok")
        } else {
            super::po::t("systemctl daemon-reload: FAILED — run it by hand")
        }
    );
    // NOT done here: restarting user@ ends that user's sessions — possibly the
    // one this `sudo` runs in. And NOT optional: measured 2026-08-19,
    // daemon-reload makes user@.service LIST `io` while a new `Delegate=yes`
    // scope is still born without it — the user manager only re-enables its
    // subtree on restart. «Next login» was wrong too: a lingering manager, or
    // a second open session, keeps it running.
    let unit = match subject {
        SetupSubject::Sudo(uid) => format!("user@{uid}.service"),
        SetupSubject::Root | SetupSubject::Rootless => "user@<uid>.service".to_string(),
    };
    println!(
        "\n{}\n     systemctl restart {unit}\n{}",
        super::po::t(
            "Not in effect yet. daemon-reload alone is a false green: user@.service lists the \
             controllers while a new scope is still born without them. Restart the user \
             manager (it ends that user's sessions) or reboot:"
        ),
        super::po::t(
            "Then check it AS THAT USER, not as root: \
             systemd-run --user --scope -p Delegate=yes -- delonix system setup"
        ),
    );
    Ok(())
}

#[cfg(test)]
mod setup_tests {
    use super::is_login_session_scope;

    #[test]
    fn login_scope_is_the_only_one_the_dropin_does_not_reach() {
        // The painful case: sibling of user@.service, subtree_control root:root.
        assert!(is_login_session_scope(
            "/sys/fs/cgroup/user.slice/user-1000.slice/session-223.scope"
        ));
        // A scope BELOW user@.service inherits the delegation — warning here
        // would send the person to fix a problem they don't have.
        assert!(!is_login_session_scope(
            "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/run-r0.scope"
        ));
        assert!(!is_login_session_scope(
            "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service"
        ));
        assert!(!is_login_session_scope("/sys/fs/cgroup/"));
        assert!(!is_login_session_scope(""));
    }

    #[test]
    fn only_the_leaf_decides() {
        // A path that CONTAINS "session-N.scope" in the middle, but whose leaf
        // is something else, is not a login session — the first version of this
        // function used `contains` and would have said yes.
        assert!(!is_login_session_scope(
            "/sys/fs/cgroup/user.slice/session-9.scope/delonix/dlx-abc"
        ));
    }

    /// A missing `cpu` and a missing `cpuset`/`io` are DIFFERENT facts, and the
    /// first version of this returned a single list.
    ///
    /// The consequence was measured, not imagined: on a stock Ubuntu 24.04 the
    /// `user.slice` does not pass `cpuset`/`io` downward — that is the NORMAL
    /// state — and the command said `cluster create` would fail, citing the
    /// error of a controller the machine actually had. It told you to edit
    /// `/etc` for a delegation that `subtree_control` (root's) was never going
    /// to pass.
    #[test]
    fn only_cpu_is_fatal_for_a_kubernetes_node() {
        let have = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        // This host's case inside a delegated scope: the node starts up.
        let (fatal, nice) = super::missing_controllers(&have(&["cpu", "memory", "pids"]));
        assert!(fatal.is_empty(), "cpu present ⇒ nothing fatal");
        assert_eq!(nice, vec!["cpuset", "io"]);

        // The case that really breaks a node.
        let (fatal, _) = super::missing_controllers(&have(&["memory", "pids"]));
        assert_eq!(fatal, vec!["cpu"]);

        // All delegated: nothing to say.
        let (fatal, nice) =
            super::missing_controllers(&have(&["cpu", "cpuset", "io", "memory", "pids"]));
        assert!(fatal.is_empty() && nice.is_empty());
    }

    /// «Optional» only for a node. The host measured on 2026-09-27 (`cpu
    /// memory pids`) must be shown the flags `container run` refuses — it
    /// used to say «optional; nothing here needs them» while
    /// `--device-write-bps` was accepted and ignored.
    #[test]
    fn without_io_or_cpuset_the_report_names_the_refused_flags() {
        let have = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let refused = super::refused_flags(&have(&["cpu", "memory", "pids"]));
        for flag in ["--cpuset", "--io-weight", "--device-write-bps"] {
            assert!(refused.contains(&flag), "{flag} missing: {refused:?}");
        }
        assert!(
            !refused.contains(&"--cpus"),
            "cpu is delegated: {refused:?}"
        );
        assert!(super::refused_flags(&have(&["cpu", "cpuset", "io", "memory", "pids"])).is_empty());
    }

    /// `sudo delonix system setup --delegate` is the command the `container
    /// run` refusal and the docs send people to, and before this it wrote
    /// the file only in ONE diagnosis branch (rootless view, `cpu` missing),
    /// which a root process never takes: under sudo it printed «Nothing to
    /// do.» or «delegation is not the blocker» and returned. As root,
    /// `--delegate` must write whatever the diagnosis concluded.
    #[test]
    fn delegate_as_root_always_writes() {
        use super::{dropin_step, DropinStep, SetupSubject};
        for subject in [SetupSubject::Root, SetupSubject::Sudo(1000)] {
            for needed in [false, true] {
                assert_eq!(
                    dropin_step(true, subject, needed),
                    DropinStep::Write,
                    "{subject:?}, needed={needed}"
                );
            }
        }
    }

    /// Without `--delegate` nothing is written, root or not; rootless,
    /// `--delegate` is refused only when the drop-in would change something.
    #[test]
    fn without_delegate_nothing_is_written_and_rootless_needs_root() {
        use super::{dropin_step, DropinStep, SetupSubject};
        for subject in [
            SetupSubject::Rootless,
            SetupSubject::Root,
            SetupSubject::Sudo(1000),
        ] {
            for needed in [false, true] {
                assert_eq!(dropin_step(false, subject, needed), DropinStep::Report);
            }
        }
        assert_eq!(
            dropin_step(true, SetupSubject::Rootless, true),
            DropinStep::NeedsRoot
        );
        assert_eq!(
            dropin_step(true, SetupSubject::Rootless, false),
            DropinStep::Report
        );
    }

    /// Under sudo the report is about the user who typed it: their
    /// `user@.service` is where the rootless containers get a cgroup.
    #[test]
    fn sudo_uid_names_the_subject() {
        use super::{setup_subject, SetupSubject};
        assert_eq!(setup_subject(false, Some("1000")), SetupSubject::Sudo(1000));
        assert_eq!(
            setup_subject(false, Some(" 1001\n")),
            SetupSubject::Sudo(1001)
        );
        // sudo from a root shell, no sudo at all, garbage: plain root.
        assert_eq!(setup_subject(false, Some("0")), SetupSubject::Root);
        assert_eq!(setup_subject(false, None), SetupSubject::Root);
        assert_eq!(setup_subject(false, Some("walter")), SetupSubject::Root);
        // A rootless process with a stale SUDO_UID (`sudo -u walter …`) is
        // still reporting about itself.
        assert_eq!(setup_subject(true, Some("1000")), SetupSubject::Rootless);
    }

    /// The follow-up names the real unit when the uid is known, in every
    /// language — the msgid carries a literal `user@<uid>.service`.
    #[test]
    fn the_follow_up_names_the_restart_with_the_real_uid() {
        let known = super::restart_follow_up(Some(1000));
        assert!(
            known.contains("systemctl restart user@1000.service"),
            "{known}"
        );
        assert!(known.contains("daemon-reload"), "{known}");
        assert!(!known.contains("<uid>"), "{known}");
        assert!(super::restart_follow_up(None).contains("user@<uid>.service"));
    }

    /// The `container run` refusal quotes `DELEGATE_LINE`; the file
    /// `--delegate` writes is `DELEGATE_BODY`. If they diverge, the error tells
    /// the operator to write one thing and setup writes another.
    #[test]
    fn the_written_drop_in_contains_the_quoted_line() {
        assert!(super::DELEGATE_BODY.contains(super::DELEGATE_LINE));
        for ctrl in ["cpu", "cpuset", "io", "memory", "pids"] {
            assert!(
                super::DELEGATE_LINE.split(['=', ' ']).any(|w| w == ctrl),
                "{ctrl}"
            );
        }
    }
}

/// `system df` has to account for the WHOLE store.
///
/// Measured on a real node at 2026-09-09: a state root of 190 GiB reported
/// 105 GiB. `build-cache` (23 GiB), `vms/` (59 GiB of live VM overlay disks and
/// their data) and `images-build` (2.6 GiB) were not on the five-row list, and
/// nothing said so — the table just summed to less. 45 % of the disk was
/// invisible to the one command an operator runs to find it.
///
/// The list of named areas is now closed by an `other` bucket, so the property
/// this test fixes is not «these eight labels exist» (a list can always grow a
/// ninth directory nobody adds to it) but «the rows sum to the store».
#[cfg(test)]
mod df_tests {
    use super::*;

    fn write(path: &std::path::Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    /// The closure property, and the regression that motivated it: a directory
    /// the named list does not know about is still COUNTED, in `other`.
    #[test]
    fn the_rows_account_for_everything_in_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Two named areas…
        write(&root.join("blobs/a"), 4096);
        write(&root.join("build-cache/aa/layer.tar"), 8192);
        // …and two the list has never heard of: a directory and a loose file.
        write(&root.join("a-subsystem-invented-tomorrow/data"), 16384);
        write(&root.join("stray.bin"), 2048);

        let rows = df_rows(root);
        let total: u64 = rows.iter().map(|r| r.bytes).sum();
        let on_disk = dir_size(root);
        assert_eq!(
            total, on_disk,
            "the rows sum to {total} and the store holds {on_disk} — some area is not counted"
        );

        let other = rows.iter().find(|r| r.label == "other").unwrap();
        assert!(
            other.bytes >= 16384 + 2048,
            "what the list does not name has to land in `other`, and {} bytes did",
            other.bytes
        );
    }

    /// The three areas whose absence was the bug. Named explicitly: a future
    /// tidy-up that drops one of them would otherwise pass, because `other`
    /// would silently absorb it — correct for the total, and a regression for
    /// the operator, who would stop seeing WHICH thing is eating the disk.
    #[test]
    fn the_three_areas_that_were_missing_have_their_own_row() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for d in ["vms", "build-cache", "images-build"] {
            write(&root.join(d).join("f"), 1024);
        }
        let rows = df_rows(root);
        for label in ["VM disks", "build cache", "image builds"] {
            let row = rows.iter().find(|r| r.label == label).unwrap_or_else(|| {
                panic!("`{label}` no longer has a row of its own in `system df`")
            });
            assert!(row.bytes >= 1024, "`{label}` measured {} bytes", row.bytes);
        }
    }

    /// An empty root is not an error, and every area still has a row: a table
    /// that hides its zeros makes «the area is gone» and «the area is empty»
    /// look the same.
    #[test]
    fn an_empty_root_still_prints_every_area() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let rows = df_rows(root);
        assert_eq!(rows.len(), DF_AREAS.len() + 1);
        assert!(rows.iter().all(|r| r.bytes == 0));
        // …and none of them as a lower bound: a directory that was never
        // created is not a tree this uid failed to read.
        assert!(
            rows.iter().all(|r| r.complete),
            "a missing area must not print as `≥ 0 B`: {:?}",
            rows.iter()
                .filter(|r| !r.complete)
                .map(|r| r.label.as_str())
                .collect::<Vec<_>>()
        );
    }
}

/// The text of the units `--install-timer` writes.
///
/// Promised by name in `install_timer_unit`'s own doc comment since ADR-0129
/// F1 — and NOT WRITTEN until F5a, which is the whole reason that promise is
/// worth keeping in a test and not in prose: the sharing it justifies (the
/// regulator's units and the meter's, from one writer) is exactly the change
/// that could have moved the regulator's text without anyone noticing.
#[cfg(test)]
mod timer_unit_text_tests {
    use super::*;

    fn regulate_unit(floor: u64) -> TimerUnit<'static> {
        TimerUnit {
            stem: "regulate",
            written_by: "delonix system regulate --install-timer",
            revert: "delonix system regulate --uninstall-timer",
            service_description: "Delonix resource regulator (one decision)",
            timer_description: "Delonix resource regulator",
            exec_args: vec![format!("system regulate --apply --once --floor {floor}")],
            persistent_rationale:
                "# A decision missed while the machine was off is not worth catching\n\
                 # up on: pressure from last week is not pressure.",
            context: "regulate timer",
        }
    }

    #[test]
    fn the_regulate_timer_units_are_unchanged() {
        assert_eq!(
            service_unit_text(&regulate_unit(128), "/usr/local/bin/delonix"),
            "# Written by `delonix system regulate --install-timer`.\n\
             # Revert: delonix system regulate --uninstall-timer\n\
             [Unit]\n\
             Description=Delonix resource regulator (one decision)\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             ExecStart=/usr/local/bin/delonix system regulate --apply --once --floor 128\n"
        );
        assert_eq!(
            timer_unit_text(&regulate_unit(128), 60),
            "# Written by `delonix system regulate --install-timer`.\n\
             [Unit]\n\
             Description=Delonix resource regulator every 60s\n\
             \n\
             [Timer]\n\
             OnBootSec=60s\n\
             OnUnitActiveSec=60s\n\
             AccuracySec=1s\n\
             # A decision missed while the machine was off is not worth catching\n\
             # up on: pressure from last week is not pressure.\n\
             Persistent=false\n\
             \n\
             [Install]\n\
             WantedBy=timers.target\n"
        );
    }

    fn execs(unit: &TimerUnit<'_>) -> Vec<String> {
        service_unit_text(unit, "delonix")
            .lines()
            .filter_map(|l| l.strip_prefix("ExecStart=delonix ").map(str::to_string))
            .collect()
    }

    /// Hibernation is opt-in: the plain timer meters, and nothing in it may ever
    /// stop a workload.
    #[test]
    fn the_finops_timer_only_meters_unless_it_is_asked_to_reclaim() {
        assert_eq!(
            execs(&finops_unit(false)),
            ["system finops --sample --once"]
        );
        // In this order: the pass reads the sample taken a moment before.
        assert_eq!(
            execs(&finops_unit(true)),
            [
                "system finops --sample --once",
                "system finops --reclaim --apply"
            ]
        );
        // The same unit files, so one install replaces the other.
        assert_eq!(finops_unit(true).stem, finops_unit(false).stem);
    }

    #[test]
    fn half_a_request_for_a_reclaiming_timer_is_refused() {
        for (reclaim, apply) in [(true, false), (false, true)] {
            assert!(cmd_finops_timer(true, reclaim, apply, 60).is_err());
        }
    }

    /// `--apply` is the regulator's LICENCE TO WRITE, and `--once` is what
    /// stops a timer's own service from looping forever beside the next fire.
    /// Both live in `exec_args`, far from the text above, so they are asserted
    /// where the unit actually carries them.
    #[test]
    fn the_timer_service_runs_once_and_is_allowed_to_write() {
        let text = service_unit_text(&regulate_unit(256), "delonix");
        let exec = text
            .lines()
            .find(|l| l.starts_with("ExecStart="))
            .expect("the service has an ExecStart");
        assert_eq!(
            exec,
            "ExecStart=delonix system regulate --apply --once --floor 256"
        );
    }
}
