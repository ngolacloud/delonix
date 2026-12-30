//! `delonix system boot` — install systemd units so the running containers
//! come back UP automatically when the host boots, with no manual restart.
//! Moved here from `net boot` (B2 of the CLI restructuring): this is about
//! the ENGINE surviving a reboot, not about SDN plumbing.
//!
//! Rootless installs USER units + linger (start at boot without a login);
//! root installs system units. There's no daemon: each unit's `ExecStart` is
//! `delonix container start <name>` and `ExecStop` is `delonix container stop`.

use clap::Subcommand;
use delonix_linux::{self as runtime};
use delonix_model::{Error, Result};
use delonix_oci::ImageStore;
use delonix_state::Store;

use super::util::open_stores;

#[derive(Subcommand)]
pub enum BootCmd {
    /// Install + enable systemd units so containers come back after a reboot.
    ///
    /// Covers the ones running now AND the ones whose own policy says they
    /// should be (`always`/`unless-stopped`) — a reboot kills the supervisor, so
    /// those are stopped precisely when it matters. Stale units whose container
    /// is gone are removed. Rootless uses user units + linger.
    Enable {
        /// Restart policy baked into the units (`no|on-failure[:max]|always|unless-stopped`).
        ///
        /// Omitted, each unit inherits the container's own policy (`always` if it
        /// has none). Given, it applies to every unit — including `no`.
        #[arg(long)]
        restart: Option<String>,
    },
    /// Disable + remove the generated boot units.
    Disable,
    /// Show boot-persistence status (installed units + mode).
    Status,
}

/// Prefix of the units THIS command generates — and nothing else.
///
/// **It used to be `delonix-`, and as root that matched `delonix-cri.service`**:
/// the unit `cluster apply` installs in `/etc/systemd/system` and the golden VM
/// image enables, i.e. the kubelet's CRI endpoint. A `net boot disable` on a
/// Kubernetes node therefore disabled and DELETED the runtime the node is built
/// on, and `status` listed it as if this command had generated it.
///
/// The generated units carry a prefix only they can have, so the sweep can never
/// reach a unit somebody else installed.
const UNIT_PREFIX: &str = "delonix-boot-";

/// Is this a unit `system boot enable` generated, judged by its NAME alone?
///
/// Only the current shape. The legacy `delonix-<name>.service` form is handled
/// by [`claims_unit`], which reads the file: by name it is indistinguishable
/// from any other `delonix-*.service` in a shared unit directory.
fn is_boot_unit(name: &str) -> bool {
    if !name.ends_with(".service") {
        return false;
    }
    name.starts_with(UNIT_PREFIX)
}

/// The engine's own marker, written into every unit this command generates
/// (`container_unit`, `vm_unit`). Nothing a user writes by hand carries it.
const OWN_MARKER: &str = "DELONIX_INTERNAL=1";

/// Does this command own the unit at `path`, and may it therefore DELETE it?
///
/// Name alone is not enough, and that is the whole point. `enable` names its
/// units `delonix-boot-` ([`UNIT_PREFIX`]), but a `disable` also has to clean
/// up what a version before the prefix installed — so the rule used to accept
/// any `delonix-*.service`, with `delonix-cri.service` and
/// `delonix-node-api.service` carved out BY NAME. The second was added after
/// `serve node-api --install-units` began writing into this very directory and
/// a `disable` deleted the service its socket unit starts.
///
/// A blocklist cannot keep up, because this directory is shared with
/// everything else the user runs. Measured on a maintainer's host 2026-10-18:
/// `~/.config/systemd/user/` held `delonix-issues-sync.service` — tooling with
/// nothing to do with bringing containers back after a reboot — and the legacy
/// clause claimed it. `system boot disable` would have REMOVED it
/// (`std::fs::remove_file`, in the `Disable` arm), and this is the one leaf of
/// the nineteen unexecuted ones with zero checks.
///
/// So the legacy shape is now identified by CONTENT: a `delonix-*.service` that
/// carries [`OWN_MARKER`] was written by this engine and is ours to remove; one
/// that does not is somebody else's and is left alone. An unreadable file is
/// NOT claimed — erring toward a leftover an operator can delete, never toward
/// a deletion they cannot undo.
fn claims_unit(name: &str, path: &std::path::Path) -> bool {
    if is_boot_unit(name) {
        return true;
    }
    if !name.ends_with(".service") || !name.starts_with("delonix-") {
        return false;
    }
    // Kept even though the marker test below would also exclude them: these two
    // are load-bearing (the kubelet's CRI endpoint, and the node API's socket
    // unit), and a regression here is worse than a redundant check.
    if name == "delonix-cri.service" || name == "delonix-node-api.service" {
        return false;
    }
    std::fs::read_to_string(path)
        .map(|t| t.contains(OWN_MARKER))
        .unwrap_or(false)
}

pub fn run(action: BootCmd) -> Result<()> {
    let (_images, store) = open_stores()?;
    let rootless = runtime::is_rootless();
    let exe = delonix_node::own_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "delonix".into());
    let root = ImageStore::default_root();
    let (unit_dir, user_mode, wanted_by) = if rootless {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        (
            std::path::PathBuf::from(home).join(".config/systemd/user"),
            true,
            "default.target",
        )
    } else {
        (
            std::path::PathBuf::from("/etc/systemd/system"),
            false,
            "multi-user.target",
        )
    };
    let sysctl = |args: &[&str]| -> bool {
        let mut c = std::process::Command::new("systemctl");
        if user_mode {
            c.arg("--user");
        }
        c.args(args).status().map(|s| s.success()).unwrap_or(false)
    };
    // The same call, but keeping stdout: `status` needs the ANSWER and not just
    // the exit code, because the exit code is exactly what cannot tell a
    // disabled unit from a broken one (#1132). `None` means systemctl could not
    // be run or said nothing — which is not an answer either.
    let sysctl_show = |name: &str| -> Option<String> {
        let mut c = std::process::Command::new("systemctl");
        if user_mode {
            c.arg("--user");
        }
        let out = c
            .args([
                "show",
                "--property=LoadState",
                "--property=UnitFileState",
                name,
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    };

    match action {
        BootCmd::Enable { restart } => enable(
            &store,
            &unit_dir,
            &exe,
            &root.display().to_string(),
            wanted_by,
            rootless,
            user_mode,
            restart,
            &sysctl,
        ),
        BootCmd::Disable => {
            let mut n = 0;
            if let Ok(rd) = std::fs::read_dir(&unit_dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if claims_unit(&name, &e.path()) {
                        sysctl(&["disable", &name]);
                        let _ = std::fs::remove_file(e.path());
                        n += 1;
                    }
                }
            }
            sysctl(&["daemon-reload"]);
            let user = std::env::var("USER").unwrap_or_default();
            println!("boot: removed {n} unit(s). (linger unchanged — `loginctl disable-linger {user}` to turn it off)");
            Ok(())
        }
        BootCmd::Status => {
            println!(
                "mode:  {}",
                if rootless {
                    "rootless (user units + linger)"
                } else {
                    "root (system units)"
                }
            );
            println!("dir:   {}", unit_dir.display());
            let mut any = false;
            if let Ok(rd) = std::fs::read_dir(&unit_dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if claims_unit(&name, &e.path()) {
                        let state = unit_state(sysctl_show(&name).as_deref());
                        println!("  {name}  [{}]", state.label());
                        any = true;
                    }
                }
            }
            if !any {
                println!("  (no boot units — run `delonix system boot enable`)");
            }
            Ok(())
        }
    }
}

/// What systemd answers about one boot unit — in the two halves that fail
/// differently, because `is-enabled` collapses them into one exit code.
///
/// `UnitFileState` answers "is it wired into a target"; `LoadState` answers the
/// question BEFORE it — "can systemd read this file at all". A unit with a
/// syntax error, with no `ExecStart`, or that `daemon-reload` has never seen is
/// `LoadState=error|not-found|bad-setting`: it will not run at the next boot,
/// and it is not `disabled`. `is-enabled --quiet` exits 1 for all of them and
/// also when `systemctl` itself cannot be run, which is how a unit this engine
/// WROTE and systemd REFUSES came to be reported as an operator's choice
/// (#1132). The three are now three.
#[derive(Debug, PartialEq, Eq)]
enum UnitState {
    /// systemd loaded the file; this is its `UnitFileState` verbatim
    /// (`enabled`, `disabled`, `static`, `masked`, …).
    Loaded(String),
    /// systemd read the file and refused it, or has never seen it: the
    /// `LoadState` it reported. The unit will NOT start at the next boot.
    WillNotLoad(String),
    /// `systemctl` could not be run, exited non-zero, or did not report the
    /// properties asked for. The state is UNKNOWN — reporting it as `disabled`
    /// would be inventing an answer.
    CouldNotAsk,
}

impl UnitState {
    /// What goes in the brackets after the unit name.
    fn label(&self) -> String {
        match self {
            Self::Loaded(file_state) if file_state.is_empty() => {
                // systemd loaded it but has no install state to report: the
                // unit has no `[Install]` section, so `enable` has nothing to
                // link and the unit only ever runs when something pulls it in.
                "loaded, but has no [Install] section".to_string()
            }
            Self::Loaded(file_state) => file_state.clone(),
            Self::WillNotLoad(load_state) => {
                format!("will not load: {load_state} — systemctl status for why")
            }
            Self::CouldNotAsk => "could not ask systemd".to_string(),
        }
    }
}

/// Reads `systemctl show --property=LoadState --property=UnitFileState` into a
/// [`UnitState`]. Parsed as `KEY=value` lines and not positionally: `show`
/// prints the properties in its own order, and a build that reorders the flags
/// must not silently swap the two answers.
fn unit_state(shown: Option<&str>) -> UnitState {
    let Some(text) = shown else {
        return UnitState::CouldNotAsk;
    };
    let value = |key: &str| -> Option<String> {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(|v| v.trim().to_string())
    };
    // No LoadState at all: an answer was given, but not to this question.
    let Some(load) = value("LoadState") else {
        return UnitState::CouldNotAsk;
    };
    if load != "loaded" {
        return UnitState::WillNotLoad(load);
    }
    UnitState::Loaded(value("UnitFileState").unwrap_or_default())
}

/// Does this container's own policy say it should be running?
///
/// **This is the half that was missing, and it is the one a reboot needs.** The
/// generator only ever looked at containers with a live PID — a snapshot of
/// `ps`. But the supervisor is a plain `fork()`ed process, so a reboot kills it
/// and the container is left `Crashed` with no PID; and `stack apply` will not
/// revive it either (`container::apply` says «already exists, nothing to do»).
/// So a container declared `--restart always`, stopped by the very reboot the
/// units exist to survive, was never given one.
///
/// This is the role `podman-restart.service` plays there: at boot, start what
/// the policy says should be running. Here it is one unit per container instead
/// of one sweeping service, which keeps the systemd-native shape the rest of
/// this file already has.
///
/// `on-failure` is deliberately NOT included: it means «restart if it exits
/// badly», not «be up at boot», and a container that exited 0 has finished.
pub(crate) fn wants_to_be_up(policy: Option<&str>) -> bool {
    matches!(policy, Some("always") | Some("unless-stopped"))
}

/// Whether `system boot enable` has installed the unit for THIS container. The
/// warning at `container run` used to ask whether there was ANY boot unit, so
/// after the first `enable` every container created later was silently left
/// out of boot persistence (units are a snapshot taken when `enable` runs) and
/// lost at the next reboot (2026-12-02 production review, H5).
pub(crate) fn unit_installed_for(namespace: &str, name: &str) -> bool {
    boot_unit_dir()
        .join(format!(
            "{UNIT_PREFIX}{}.service",
            boot_stem(namespace, name)
        ))
        .exists()
}

/// The unit dir: the user's in rootless mode and the system one otherwise,
/// matching [`run`].
fn boot_unit_dir() -> std::path::PathBuf {
    if runtime::is_rootless() {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        std::path::PathBuf::from(home).join(".config/systemd/user")
    } else {
        std::path::PathBuf::from("/etc/systemd/system")
    }
}

/// The unit text for one container. **Pure, so it is testable** — the same
/// reason `etcd::build_etcd_unit` is pure. This generator had no test at all,
/// and it is the artefact that decides whether a host comes back up.
/// Maps a Delonix restart policy to a VALID systemd `Restart=` specifier.
///
/// Delonix policies (`unless-stopped`, `on-failure:3`) are NOT systemd
/// specifiers — systemd only knows `no|always|on-success|on-failure|on-abnormal|
/// on-abort|on-watchdog`. Writing the Delonix string verbatim made systemd log
/// «Failed to parse service restart specifier, ignoring» and drop the directive
/// entirely, so the unit's own supervisor (`ExecStart`) would NOT be restarted by
/// systemd if it died mid-run. Found live: a `--restart unless-stopped` container
/// recovered on a real reboot (the `ExecStart` runs), but its `Restart=` was
/// ignored, so a supervisor crash between reboots would not recover.
///
/// Every policy that wants the workload up → `on-failure`; anything else →
/// `no`. NOT `always`, for two measured reasons (2026-12-02 production review):
///
/// * systemd REFUSES `Restart=always` on a `Type=oneshot` unit ("Service has
///   Restart= set to either always or on-success, which isn't allowed for
///   Type=oneshot services. Refusing." — `systemd-analyze verify`, systemd 255).
///   Every VM unit is oneshot, so every VM with `always`/`unless-stopped` had a
///   boot unit that never loaded and never came back after a reboot.
/// * `always` also restarts a unit that ended CLEANLY. The container's restart
///   policy is already applied by its own supervisor; when an operator runs
///   `container stop`, the supervisor exits 0, and systemd restarting the unit
///   undid that stop (H2). systemd's job here is to START the workload at boot
///   and to bring the supervisor back if it fails — `on-failure`.
///
/// The `:max` of `on-failure:3` stays the Delonix supervisor's business.
fn systemd_restart(policy: &str) -> &'static str {
    match policy.split(':').next().unwrap_or(policy) {
        "always" | "unless-stopped" | "on-failure" => "on-failure",
        _ => "no",
    }
}

/// The unit stem for a workload, unique per `(namespace, name)`. The `default`
/// namespace keeps the bare name — so existing units and the single-tenant case
/// are byte-for-byte unchanged — while any other tenant is qualified with its
/// namespace. Without this, two tenants that both name a container `db` generated
/// the SAME `delonix-boot-db.service`: the second write silently clobbered the
/// first, and `ExecStart=… container start db` then resolved ambiguously and the
/// unit failed at boot — so BOTH tenants' `--restart always` containers were lost
/// across a reboot, exactly the multi-tenant guarantee the units exist to give.
fn boot_stem(namespace: &str, name: &str) -> String {
    if namespace == delonix_model::records::default_namespace() {
        name.to_string()
    } else {
        format!("{namespace}-{name}")
    }
}

/// The `start`/`stop` target for a unit's `ExecStart`/`ExecStop`: always
/// `<namespace>/<name>`, the form `container start|stop` (`util::find`) and
/// `vm start|stop` (`delonix_vm::split_ns`) resolve to EXACTLY one workload.
///
/// It used to be `-n <ns> <name>` for a non-default tenant — a flag neither
/// `container start` nor `vm start` has, so clap exited 2 and, with
/// `Restart=always`, the unit looped until the start limit: no namespaced
/// workload came back after a reboot (2026-12-02 production review, H1). The
/// tests only compared the unit's TEXT; `main.rs` now parses its argv. The
/// default namespace is qualified too: a bare name is refused as ambiguous as
/// soon as another tenant uses the same name.
fn start_target(namespace: &str, name: &str) -> String {
    format!("{namespace}/{name}")
}

pub(crate) fn container_unit(
    namespace: &str,
    name: &str,
    rp: &str,
    root: &str,
    exe: &str,
    wanted_by: &str,
    anchor: Option<&str>,
) -> String {
    let target = start_target(namespace, name);
    // Members of a POD are ordered behind the first one, and that is not
    // tidiness: they SHARE a network namespace, and whoever starts first is who
    // recreates it (`cmd_start` re-enters it if the holder still serves it, and
    // rebuilds it with the member's namespace if not). N units released in
    // parallel by systemd race to be that one. Ordering them behind a single
    // anchor makes the answer deterministic.
    //
    // `After=` alone, deliberately: `Requires=` would take the whole pod down
    // with the anchor, and a member that stops is not a reason to stop its peers
    // — the engine treats them as separate workloads everywhere else too.
    let ordering = anchor.map(|a| format!("After={a}\n")).unwrap_or_default();
    let sr = systemd_restart(rp);
    format!(
        "[Unit]\nDescription=Delonix container {name}\nAfter=network-online.target\nWants=network-online.target\n{ordering}\n\
         [Service]\nType=forking\nRestart={sr}\nTimeoutStopSec=15\nEnvironment=DELONIX_INTERNAL=1\nEnvironment=DELONIX_ROOT={root}\n\
         ExecStart={exe} container start {target}\nExecStop={exe} container stop {target}\n\n\
         [Install]\nWantedBy={wanted_by}\n",
    )
}

/// What a guest has to shut down when its host does, before its power is cut.
const VM_SHUTDOWN_SECS: u64 = 60;
/// And what `vm stop` needs on top of it to cut the power and clean up, before
/// systemd kills it half-way.
const VM_POWER_CUT_SECS: u64 = 30;

/// The unit text for one VM.
///
/// **A VM had NO automatic start path at all** — not a unit, and not
/// `virsh autostart` on the domain (only on the libvirt network). Worse, `vm
/// stop` UNDEFINES the domain, so a stopped VM is not even known to libvirt at
/// the moment of a reboot. The whole burden was on somebody remembering to run
/// `vm start` by hand.
///
/// `Type=oneshot` + `RemainAfterExit`, not `forking`: `vm start` returns once the
/// VMM is up (the guest boots on its own time) and there is no host process for
/// systemd to follow — the backend owns it. Claiming otherwise would have
/// systemd hunting for a main PID that is not there.
pub(crate) fn vm_unit(
    namespace: &str,
    name: &str,
    rp: &str,
    root: &str,
    exe: &str,
    wanted_by: &str,
) -> String {
    // `Type=oneshot` + `RemainAfterExit=yes`: a `Restart=` other than `no` is
    // meaningless for a oneshot that stays "active" — but map it to a valid
    // specifier anyway so systemd never logs a parse error and drops it.
    let sr = systemd_restart(rp);
    let target = start_target(namespace, name);
    let grace = VM_SHUTDOWN_SECS;
    let limit = grace + VM_POWER_CUT_SECS;
    format!(
        "[Unit]\nDescription=Delonix VM {name}\nAfter=network-online.target\nWants=network-online.target\n\n\
         [Service]\nType=oneshot\nRemainAfterExit=yes\nRestart={sr}\nTimeoutStopSec={limit}\nEnvironment=DELONIX_INTERNAL=1\nEnvironment=DELONIX_ROOT={root}\n\
         ExecStart={exe} vm start {target}\nExecStop={exe} vm stop --time {grace} {target}\n\n\
         [Install]\nWantedBy={wanted_by}\n",
    )
}

/// The unit each pod's members must start after: the pod's member zero — the
/// first entry of `spec.containers`, via [`super::pod::member_order`].
///
/// **The comment that used to sit here said «the FIRST container by name, which
/// is stable (`<pod>-c0`, `-c1`, …) and is the one that holds the shared
/// namespaces», and both halves were wrong.** `<pod>-c0` is only the fallback
/// name a member gets when the manifest names none; the moment members ARE named
/// — the normal case — the name orders alphabetically and `create_pod`'s order is
/// lost. Measured live against a pod of `web` (first) and `api` (second): the
/// generated `After=` pointed at `api`, ordering `web` — the member that actually
/// holds the pod's IPC/UTS — behind its peer.
///
/// [`super::pod::member_order`] is the same key `ls`, `exec` and `describe` use,
/// deliberately: «the pod's first member» has to mean ONE thing across the CLI,
/// and this was the last place still answering it differently. It also carries
/// the legacy fallback — a member with no index sorts last and the name decides,
/// which for those pods is the answer this function always gave.
fn pod_anchors(
    containers: &[delonix_compute::Container],
) -> std::collections::BTreeMap<String, String> {
    let mut first: std::collections::BTreeMap<String, (u32, String)> = Default::default();
    for c in containers {
        let Some(pod) = c.labels.get(super::pod::POD_LABEL) else {
            continue;
        };
        let key = super::pod::member_order(c);
        first
            .entry(pod.clone())
            .and_modify(|cur| {
                if key < *cur {
                    *cur = key.clone();
                }
            })
            .or_insert(key);
    }
    first.into_iter().map(|(p, (_, n))| (p, n)).collect()
}

/// A unit file `enable` wrote, and what the path held before it did.
struct Written {
    name: String,
    previous: Option<Vec<u8>>,
}

fn write_unit(
    unit_dir: &std::path::Path,
    name: &str,
    body: &str,
    written: &mut Vec<Written>,
) -> Result<()> {
    let path = unit_dir.join(name);
    let previous = std::fs::read(&path).ok();
    std::fs::write(&path, body)?;
    written.push(Written {
        name: name.to_string(),
        previous,
    });
    Ok(())
}

/// Puts the unit directory back the way this run found it: a unit it created
/// is removed (and disabled first, if this run had enabled it), a unit it
/// rewrote gets its old text back (its boot link, from the earlier run, is
/// left as it was). Best effort on purpose — it runs on a path that is already
/// failing, and the error that matters is the one that brought it here.
fn roll_back(
    unit_dir: &std::path::Path,
    written: &[Written],
    enabled: &[&String],
    sysctl: &dyn Fn(&[&str]) -> bool,
) {
    for w in written.iter().rev() {
        let path = unit_dir.join(&w.name);
        match &w.previous {
            Some(old) => {
                let _ = std::fs::write(&path, old);
            }
            None => {
                if enabled.contains(&&w.name) {
                    sysctl(&["disable", &w.name]);
                }
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    if !written.is_empty() {
        sysctl(&["daemon-reload"]);
    }
}

#[allow(clippy::too_many_arguments)]
fn enable(
    store: &Store,
    unit_dir: &std::path::Path,
    exe: &str,
    root: &str,
    wanted_by: &str,
    rootless: bool,
    user_mode: bool,
    restart: Option<String>,
    sysctl: &dyn Fn(&[&str]) -> bool,
) -> Result<()> {
    // The units this run does NOT regenerate are removed below, so it must see
    // every container and VM: a record it cannot read would read as "gone" and
    // its unit would be deleted (2026-12-02 production review, H6).
    super::prune::refuse_partial_view_in(store, std::path::Path::new(root))?;
    std::fs::create_dir_all(unit_dir)?;
    let all = store.list()?;
    let anchors = pod_anchors(&all);
    let mut installed: Vec<String> = Vec::new();
    // Every file this run writes, with what it held before: a run that fails
    // half-way puts the directory back the way it found it (e2e 2026-12-08,
    // finding 7 — a refused `systemctl enable` used to leave the new units on
    // disk, unlinked, for the next `daemon-reload` to pick up).
    let mut written: Vec<Written> = Vec::new();
    // One unit per container that SHOULD be up — not merely per container that
    // happens to be up right now.
    for c in &all {
        let alive = c.is_live();
        if !alive && !wants_to_be_up(c.restart_policy.as_deref()) {
            continue;
        }
        // **`--restart no` used to be unreachable**: the flag defaulted to
        // `always` and the ONLY branch that read the container's own policy was
        // `restart == "no"`, so asking for `Restart=no` silently produced
        // `Restart=always` — the one value the flag's name promises was the one
        // it could not express. `Option` separates «not given» from «given as
        // `no`», which is what the two cases actually are.
        let rp = match restart.as_deref() {
            Some(explicit) => explicit.to_string(),
            None => c.restart_policy.as_deref().unwrap_or("always").to_string(),
        };
        // A pod's own anchor never depends on itself. The first member lives in
        // the SAME namespace as `c` (a pod never crosses tenants), so the anchor's
        // unit name uses the same namespace-qualified `boot_stem`.
        let anchor = c
            .labels
            .get(super::pod::POD_LABEL)
            .and_then(|p| anchors.get(p))
            .filter(|first| **first != c.name)
            .map(|first| format!("{UNIT_PREFIX}{}.service", boot_stem(&c.namespace, first)));
        let unit = container_unit(
            &c.namespace,
            &c.name,
            &rp,
            root,
            exe,
            wanted_by,
            anchor.as_deref(),
        );
        let unit_name = format!("{UNIT_PREFIX}{}.service", boot_stem(&c.namespace, &c.name));
        if let Err(e) = write_unit(unit_dir, &unit_name, &unit, &mut written) {
            roll_back(unit_dir, &written, &[], sysctl);
            return Err(e);
        }
        installed.push(unit_name);
    }
    // VMs, by the SAME rule: running, or with a policy that says they should be.
    // Their own prefix (`delonix-boot-vm-`) because a container and a VM can
    // share a name — they live in different stores — and two units with the same
    // file would mean one silently overwriting the other.
    // Propagated, never `unwrap_or_default`: an error read as "no VMs" made the
    // convergence sweep below delete EVERY VM unit (H3).
    let vms = match delonix_vm::list(&std::path::PathBuf::from(root)) {
        Ok(v) => v,
        Err(e) => {
            roll_back(unit_dir, &written, &[], sysctl);
            return Err(e.into());
        }
    };
    for vm in vms {
        let alive = vm.status == delonix_model::records::Status::Running;
        if !alive && !wants_to_be_up(vm.restart_policy.as_deref()) {
            continue;
        }
        let rp = match restart.as_deref() {
            Some(explicit) => explicit.to_string(),
            None => vm.restart_policy.as_deref().unwrap_or("always").to_string(),
        };
        let unit_name = format!(
            "{UNIT_PREFIX}vm-{}.service",
            boot_stem(&vm.namespace, &vm.name)
        );
        let unit = vm_unit(&vm.namespace, &vm.name, &rp, root, exe, wanted_by);
        if let Err(e) = write_unit(unit_dir, &unit_name, &unit, &mut written) {
            roll_back(unit_dir, &written, &[], sysctl);
            return Err(e);
        }
        installed.push(unit_name);
    }
    // **Converge, don't just create.** A unit whose container was `rm`-ed keeps
    // its boot link, and with `Restart=always` baked in it fails in a loop at
    // every boot — for a container that no longer exists. `enable` is the only
    // command anyone runs twice, so it is where the stale ones have to go.
    // The sweep runs only once systemd has taken the new set: a run that fails
    // must not have removed the units that were working before it.
    let stale: Vec<String> = std::fs::read_dir(unit_dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    (claims_unit(&name, &e.path()) && !installed.contains(&name)).then_some(name)
                })
                .collect()
        })
        .unwrap_or_default();
    let prune = |stale: &[String]| -> Vec<String> {
        for name in stale {
            sysctl(&["disable", name]);
            let _ = std::fs::remove_file(unit_dir.join(name));
        }
        stale.to_vec()
    };
    if installed.is_empty() {
        let pruned = prune(&stale);
        if !pruned.is_empty() {
            sysctl(&["daemon-reload"]);
            println!("boot: removed {} stale unit(s).", pruned.len());
        }
        println!(
            "boot: no running containers — start them first, then `delonix system boot enable`."
        );
        return Ok(());
    }
    // Every step is checked: `enable` used to discard each result and print
    // "they will come up automatically" with exit 0 even when systemd refused —
    // an SSH session without a user bus, linger denied by policy — and nothing
    // came back after the reboot (2026-12-02 production review, H4).
    if !sysctl(&["daemon-reload"]) {
        roll_back(unit_dir, &written, &[], sysctl);
        return Err(Error::Runtime {
            context: "boot",
            message: "`systemctl daemon-reload` failed — systemd did not load the units, so \
                      they were taken back out (in rootless: is there a user bus in this \
                      session?)"
                .into(),
        });
    }
    // `enable` (no `--now`): create the boot link WITHOUT restarting what's already up.
    let (enabled, refused): (Vec<&String>, Vec<&String>) =
        installed.iter().partition(|u| sysctl(&["enable", u]));
    if !refused.is_empty() {
        roll_back(unit_dir, &written, &enabled, sysctl);
        return Err(Error::Runtime {
            context: "boot",
            message: format!(
                "`systemctl enable` failed for {} unit(s): {} — nothing was enabled, and the \
                 units this run wrote were taken back out",
                refused.len(),
                refused
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        });
    }
    let pruned = prune(&stale);
    if !pruned.is_empty() {
        sysctl(&["daemon-reload"]);
    }
    if rootless {
        // linger: user units start at boot without a login session. Without it
        // they only start when the user logs in — not "at boot".
        let user = std::env::var("USER").unwrap_or_default();
        let lingered = !user.is_empty()
            && std::process::Command::new("loginctl")
                .args(["enable-linger", &user])
                .status()
                .is_ok_and(|s| s.success());
        if !lingered {
            return Err(Error::Runtime {
                context: "boot",
                message: format!(
                    "the units are enabled, but `loginctl enable-linger {user}` failed: they \
                     will start when '{user}' logs in, not at boot. Ask an administrator to \
                     run it (it may need privilege), then re-run `delonix system boot enable`"
                ),
            });
        }
    }
    if !pruned.is_empty() {
        println!(
            "boot: removed {} stale unit(s) (their container is gone): {}",
            pruned.len(),
            pruned.join(", ")
        );
    }
    println!(
        "boot: enabled {} unit(s){}:",
        installed.len(),
        if rootless { " (user + linger)" } else { "" }
    );
    for u in &installed {
        println!("  {u}");
    }
    println!("→ they will come up automatically when the host boots.");
    let _ = user_mode;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1132, the whole bug in one assertion: a unit systemd REFUSES can still
    /// carry `UnitFileState=enabled` — the symlink is there, the file is not
    /// loadable. `is-enabled --quiet` exits 1 and the old code printed
    /// `[disabled]`; reading the file state alone would print `[enabled]`.
    /// Both are wrong, and they are wrong in opposite directions.
    #[test]
    fn a_unit_systemd_refuses_is_neither_enabled_nor_disabled() {
        let st = unit_state(Some("LoadState=error\nUnitFileState=enabled\n"));
        assert_eq!(st, UnitState::WillNotLoad("error".into()));
        let label = st.label();
        assert!(label.contains("will not load: error"), "{label}");
        assert!(!label.contains("enabled"), "{label}");
        assert!(!label.contains("disabled"), "{label}");
    }

    /// A unit this engine wrote and nobody ran `daemon-reload` for: systemd has
    /// never seen it. It will not start at the next boot, which is the one
    /// thing `status` exists to say.
    #[test]
    fn a_unit_systemd_has_never_seen_says_so() {
        let st = unit_state(Some("LoadState=not-found\nUnitFileState=\n"));
        assert_eq!(st, UnitState::WillNotLoad("not-found".into()));
        assert!(st.label().contains("not-found"), "{}", st.label());
    }

    /// The ordinary answers still read as before.
    #[test]
    fn a_loaded_unit_reports_the_state_systemd_gave_it() {
        for want in ["enabled", "disabled", "static", "masked"] {
            let st = unit_state(Some(&format!("LoadState=loaded\nUnitFileState={want}\n")));
            assert_eq!(st, UnitState::Loaded(want.into()));
            assert_eq!(st.label(), want);
        }
    }

    /// Loaded, but with nothing to enable: a unit without `[Install]`. Printing
    /// `[]` there would be a blank where an explanation belongs.
    #[test]
    fn a_loaded_unit_with_no_install_section_is_not_an_empty_state() {
        let st = unit_state(Some("LoadState=loaded\nUnitFileState=\n"));
        assert_eq!(st, UnitState::Loaded(String::new()));
        assert!(st.label().contains("[Install]"), "{}", st.label());
    }

    /// `systemctl` could not be run, or answered something else entirely. The
    /// state is UNKNOWN — and `disabled` would be an invention.
    #[test]
    fn an_answer_that_is_not_one_is_not_disabled() {
        assert_eq!(unit_state(None), UnitState::CouldNotAsk);
        assert_eq!(unit_state(Some("")), UnitState::CouldNotAsk);
        assert_eq!(
            unit_state(Some("UnitFileState=enabled\n")),
            UnitState::CouldNotAsk,
            "a file state without a load state answers the wrong question"
        );
        assert!(
            unit_state(None).label().contains("could not ask"),
            "{}",
            unit_state(None).label()
        );
    }

    /// Parsed by KEY, not by position: `systemctl show` prints the properties
    /// in its own order, and a reordered flag list must not swap the answers.
    #[test]
    fn the_two_properties_are_read_by_name_in_either_order() {
        assert_eq!(
            unit_state(Some("UnitFileState=disabled\nLoadState=loaded\n")),
            unit_state(Some("LoadState=loaded\nUnitFileState=disabled\n")),
        );
    }

    /// A container that should come back at boot, in a fresh store under `root`.
    fn store_with_one(root: &std::path::Path) -> Store {
        let st = Store::open(root.join("containers")).unwrap();
        let mut c = delonix_compute::Container::new(
            "c0ffee000001".into(),
            "web".into(),
            "img".into(),
            vec![],
            "64m".into(),
        );
        c.restart_policy = Some("always".into());
        st.save(&c).unwrap();
        st
    }

    /// H6 + H3: with a record `list` cannot read, `enable` refuses BEFORE the
    /// convergence sweep, so no existing unit is deleted.
    #[test]
    fn enable_refuses_and_keeps_units_while_a_record_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let units = tmp.path().join("units");
        std::fs::create_dir_all(&units).unwrap();
        let st = store_with_one(&root);
        std::fs::write(root.join("containers").join("broken.json"), b"{").unwrap();
        let kept = units.join(format!("{UNIT_PREFIX}db.service"));
        std::fs::write(&kept, "[Service]\nEnvironment=DELONIX_INTERNAL=1\n").unwrap();
        let r = enable(
            &st,
            &units,
            "/b",
            root.to_str().unwrap(),
            "default.target",
            false,
            false,
            None,
            &|_| true,
        );
        assert!(r.is_err(), "must refuse a partial view");
        assert!(kept.exists(), "a unit was deleted on a partial view");
    }

    /// H4: a refused `systemctl enable` is an error naming the unit, not
    /// "they will come up automatically".
    #[test]
    fn enable_fails_when_systemd_refuses_a_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let units = tmp.path().join("units");
        let st = store_with_one(&root);
        let r = enable(
            &st,
            &units,
            "/b",
            root.to_str().unwrap(),
            "default.target",
            false,
            false,
            None,
            &|args| args.first() != Some(&"enable"),
        );
        let e = r.expect_err("a refused enable must fail").to_string();
        assert!(e.contains(&format!("{UNIT_PREFIX}web.service")), "{e}");
    }

    /// Finding 7 (e2e 2026-12-08): a refused `enable` or `daemon-reload` puts
    /// the unit directory back as it was — the unit it created is gone, the
    /// unit it rewrote has its old text, and the stale unit from an earlier
    /// run (whose container is gone) is still there, because the sweep only
    /// runs once systemd took the new set.
    #[test]
    fn a_failed_enable_leaves_the_unit_dir_as_it_found_it() {
        for failing in ["enable", "daemon-reload"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("root");
            let units = tmp.path().join("units");
            std::fs::create_dir_all(&units).unwrap();
            let st = store_with_one(&root);
            let stale = units.join(format!("{UNIT_PREFIX}gone.service"));
            std::fs::write(&stale, format!("[Service]\nEnvironment={OWN_MARKER}\n")).unwrap();
            let calls = std::cell::RefCell::new(Vec::<String>::new());
            let r = enable(
                &st,
                &units,
                "/b",
                root.to_str().unwrap(),
                "default.target",
                false,
                false,
                None,
                &|args| {
                    calls.borrow_mut().push(args.join(" "));
                    args.first() != Some(&failing)
                },
            );
            assert!(r.is_err(), "{failing}: a refused step must fail");
            let web = units.join(format!("{UNIT_PREFIX}web.service"));
            assert!(!web.exists(), "{failing}: the unit it wrote stayed behind");
            assert!(
                stale.exists(),
                "{failing}: the earlier run's unit was swept anyway"
            );
            let calls = calls.into_inner();
            assert!(
                !calls.contains(&format!("disable {UNIT_PREFIX}web.service")),
                "{failing}: a unit this run never enabled was disabled: {calls:?}"
            );
            assert!(
                !calls.contains(&format!("disable {UNIT_PREFIX}gone.service")),
                "{failing}: the stale unit was disabled on a failed run: {calls:?}"
            );
        }
    }

    /// A partial refusal: the unit systemd DID enable is disabled on the way
    /// out, so no boot link is left pointing at a file that is gone.
    #[test]
    fn a_partly_refused_enable_disables_what_it_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let units = tmp.path().join("units");
        let st = store_with_one(&root);
        let mut db = delonix_compute::Container::new(
            "c0ffee000002".into(),
            "db".into(),
            "img".into(),
            vec![],
            "64m".into(),
        );
        db.restart_policy = Some("always".into());
        st.save(&db).unwrap();
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let refused = format!("enable {UNIT_PREFIX}db.service");
        let r = enable(
            &st,
            &units,
            "/b",
            root.to_str().unwrap(),
            "default.target",
            false,
            false,
            None,
            &|args| {
                let c = args.join(" ");
                let ok = c != refused;
                calls.borrow_mut().push(c);
                ok
            },
        );
        assert!(r.is_err());
        for n in ["web", "db"] {
            assert!(
                !units.join(format!("{UNIT_PREFIX}{n}.service")).exists(),
                "{n} stayed"
            );
        }
        let calls = calls.into_inner();
        assert!(
            calls.contains(&format!("disable {UNIT_PREFIX}web.service")),
            "{calls:?}"
        );
        assert!(
            !calls.contains(&format!("disable {UNIT_PREFIX}db.service")),
            "{calls:?}"
        );
    }

    /// A unit that was already there (a second `enable`) gets its old text
    /// back, and is NOT disabled — its boot link is the earlier run's.
    #[test]
    fn a_failed_enable_restores_a_unit_it_rewrote() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let units = tmp.path().join("units");
        std::fs::create_dir_all(&units).unwrap();
        let st = store_with_one(&root);
        let web = units.join(format!("{UNIT_PREFIX}web.service"));
        std::fs::write(&web, "earlier run\n").unwrap();
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let r = enable(
            &st,
            &units,
            "/b",
            root.to_str().unwrap(),
            "default.target",
            false,
            false,
            None,
            &|args| {
                calls.borrow_mut().push(args.join(" "));
                args.first() != Some(&"enable")
            },
        );
        assert!(r.is_err());
        assert_eq!(std::fs::read_to_string(&web).unwrap(), "earlier run\n");
        assert!(
            !calls
                .into_inner()
                .contains(&format!("disable {UNIT_PREFIX}web.service")),
            "a unit enabled by an earlier run was disabled"
        );
    }

    /// The success path still sweeps the stale unit, after `enable`.
    #[test]
    fn a_successful_enable_still_sweeps_stale_units() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let units = tmp.path().join("units");
        std::fs::create_dir_all(&units).unwrap();
        let st = store_with_one(&root);
        let stale = units.join(format!("{UNIT_PREFIX}gone.service"));
        std::fs::write(&stale, format!("[Service]\nEnvironment={OWN_MARKER}\n")).unwrap();
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        enable(
            &st,
            &units,
            "/b",
            root.to_str().unwrap(),
            "default.target",
            false,
            false,
            None,
            &|args| {
                calls.borrow_mut().push(args.join(" "));
                true
            },
        )
        .unwrap();
        assert!(units.join(format!("{UNIT_PREFIX}web.service")).exists());
        assert!(
            !stale.exists(),
            "the stale unit survived a successful enable"
        );
        let calls = calls.into_inner();
        let enabled = calls
            .iter()
            .position(|c| *c == format!("enable {UNIT_PREFIX}web.service"))
            .expect("enable was called");
        let swept = calls
            .iter()
            .position(|c| *c == format!("disable {UNIT_PREFIX}gone.service"))
            .expect("the stale unit was disabled");
        assert!(
            swept > enabled,
            "the sweep ran before systemd took the new set: {calls:?}"
        );
    }

    /// The generated units are judged by systemd itself, not by their text:
    /// a VM unit with `Restart=always` on `Type=oneshot` is REFUSED, and that
    /// text-only tests never saw (2026-12-02 production review). Skips where
    /// `systemd-analyze` is absent.
    #[test]
    fn systemd_loads_every_generated_unit() {
        if std::process::Command::new("systemd-analyze")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // `ExecStart=` must name an existing absolute binary for `verify`.
        let exe = "/bin/true";
        for policy in ["always", "unless-stopped", "on-failure:3", "no"] {
            let units = [
                (
                    format!("dlxtest-c-{}.service", policy.replace(':', "")),
                    container_unit("teamA", "db", policy, "/r", exe, "default.target", None),
                ),
                (
                    format!("dlxtest-vm-{}.service", policy.replace(':', "")),
                    vm_unit("teamA", "db", policy, "/r", exe, "default.target"),
                ),
            ];
            for (name, text) in units {
                let path = dir.path().join(&name);
                std::fs::write(&path, text).unwrap();
                let out = std::process::Command::new("systemd-analyze")
                    .args(["--user", "verify"])
                    .arg(&path)
                    .output()
                    .unwrap();
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(
                    !err.contains("Refusing") && !err.contains("bad unit file setting"),
                    "systemd refused {name} (policy {policy}):\n{err}"
                );
            }
        }
    }

    #[test]
    fn systemd_restart_maps_delonix_policies_to_valid_specifiers() {
        // The bug: Delonix policies written verbatim were invalid systemd
        // specifiers and got dropped. Every output here must be a value systemd
        // actually accepts (no|always|on-failure|...).
        assert_eq!(systemd_restart("always"), "on-failure");
        assert_eq!(systemd_restart("unless-stopped"), "on-failure");
        assert_eq!(systemd_restart("on-failure"), "on-failure");
        assert_eq!(systemd_restart("on-failure:3"), "on-failure"); // was the bug (`:3`)
        assert_eq!(systemd_restart("no"), "no");
        assert_eq!(systemd_restart("garbage"), "no"); // safe default
                                                      // The generated unit must never carry the Delonix-only strings.
        let u = container_unit(
            "default",
            "c",
            "unless-stopped",
            "/r",
            "/b",
            "multi-user.target",
            None,
        );
        assert!(u.contains("Restart=on-failure"), "{u}");
        assert!(!u.contains("Restart=unless-stopped"), "{u}");
    }

    /// **The sweep used to delete `delonix-cri.service`.**
    ///
    /// As root `unit_dir` is `/etc/systemd/system`, which is exactly where
    /// `cluster apply` installs the CRI and where the golden VM image enables it.
    /// The `delonix-` prefix matched it, so a `net boot disable` on a Kubernetes
    /// node disabled and DELETED the endpoint the kubelet uses — and `status`
    /// listed it as if this command had generated it.
    #[test]
    fn the_sweep_never_catches_the_cri_unit() {
        assert!(!is_boot_unit("delonix-cri.service"));
        // Written by `serve node-api --install-units` into the same directory.
        assert!(!is_boot_unit("delonix-node-api.service"));
        // What IS ours is still recognised...
        assert!(is_boot_unit("delonix-boot-web.service"));
        // The legacy shape is no longer recognised BY NAME: it moved to
        // `claims_unit`, which reads the file, because by name it cannot be
        // told apart from any other `delonix-*.service` in the shared unit
        // directory (see `disable_only_claims_the_units_enable_itself_wrote`).
        assert!(!is_boot_unit("delonix-web.service"));
        // And nothing that is not a unit.
        assert!(!is_boot_unit("delonix-boot-web.timer"));
        assert!(!is_boot_unit("something-else.service"));
    }

    /// `--restart no` was unreachable: the default was `always` and the ONLY
    /// branch that read the container's own policy was `restart == "no"`, so
    /// asking for `Restart=no` produced `Restart=always`. The value the flag's
    /// name promises was the one it could not express.
    #[test]
    fn the_requested_policy_is_the_one_in_the_unit() {
        let u = container_unit(
            "default",
            "web",
            "no",
            "/r",
            "/usr/bin/delonix",
            "default.target",
            None,
        );
        assert!(u.contains("Restart=no\n"), "{u}");
        assert!(!u.contains("Restart=always"));
    }

    /// REGRESSION (multi-tenant boot persistence): two tenants that both name a
    /// container `db` must get DISTINCT unit files and each `ExecStart` must
    /// resolve its own container by namespace. Before, both collapsed onto
    /// `delonix-boot-db.service` with an ambiguous `container start db`, so
    /// neither `--restart always` container came back after a reboot.
    #[test]
    fn boot_units_do_not_collide_across_namespaces() {
        // The default namespace keeps its bare unit NAME (back-compat), but its
        // start target is qualified like any other.
        assert_eq!(boot_stem("default", "db"), "db");
        assert_eq!(start_target("default", "db"), "default/db");
        // Other tenants are namespace-qualified in both stem and target.
        assert_eq!(boot_stem("teamA", "db"), "teamA-db");
        assert_ne!(boot_stem("teamA", "db"), boot_stem("teamB", "db"));
        assert_eq!(start_target("teamA", "db"), "teamA/db");

        let a = container_unit("teamA", "db", "always", "/r", "/b", "default.target", None);
        let b = container_unit("teamB", "db", "always", "/r", "/b", "default.target", None);
        assert!(a.contains("ExecStart=/b container start teamA/db\n"), "{a}");
        assert!(b.contains("ExecStart=/b container start teamB/db\n"), "{b}");
        let v = vm_unit("teamA", "db", "always", "/r", "/b", "default.target");
        assert!(v.contains("ExecStart=/b vm start teamA/db\n"), "{v}");
    }

    /// **The gap a reboot exposes.** The supervisor is a `fork()` and dies with
    /// the machine; the container is left `Crashed` with no PID; and `stack
    /// apply` does not revive it («already exists, nothing to do»). Looking only
    /// at who has a live PID is a snapshot of `ps` — and it leaves out exactly
    /// the container that declared `--restart always` and that the reboot stopped.
    ///
    /// This is the role `podman-restart.service` plays on the other side: at
    /// boot, bring up what the policy says should be running.
    #[test]
    fn the_containers_policy_decides_whether_it_comes_back() {
        assert!(wants_to_be_up(Some("always")));
        assert!(wants_to_be_up(Some("unless-stopped")));
        // `on-failure` means «restart if it exits badly», not «be up at boot» —
        // a container that exited 0 has finished its work.
        assert!(!wants_to_be_up(Some("on-failure")));
        assert!(!wants_to_be_up(Some("on-failure:3")));
        assert!(!wants_to_be_up(Some("no")));
        assert!(!wants_to_be_up(None));
    }

    /// **A VM had NO automatic start path at all** — not a unit, and not `virsh
    /// autostart` on the domain (only on the libvirt network). And `vm stop`
    /// UNDEFINES it, so a stopped VM is not even known to libvirt at the moment
    /// of a reboot: everything hinged on somebody remembering to run `vm start`.
    #[test]
    fn a_vm_gets_a_unit_and_does_not_collide_with_a_container_of_the_same_name() {
        let u = vm_unit("default", "db", "always", "/r", "/b", "default.target");
        assert!(u.contains("ExecStart=/b vm start default/db\n"), "{u}");
        assert!(
            u.contains("ExecStop=/b vm stop --time 60 default/db\n"),
            "{u}"
        );
        // Longer than the guest's own time, or systemd kills the stop half-way.
        assert!(u.contains("TimeoutStopSec=90\n"), "{u}");
        // `oneshot` + RemainAfterExit and NOT `forking`: `vm start` returns once
        // the VMM is up and there is no host process for systemd to follow — the
        // backend owns it. Saying `forking` would have systemd hunting for a main
        // PID that does not exist.
        assert!(u.contains("Type=oneshot"), "{u}");
        assert!(u.contains("RemainAfterExit=yes"), "{u}");
        assert!(!u.contains("Type=forking"), "{u}");
        // A container and a VM can share the SAME name (different stores), so the
        // files have to be distinct — otherwise one silently overwrites the
        // other.
        assert_ne!(
            format!("{UNIT_PREFIX}vm-db.service"),
            format!("{UNIT_PREFIX}db.service")
        );
        assert!(is_boot_unit(&format!("{UNIT_PREFIX}vm-db.service")));
    }

    /// `system boot disable` REMOVES every file it calls a boot unit, so saying
    /// yes to a unit this command did not write is a `remove_file` on somebody
    /// else's service.
    ///
    /// It did, and by a blocklist: the rule was `starts_with(UNIT_PREFIX) ||
    /// starts_with("delonix-")`, with `delonix-cri.service` and
    /// `delonix-node-api.service` enumerated as exceptions. Measured on this
    /// host 2026-10-18, `~/.config/systemd/user/` held
    /// `delonix-issues-sync.service` — a unit of the maintainer's own tooling,
    /// nothing to do with bringing containers back after a reboot — and
    /// `is_boot_unit` said yes to it. A `system boot disable` would have
    /// deleted it, and this is the one leaf of the nineteen with ZERO checks.
    ///
    /// A blocklist cannot keep up: the comment above it records two names
    /// already added after the fact. What this command owns is what it names,
    /// and it names `delonix-boot-` (see `enable`). Anything else is left on
    /// disk — a leftover is recoverable, a deleted unit is not.
    #[test]
    fn disable_only_claims_the_units_enable_itself_wrote() {
        let dir = std::env::temp_dir().join(format!("dlx-boot-claims-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            p
        };

        // Ours, by the current prefix — claimed whatever the content.
        let own = write(&format!("{UNIT_PREFIX}db.service"), "[Service]\n");
        assert!(claims_unit(&format!("{UNIT_PREFIX}db.service"), &own));

        // Ours, in the LEGACY shape: claimed because the file carries the
        // engine's marker, which is what `container_unit`/`vm_unit` write.
        let legacy = write(
            "delonix-web.service",
            "[Service]\nEnvironment=DELONIX_INTERNAL=1\nExecStart=/x container start web\n",
        );
        assert!(
            claims_unit("delonix-web.service", &legacy),
            "a pre-prefix unit this engine wrote still has to be cleanable"
        );

        // Somebody else's, same `delonix-` name shape, no marker. Claiming any
        // of these means `std::fs::remove_file` on a service we did not write.
        for foreign in [
            "delonix-issues-sync.service", // measured on a maintainer's host
            "delonix-gc.service",
            "delonix-regulate.service", // `system regulate --install-timer`
        ] {
            let p = write(foreign, "[Service]\nExecStart=/usr/bin/true\n");
            assert!(
                !claims_unit(foreign, &p),
                "{foreign} was not written by this command, and `disable` DELETES what it claims"
            );
        }

        // The two load-bearing ones stay excluded even if a marker shows up.
        for pinned in ["delonix-cri.service", "delonix-node-api.service"] {
            let p = write(pinned, "[Service]\nEnvironment=DELONIX_INTERNAL=1\n");
            assert!(!claims_unit(pinned, &p), "{pinned} is load-bearing");
        }

        // A file we cannot read is not claimed: a leftover beats a deletion.
        assert!(!claims_unit(
            "delonix-gone.service",
            &dir.join("delonix-gone.service")
        ));

        // Timers were never claimed, and stay unclaimed.
        assert!(!claims_unit("delonix-issues-sync.timer", &dir.join("x")));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// **A pod's members SHARE the netns**, and whoever starts first is the one
    /// that recreates it. N units released in parallel by systemd race to be
    /// that one — a race none of them knows it is in.
    ///
    /// This is the LEGACY half: members with no [`super::super::pod::POD_INDEX_LABEL`],
    /// i.e. a pod created by a binary from before the label existed. There the
    /// only order available is the name, and it is still used. `Requires=` would
    /// be wrong either way: it would take the whole pod down with the anchor, and
    /// a member that stops is not a reason to stop its peers.
    #[test]
    fn pod_members_start_behind_the_first_one() {
        let c = |name: &str, pod: Option<&str>| {
            let mut c = delonix_compute::Container::new(
                name.into(),
                name.into(),
                "alpine".into(),
                vec!["sleep".into()],
                "64M".into(),
            );
            if let Some(p) = pod {
                c.labels
                    .insert(super::super::pod::POD_LABEL.into(), p.into());
            }
            c
        };
        let all = vec![
            c("pa-c1", Some("pa")),
            c("pa-c0", Some("pa")),
            c("loose", None),
        ];
        let a = pod_anchors(&all);
        // With no index to read, the name is what is left — and it is still
        // right for these, whose names ARE the creation order (`c0`, `c1`, …).
        assert_eq!(a.get("pa").unwrap(), "pa-c0");
        // A container with no pod does not enter.
        assert!(!a.contains_key("loose"));

        // The next member's unit waits for the anchor...
        let u = container_unit(
            "default",
            "pa-c1",
            "always",
            "/r",
            "/b",
            "default.target",
            Some("delonix-boot-pa-c0.service"),
        );
        assert!(u.contains("After=delonix-boot-pa-c0.service\n"), "{u}");
        // ...and never declares `Requires`, which would take the whole pod down.
        assert!(!u.contains("Requires="), "{u}");
        // The anchor itself does not depend on itself.
        let anchor_unit = container_unit(
            "default",
            "pa-c0",
            "always",
            "/r",
            "/b",
            "default.target",
            None,
        );
        assert!(
            !anchor_unit.contains("After=delonix-boot-"),
            "{anchor_unit}"
        );
        // And a container outside a pod still has no ordering at all.
        assert!(!anchor_unit.contains("delonix-boot-"), "{anchor_unit}");
    }

    /// **The anchor used to be the smallest NAME, and the holder is the first
    /// entry of `spec.containers`** — two different members the moment a
    /// manifest names them. Measured live against a pod of `web` (first) and
    /// `api` (second): `system boot enable` wrote `After=delonix-boot-demo-api`
    /// into `demo-web`'s unit, ordering the member that holds the pod's IPC/UTS
    /// behind its peer.
    ///
    /// The pair below is exactly that one, and it is the pair the legacy test
    /// above cannot distinguish: it is reverse-alphabetical, so name order and
    /// manifest order disagree, and only reading
    /// [`super::super::pod::POD_INDEX_LABEL`] gets it right.
    #[test]
    fn the_anchor_is_manifest_member_zero_not_the_smallest_name() {
        let member = |name: &str, pod: &str, idx: usize| {
            let mut c = delonix_compute::Container::new(
                name.into(),
                name.into(),
                "alpine".into(),
                vec!["sleep".into()],
                "64M".into(),
            );
            c.labels
                .insert(super::super::pod::POD_LABEL.into(), pod.into());
            c.labels
                .insert(super::super::pod::POD_INDEX_LABEL.into(), idx.to_string());
            c
        };
        // `web` is member zero and holds the shared IPC/UTS; `api` sorts first.
        let all = vec![member("demo-api", "demo", 1), member("demo-web", "demo", 0)];
        assert_eq!(pod_anchors(&all).get("demo").unwrap(), "demo-web");

        // A pod half-migrated — one member stamped by this binary, one written by
        // an older one — still puts the stamped member zero in front, because an
        // absent index sorts last rather than being guessed at.
        let mut legacy = member("demo-api", "demo", 1);
        legacy.labels.remove(super::super::pod::POD_INDEX_LABEL);
        assert_eq!(
            pod_anchors(&[legacy, member("demo-web", "demo", 0)])
                .get("demo")
                .unwrap(),
            "demo-web"
        );
    }

    /// The unit has to name the container on BOTH sides and carry the state root
    /// — without `DELONIX_ROOT`, the unit starts against a different store from
    /// the one where the container exists, and fails with «no such container».
    #[test]
    fn the_generated_unit_has_what_boot_needs() {
        let u = container_unit(
            "default",
            "web",
            "always",
            "/var/lib/delonix",
            "/usr/bin/delonix",
            "default.target",
            None,
        );
        assert!(
            u.contains("ExecStart=/usr/bin/delonix container start default/web\n"),
            "{u}"
        );
        assert!(
            u.contains("ExecStop=/usr/bin/delonix container stop default/web\n"),
            "{u}"
        );
        assert!(
            u.contains("Environment=DELONIX_ROOT=/var/lib/delonix\n"),
            "{u}"
        );
        assert!(u.contains("WantedBy=default.target\n"), "{u}");
        // The host network has to be up first: `container start` brings up the
        // engine's infra, but slirp needs a route to the outside.
        assert!(u.contains("After=network-online.target"), "{u}");
    }
}
