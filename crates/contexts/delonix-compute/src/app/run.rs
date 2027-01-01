//! Building the container record from the run specification.
//!
//! The `container run` use case resolves what needs a store, a file or the host
//! (the free name, the image's config, the `--env-file` contents, the `--user`
//! ids against the rootfs, the volumes, the defaults of this node) into a
//! [`ResolvedRun`], and [`build_record`] turns the specification plus that into a
//! [`Container`]. Pure: no store, no filesystem, no host — every rule that decides
//! what the record says is testable without one.
//!
//! What still happens around it, in the interface, is I/O: the seccomp profile
//! file, the AppArmor profile on the host, the secret store, the log path, and
//! everything after the record exists (network attach, spawn).

use crate::pod::parse_add_host;
use crate::ports::{DeviceResolver, RunHost, WorkloadImages, WorkloadVolumes};
use crate::run_opts::ELASTIC_CPUS;
use crate::{Container, KubeCgroupParent, Mount};
use crate::{Notice, RunOpts};
use delonix_model::{Error, Result};

/// What the use case resolved before building the record.
#[derive(Debug, Clone, Default)]
pub struct ResolvedRun {
    /// The container id (the re-exec's second pass reuses the first pass's id).
    pub id: String,
    /// The final name: `--name`, or the default derived from the id, already
    /// validated and unique in the namespace.
    pub name: String,
    /// The isolation namespace, `default` when none was given.
    pub namespace: String,
    /// The image's command composed with the user's: its ENTRYPOINT plus the
    /// user's command, or its CMD when the user gave none.
    pub image_command: Vec<String>,
    /// The image's environment, in its order.
    pub image_env: Vec<String>,
    /// The image's `STOPSIGNAL`, for a run that asks for none.
    pub image_stop_signal: Option<String>,
    /// The image's working directory (`""` = none).
    pub image_workdir: String,
    /// The contents of each `--env-file`, in the order given.
    pub env_files: Vec<String>,
    /// The contents of each `--label-file`, in the order given — parsed into
    /// labels the same way `env_files` is parsed into environment entries.
    pub label_files: Vec<String>,
    /// Environment injected by CDI device edits.
    pub cdi_env: Vec<String>,
    /// The final device list (`--device`, `--gpus`, CDI resolved).
    pub devices: Vec<String>,
    /// The resolved `-v` mounts, CDI mounts included.
    pub mounts: Vec<Mount>,
    /// `--user` resolved against the image: uid and optional gid.
    pub run_user: Option<(u32, Option<u32>)>,
    /// `true` when the image declared a non-root `USER` that this host
    /// could not honour (no subordinate uid/gid range) and the container
    /// fell back to root instead — see [`Container::user_fallback_to_root`]
    /// for why this is persisted and not just the transient [`Notice`]
    /// below.
    pub user_fallback_to_root: bool,
    /// This node's memory ceiling for a container started without `-m`.
    pub default_memory: String,
    /// This node's CPU ceiling for a container started without `--cpus`.
    pub default_cpus: String,
    /// This node's ceiling for a container started with `--cpus elastic`.
    pub elastic_cpus: String,
    /// The masked paths applied when none are given and the container is not privileged.
    pub default_masked_paths: Vec<String>,
    /// The read-only paths applied when none are given and the container is not privileged.
    pub default_readonly_paths: Vec<String>,
    /// Whether the engine runs without privileges.
    pub rootless: bool,
    /// `unconfined`, `detect`, or none (the engine's default filter).
    pub seccomp: Option<String>,
    /// The JSON of a `--security-opt seccomp=<file>` profile.
    pub seccomp_profile: Option<String>,
    /// The AppArmor profile recorded on the container (`unconfined` is not recorded).
    pub apparmor: Option<String>,
    pub no_new_privs: Option<bool>,
    /// The container's log file, if it has one.
    pub log_path: Option<String>,
}

/// What [`resolve_run`] hands back: the inputs of [`build_record`], and what the
/// spawn needs that the record does not carry.
#[derive(Debug)]
pub struct Resolved {
    pub record: ResolvedRun,
    /// The prepared root filesystem.
    pub rootfs: String,
    /// The final mounts (volumes and device mounts), also inside `record`.
    pub mounts: Vec<Mount>,
    /// Warnings for the operator, in the order they arose.
    pub notices: Vec<Notice>,
    /// The AppArmor profile the spawn applies, `unconfined` included.
    pub apparmor_profile: Option<String>,
}

/// Resolves, through the read ports, everything [`build_record`] needs.
///
/// The caller has already chosen the id (a re-exec's second pass reuses the
/// first's), the name and the namespace. The order is the one `container run`
/// has always had: volumes, devices, image, rootfs, `--env-file`, `--user`.
#[allow(clippy::too_many_arguments)]
pub fn resolve_run<I, S, D, H>(
    o: &RunOpts,
    id: String,
    name: String,
    namespace: String,
    second_pass: bool,
    images: &I,
    storage: &S,
    devices: &D,
    host: &H,
) -> Result<Resolved>
where
    I: WorkloadImages,
    S: WorkloadVolumes,
    D: DeviceResolver,
    H: RunHost,
{
    // Before any port is called: a refused pair must not pull or prepare anything.
    crate::launch::check_auto_remove(o.rm, &o.restart)?;
    let mut mounts = storage.resolve_mounts(&o.volumes, &namespace)?;
    let edits = devices.resolve(o.gpus.as_deref(), &o.devices)?;
    mounts.extend(edits.mounts);
    let image = images.resolve(&o.image)?;
    let config = images.config(&image);
    let rootfs = images.prepare_rootfs(&image, &id, second_pass, o.rm)?;

    let mut env_files = Vec::with_capacity(o.env_file.len());
    for f in &o.env_file {
        env_files.push(
            host.read_file(f)
                .map_err(|e| Error::Invalid(format!("--env-file {f}: {e}")))?,
        );
    }
    let mut label_files = Vec::with_capacity(o.label_file.len());
    for f in &o.label_file {
        label_files.push(
            host.read_file(f)
                .map_err(|e| Error::Invalid(format!("--label-file {f}: {e}")))?,
        );
    }
    // The user: `--user` when given, otherwise the one the IMAGE declares
    // (ADR-0062 D1). `--user 0` is the explicit way to stay root in the container.
    //
    // One case cannot honour the image: a rootless host with no subordinate id
    // range can map a single uid, so a second user does not exist. There the run
    // continues as uid 0 and says why, rather than refusing every image that
    // declares a user. An explicit `--user` on such a host is not softened: the
    // caller asked, and the spawn reports what is missing.
    let image_user = image_user_is_non_root(&config.user).then_some(config.user.as_str());
    let mut notices = edits.notices;
    // Set only by the fallback arm below, and persisted on the `Container`
    // (`user_fallback_to_root`) — see that field's doc comment for why a
    // `Notice` alone (printed once, nowhere a CRI consumer can read it
    // after the fact) was not enough.
    let mut user_fallback_to_root = false;
    let run_user = match (&o.user, image_user) {
        (Some(u), _) => Some(images.resolve_user(&rootfs, u)?),
        (None, Some(u)) if host.can_map_id_range() => Some(images.resolve_user(&rootfs, u)?),
        (None, Some(u)) => {
            user_fallback_to_root = true;
            // Only on the first pass: the re-exec into a custom network resolves again.
            if !second_pass {
                notices.push(Notice::new(
                    "delonix: warning — image '{image}' declares USER {user}, which cannot be applied on this host: it has no subordinate uid/gid range for this account (/etc/subuid, /etc/subgid, newuidmap), so a second user cannot exist. The process runs as root (uid 0) inside the container.",
                    &[("image", &o.image), ("user", u)],
                ));
            }
            None
        }
        (None, None) => None,
    };
    // Rootless with the DEFAULT `--net host` runs the workload in the host's
    // network namespace, where binding a port below 1024 needs privilege the
    // mapped user does not have — the only symptom used to be the workload's own
    // cryptic bind error (httpd's AH00072), after the start (issue #1011). Warn
    // up front, with the remedies, when the image says it will bind one. A `-p`
    // or a named `--net` gives the container its own namespace (where the
    // userns makes low binds legal), and a `--pod` member joins the pod's — so
    // only the bare default run is at risk. First pass only, like the USER
    // notice above: the custom-net re-exec resolves again.
    if !second_pass
        && host.rootless()
        && (o.net.is_empty() || o.net == "host")
        && o.ports.is_empty()
        && o.pod.is_none()
    {
        if let Some(port) = lowest_privileged_exposed_port(&config.exposed_ports) {
            notices.push(Notice::new(
                "delonix: warning — image '{image}' exposes port {port}, which rootless with the default `--net host` cannot bind: the container shares the host's network namespace, where ports below 1024 need privilege — publish it (`-p {alt}:{port}`) or give it its own network (`--net <network>`)",
                &[
                    ("image", &o.image),
                    ("port", &port.to_string()),
                    // 80 → 8080, 443 → 8443; the same offset the host-side
                    // preflight suggests, always inside u16.
                    ("alt", &(port as u32 + 8000).to_string()),
                ],
            ));
        }
    }
    let security = parse_security_opts(&o.security_opt)?;
    let mut seccomp = security
        .seccomp_unconfined
        .then(|| "unconfined".to_string());
    let mut seccomp_profile = None;
    for path in &security.seccomp_profiles {
        let (json, unknown) = host
            .load_seccomp_profile(path)
            .map_err(|e| Error::Invalid(format!("--security-opt seccomp={path}: {e}")))?;
        for u in &unknown {
            notices.push(Notice::new(
                "delonix: warning — seccomp profile names '{u}', which this architecture does not have",
                &[("u", u)],
            ));
        }
        seccomp_profile = Some(json);
    }
    if o.detect && seccomp.is_none() {
        seccomp = Some("detect".to_string());
    }
    // `--security-opt apparmor=` wins over `--apparmor`, as the last word given.
    let apparmor_profile = security.apparmor.clone().or_else(|| o.apparmor.clone());
    if let Some(p) = &apparmor_profile {
        host.ensure_apparmor(p)?;
    }
    // Only the NAMES are recorded; the values are resolved at spawn time. A name
    // that does not exist must fail now, not start a container without it.
    for name in &o.secret {
        host.check_secret(name)?;
    }
    for name in &o.config {
        host.check_config(name)?;
    }
    // The default log path for EVERY start, not just `-d` (Docker/Podman
    // parity): a foreground run used to get `None` here, the spawn then opened
    // no pipe and no file was ever written — while `container logs` happily
    // computed the default path and reported ENOENT on it. The reader assumed
    // a default the writer only honoured when detached.
    let log_path = Some(
        o.log_file
            .clone()
            .unwrap_or_else(|| host.default_log_path(&id)),
    );

    let image_command = compose_command(&config.entrypoint, &config.cmd, &o.command);
    Ok(Resolved {
        record: ResolvedRun {
            id,
            name,
            namespace,
            image_command,
            image_env: config.env,
            image_stop_signal: config.stop_signal,
            image_workdir: config.working_dir,
            env_files,
            label_files,
            cdi_env: edits.env,
            devices: edits.devices,
            mounts: mounts.clone(),
            run_user,
            user_fallback_to_root,
            default_memory: host.default_memory(),
            default_cpus: host.default_cpus(),
            elastic_cpus: host.elastic_cpus(),
            default_masked_paths: host.default_masked_paths(),
            default_readonly_paths: host.default_readonly_paths(),
            rootless: host.rootless(),
            seccomp,
            seccomp_profile,
            apparmor: apparmor_profile.clone().filter(|p| p != "unconfined"),
            no_new_privs: security.no_new_privs,
            log_path,
        },
        rootfs,
        mounts,
        notices,
        apparmor_profile,
    })
}

/// The entries of an env file in the `/proc/<pid>/environ` format — `KEY=VALUE`
/// separated by NUL, so a value may hold newlines and `=`. An entry without
/// `KEY=` is refused, not skipped: a variable that silently does not arrive is
/// how a pod dies later for an unrelated-looking reason. PURE.
pub fn parse_env0(bytes: &[u8], path: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in bytes.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let s = String::from_utf8(entry.to_vec())
            .map_err(|_| Error::Invalid(format!("--env-file0 {path}: an entry is not UTF-8")))?;
        match s.split_once('=') {
            Some((k, _)) if !k.is_empty() => out.push(s),
            _ => {
                return Err(Error::Invalid(format!(
                    "--env-file0 {path}: an entry is not `KEY=VALUE`"
                )))
            }
        }
    }
    Ok(out)
}

/// `--security-opt`, parsed. The files it names are read by [`resolve_run`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityOpts {
    pub seccomp_unconfined: bool,
    /// Every `seccomp=<file>`, in order; the last one is the profile applied.
    pub seccomp_profiles: Vec<String>,
    pub apparmor: Option<String>,
    pub no_new_privs: Option<bool>,
}

/// Parses `--security-opt` (docker-style). PURE.
pub fn parse_security_opts(opts: &[String]) -> Result<SecurityOpts> {
    let mut out = SecurityOpts::default();
    for opt in opts {
        match opt.split_once('=') {
            Some(("seccomp", "unconfined")) => out.seccomp_unconfined = true,
            Some(("seccomp", v)) => out.seccomp_profiles.push(v.to_string()),
            Some(("apparmor", v)) => out.apparmor = Some(v.to_string()),
            Some(("no-new-privileges", v)) => match v {
                "true" | "1" => out.no_new_privs = Some(true),
                "false" | "0" => out.no_new_privs = Some(false),
                _ => {
                    return Err(Error::Invalid(format!(
                        "invalid --security-opt no-new-privileges='{v}': expected true or false"
                    )))
                }
            },
            None if opt == "no-new-privileges" => out.no_new_privs = Some(true),
            _ => {
                return Err(Error::Invalid(format!(
                    "invalid --security-opt: '{opt}' (seccomp=unconfined|<profile.json> | apparmor=… | no-new-privileges[=true|false])"
                )))
            }
        }
    }
    Ok(out)
}

/// Where the kernel lists every loaded AppArmor profile with its mode.
pub const APPARMOR_PROFILES: &str = "/sys/kernel/security/apparmor/profiles";

/// Whether the security options leave the container unconfined IN EFFECT,
/// whatever they are called: `(seccomp, apparmor)`. PURE over `read`.
///
/// Admission judged the literal word `unconfined`. A seccomp profile file
/// whose `defaultAction` allows (any host file can be named, and volumes sit
/// at predictable paths) and an AppArmor profile loaded in `unconfined` mode
/// (the installer's own `delonix` profile is one) are the same thing under
/// another name. A profile that cannot be read is judged unconfined: the
/// policy cannot vouch for what it cannot see.
pub fn effectively_unconfined(
    security: &SecurityOpts,
    apparmor: Option<&str>,
    read: impl Fn(&str) -> Option<String>,
) -> (bool, bool) {
    let seccomp = security.seccomp_unconfined
        || security
            .seccomp_profiles
            .last()
            .is_some_and(|p| read(p).is_none_or(|j| seccomp_allows_by_default(&j)));
    let profile = apparmor.or(security.apparmor.as_deref());
    let apparmor = profile.is_some_and(|name| {
        name == "unconfined"
            || read(APPARMOR_PROFILES)
                .is_some_and(|listing| apparmor_mode_of(&listing, name) == Some("unconfined"))
    });
    (seccomp, apparmor)
}

/// Whether a seccomp profile (OCI/Docker JSON) lets through every syscall it
/// does not name — `SCMP_ACT_ALLOW` or `SCMP_ACT_LOG` as the default. A
/// profile that does not parse counts as allowing. PURE.
pub fn seccomp_allows_by_default(json: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return true;
    };
    matches!(
        v.get("defaultAction").and_then(|a| a.as_str()),
        Some("SCMP_ACT_ALLOW" | "SCMP_ACT_LOG") | None
    )
}

/// The mode of the AppArmor profile `name` in the kernel's listing
/// (`<name> (<mode>)` per line). PURE.
pub fn apparmor_mode_of<'a>(listing: &'a str, name: &str) -> Option<&'a str> {
    listing.lines().find_map(|l| {
        let (n, rest) = l.rsplit_once(" (")?;
        (n == name).then(|| rest.trim_end_matches(')'))
    })
}

/// Does an image's `USER` name someone other than root? `""` (none), `0`,
/// `root`, and either of those with a group (`0:0`, `root:wheel`) are root.
/// PURE.
pub fn image_user_is_non_root(user: &str) -> bool {
    let name = user.split(':').next().unwrap_or("").trim();
    !(name.is_empty() || name == "0" || name == "root")
}

/// The lowest port below 1024 among an image's `EXPOSE` entries (`80/tcp`,
/// `53/udp`, `8080`), `None` when every entry is unprivileged or unparsable.
/// The lowest because it is the one the remedy (`-p {port+8000}:{port}`) should
/// name first. PURE.
fn lowest_privileged_exposed_port(exposed: &[String]) -> Option<u16> {
    exposed
        .iter()
        .filter_map(|e| e.split('/').next()?.trim().parse::<u16>().ok())
        .filter(|p| *p < 1024)
        .min()
}

/// The image's ENTRYPOINT followed by the user's command, or by the image's CMD
/// when the user gave none. PURE.
pub fn compose_command(entrypoint: &[String], cmd: &[String], user: &[String]) -> Vec<String> {
    let mut v = entrypoint.to_vec();
    if user.is_empty() {
        v.extend(cmd.iter().cloned());
    } else {
        v.extend(user.iter().cloned());
    }
    v
}

/// Under the kubelet's hierarchy (ADR 0038) an unspecified limit means NO limit
/// — the pod's cgroup is the ceiling. Everywhere else the node's own ceiling
/// applies, so an unspecified limit stays unspecified here and falls back to
/// [`ResolvedRun::default_memory`]/[`ResolvedRun::default_cpus`]. PURE.
pub fn kube_default_limits(
    memory: Option<String>,
    cpus: Option<String>,
    under_kubelet: bool,
) -> (Option<String>, Option<String>) {
    if !under_kubelet {
        return (memory, cpus);
    }
    (
        memory.or_else(|| Some("max".to_string())),
        cpus.or_else(|| Some(String::new())),
    )
}

/// The container record the specification describes. PURE.
pub fn build_record(o: &RunOpts, r: ResolvedRun) -> Result<Container> {
    let cmd = match o.entrypoint.as_deref() {
        // An override replaces the image's ENTRYPOINT and keeps the command as its
        // arguments — the same fold `compose_command` does for the image, with no
        // image CMD to fall back on (an override's arguments are the user's or
        // none). The cleared case needs no arm of its own: `--entrypoint ""` and
        // an explicit `Entrypoint: []` both arrive as an empty argv, and
        // prepending nothing to the command is precisely what clearing means.
        Some(argv) => compose_command(argv, &[], &o.command),
        None => r.image_command,
    };
    if cmd.is_empty() {
        return Err(Error::Invalid(
            "no command (the image defines no ENTRYPOINT/CMD)".into(),
        ));
    }

    // The kubelet's hierarchy (ADR 0038): validated at the boundary, so a bad value
    // never reaches the engine; its presence is the ONE thing that lifts the node's
    // ceiling.
    let kube_cgroup = o
        .kube_cgroup_parent
        .as_deref()
        .map(KubeCgroupParent::parse)
        .transpose()
        .map_err(Error::Invalid)?;
    let (memory, cpus) =
        kube_default_limits(o.memory.clone(), o.cpus.clone(), kube_cgroup.is_some());
    // HOUSE RULE: a workload started without `-m` gets the node's derived ceiling,
    // never `"max"` — one leaking container used to consume everything the slice had.
    let eff_memory = memory.unwrap_or(r.default_memory);
    let mut c = Container::new(r.id, r.name, o.image.clone(), cmd, eff_memory);
    c.namespace = r.namespace;

    // Environment: the image's, then each `--env-file` (before `-e`, so an explicit
    // `-e` overrides a value from a file), then `-e`, then what CDI injects.
    c.env = r.image_env;
    let image_env_len = c.env.len();
    for content in &r.env_files {
        for (k, v) in delonix_model::secret::parse_env_file(content) {
            c.env.push(format!("{k}={v}"));
        }
    }
    c.env.extend(o.env.iter().cloned());
    c.env.extend(r.cdi_env);
    // Everything after the image's was written by the operator; a secret's
    // value must not replace it at start (`Container::env_explicit`).
    let mut explicit: Vec<String> = Vec::new();
    for kv in c.env.iter().skip(image_env_len) {
        let key = kv.split_once('=').map_or(kv.as_str(), |(k, _)| k).trim();
        if !key.is_empty() && !explicit.iter().any(|e| e == key) {
            explicit.push(key.to_string());
        }
    }
    c.env_explicit = explicit;

    if !r.image_workdir.is_empty() {
        c.workdir = Some(r.image_workdir);
    }
    if let Some(w) = &o.workdir {
        c.workdir = Some(w.clone());
    }
    c.devices = r.devices;
    // PERSISTED, not only used at spawn: `container start` rebuilds the spawn from
    // the record, and a mount that only the creation saw came back missing on the
    // first restart (with writes silently landing in the rootfs). CDI mounts
    // included: `start` never re-resolves a CDI spec.
    c.mounts = r.mounts;
    c.privileged = o.privileged;
    // Labels: each `--label-file` first (same `KEY=VAL` parse as `--env-file`),
    // then `--label`, so an explicit flag wins over a value from a file.
    for content in &r.label_files {
        for (k, v) in delonix_model::secret::parse_env_file(content) {
            c.labels.insert(k, v);
        }
    }
    for l in &o.labels {
        if let Some((k, v)) = l.split_once('=') {
            c.labels.insert(k.to_string(), v.to_string());
        }
    }
    // OCI annotations (`--annotation key=value`): non-identifying metadata,
    // stored on the record's own annotations map, distinct from labels.
    for a in &o.annotations {
        if let Some((k, v)) = a.split_once('=') {
            c.annotations.insert(k.to_string(), v.to_string());
        }
    }
    // `--hostname` overrides the name in the UTS namespace; empty = use the name.
    c.hostname = o.hostname.clone().filter(|h| !h.trim().is_empty());
    if let Some((uid, gid)) = r.run_user {
        c.run_uid = Some(uid);
        c.run_gid = gid;
    }
    c.user_fallback_to_root = r.user_fallback_to_root;

    // ---- resources (cgroup v2) ----
    // Always resolved, never left to `Container::new`'s `"1.0"`: that literal is the
    // fallback for DESERIALISING an old record, not a policy for a new container.
    // `elastic` becomes this node's number HERE, once, so the record never holds a
    // word its readers would have to know.
    c.cpus = match cpus {
        None => r.default_cpus,
        Some(v) if v == ELASTIC_CPUS => r.elastic_cpus,
        Some(v) => v,
    };
    c.memory_low = o.memory_reservation.clone();
    c.memory_swap = o.memory_swap.clone();
    c.pids_max = o.pids_limit.clone();
    c.stop_signal = o
        .stop_signal
        .clone()
        .filter(|s| !s.is_empty())
        .or(r.image_stop_signal);
    c.stop_timeout = o.stop_timeout;
    c.cpu_weight = o.cpu_weight.clone();
    c.cpuset = o.cpuset.clone();
    c.cgroup_parent = o.cgroup_parent.clone();
    // Persist the restart policy so it reaches the supervisor. `cmd_start` (and
    // every re-exec'd launch) reads `c.restart_policy` from the RECORD, not from
    // the in-memory opts — so a policy left only in `o.restart` never reached
    // `should_restart`, and `run --restart always` silently never restarted, on
    // a crash OR a reboot. `"no"` (and the empty `RunOpts::default()`) stay
    // `None` to keep the convention the display and boot paths already read
    // (`unwrap_or("no")`); any real policy is kept verbatim
    // (`always` | `unless-stopped` | `on-failure[:N]`).
    c.restart_policy = (!matches!(o.restart.as_str(), "" | "no")).then(|| o.restart.clone());
    c.kube_cgroup = kube_cgroup;
    c.oom_score_adj = o.oom_score_adj;
    c.cpuset_mems = o.cpuset_mems.clone();
    c.hugepage_limits = o.hugepage_limits.clone();
    c.unified = o.unified.clone();
    c.io_weight = o.io_weight.clone();
    c.io_max = o.io_max.clone();

    // ---- security ----
    c.read_only = o.read_only;
    c.init = o.init;
    c.umask = o.umask;
    c.cgroupns_host = o.cgroupns_host;
    c.cap_add = o.cap_add.clone();
    c.allowed_sources = o.allow_source.clone();
    c.source_check_disabled = o.no_source_check;
    c.cap_drop = o.cap_drop.clone();
    // In ROOTLESS `--no-userns` is refused rather than obeyed: without privileges the
    // user namespace is what GRANTS the capabilities every other namespace needs, so
    // turning it off can only produce `clone failed: EPERM` (measured).
    if o.no_userns && r.rootless {
        return Err(Error::Invalid(
            "--no-userns cannot work without privileges: in rootless mode the user namespace is \
             what grants the privileges the other namespaces need, so disabling it can only fail \
             with EPERM. Drop the flag, or run the engine as root"
                .to_string(),
        ));
    }
    c.userns = (r.rootless || o.userns) && !o.no_userns;
    c.seccomp = r.seccomp;
    c.seccomp_profile = r.seccomp_profile;
    c.apparmor = r.apparmor;
    c.no_new_privs = r.no_new_privs;
    if !o.secret.is_empty() {
        c.secrets = o.secret.clone();
        c.secret_files = o.secret_files;
    }
    if !o.config.is_empty() {
        c.configs = o.config.clone();
        c.config_files = o.config_files;
    }
    c.log_path = r.log_path;
    c.selinux = o.selinux.clone();
    c.host_pid = o.host_pid;
    c.host_ipc = o.host_ipc;
    c.uts_host = o.uts_host;
    c.log_cri = o.log_cri;
    c.attach = o.attach;
    c.attach_stdin = o.attach_stdin;
    c.attach_stdin_once = o.attach_stdin_once;

    // ---- fs & limits ----
    // PERSISTED: `/etc/hosts` is rewritten from scratch on every start, so without
    // this the entries vanished on the first `stop`/`start`. Validated here, before
    // the container exists, instead of being dropped silently at start.
    c.extra_hosts = {
        let mut out = Vec::with_capacity(o.add_host.len());
        for entry in &o.add_host {
            let (name, ip) = parse_add_host(entry).map_err(Error::Invalid)?;
            out.push(format!("{name}:{ip}"));
        }
        out
    };
    // The INTENT, next to the result — see `Container::net_mode`.
    c.net_mode = Some(o.net.clone());
    c.tmpfs = o.tmpfs.clone();
    c.ulimits = o.ulimit.clone();
    c.group_add = {
        let mut out = Vec::new();
        for g in &o.group_add {
            match g.trim().parse::<u32>() {
                Ok(v) => out.push(v),
                Err(_) => {
                    return Err(Error::Invalid(format!(
                        "--group-add '{g}': expected a numeric gid"
                    )))
                }
            }
        }
        out
    };
    c.dns_servers = o.dns.clone();
    c.dns_searches = o.dns_search.clone();
    c.dns_options = o.dns_option.clone();
    c.masked_paths = if o.masked_path.is_empty() && !o.privileged {
        r.default_masked_paths
    } else {
        o.masked_path.clone()
    };
    c.readonly_paths = if o.readonly_path.is_empty() && !o.privileged {
        r.default_readonly_paths
    } else {
        o.readonly_path.clone()
    };
    c.sysctls = o.sysctl.clone();

    c.net_aliases = o.network_alias.clone();
    if o.knows_none {
        c.dns_knows = Some(Vec::new());
    } else if !o.knows.is_empty() {
        c.dns_knows = Some(o.knows.clone());
    }
    c.net_bps = o.net_bps.clone();
    c.net_burst = o.net_burst.clone();
    c.log_driver = o.log_driver.clone();
    Ok(c)
}

#[cfg(test)]
mod tests {
    /// A profile that is unconfined in effect is judged unconfined.
    #[test]
    fn an_allow_all_seccomp_or_an_unconfined_apparmor_profile_is_unconfined() {
        let files = |p: &str| match p {
            "/vol/allow.json" => Some(r#"{"defaultAction":"SCMP_ACT_ALLOW"}"#.to_string()),
            "/vol/deny.json" => {
                Some(r#"{"defaultAction":"SCMP_ACT_ERRNO","syscalls":[]}"#.to_string())
            }
            APPARMOR_PROFILES => {
                Some("delonix (unconfined)\ndocker-default (enforce)\n".to_string())
            }
            _ => None,
        };
        let opts = |o: &[&str]| {
            parse_security_opts(&o.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
        };
        assert_eq!(
            effectively_unconfined(&opts(&["seccomp=/vol/allow.json"]), None, files),
            (true, false)
        );
        assert_eq!(
            effectively_unconfined(&opts(&["seccomp=/vol/deny.json"]), None, files),
            (false, false)
        );
        assert_eq!(
            effectively_unconfined(&opts(&["seccomp=/vol/missing.json"]), None, files),
            (true, false)
        );
        assert_eq!(
            effectively_unconfined(&opts(&["apparmor=delonix"]), None, files),
            (false, true)
        );
        assert_eq!(
            effectively_unconfined(&opts(&["apparmor=docker-default"]), None, files),
            (false, false)
        );
        assert_eq!(
            effectively_unconfined(&opts(&[]), Some("delonix"), files),
            (false, true)
        );
        assert_eq!(
            effectively_unconfined(&opts(&["seccomp=unconfined"]), None, files),
            (true, false)
        );
    }

    use super::*;

    fn opts() -> RunOpts {
        RunOpts {
            image: "alpine:3.20".into(),
            net: "host".into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_images_stop_signal_is_used_unless_the_run_asks_for_one() {
        let of = |asked: Option<&str>| {
            let mut o = opts();
            o.stop_signal = asked.map(String::from);
            let mut r = resolved();
            r.image_stop_signal = Some("SIGQUIT".into());
            build_record(&o, r).unwrap().stop_signal
        };
        assert_eq!(of(None).as_deref(), Some("SIGQUIT"));
        assert_eq!(of(Some("INT")).as_deref(), Some("INT"));
    }

    fn resolved() -> ResolvedRun {
        ResolvedRun {
            id: "0123456789abcdef".into(),
            name: "web".into(),
            namespace: "default".into(),
            image_command: vec!["/bin/sh".into()],
            default_memory: "512M".into(),
            default_cpus: "0.85".into(),
            elastic_cpus: "6.80".into(),
            default_masked_paths: vec!["/proc/kcore".into()],
            default_readonly_paths: vec!["/proc/sys".into()],
            ..Default::default()
        }
    }

    /// REGRESSION: the restart policy is persisted onto the record, because
    /// `cmd_start` reads it from there, not from the opts — without this
    /// `run --restart always` left `restart_policy: null` and never restarted.
    /// `no`/empty stay `None` (the convention display and boot read).
    #[test]
    fn the_restart_policy_reaches_the_record() {
        for (restart, expect) in [
            ("always", Some("always")),
            ("unless-stopped", Some("unless-stopped")),
            ("on-failure:3", Some("on-failure:3")),
            ("no", None),
            ("", None),
        ] {
            let mut o = opts();
            o.restart = restart.into();
            let c = build_record(&o, resolved()).unwrap();
            assert_eq!(c.restart_policy.as_deref(), expect, "restart={restart:?}");
        }
    }

    #[test]
    fn elastic_reaches_the_record_as_the_nodes_number() {
        for (asked, recorded) in [("elastic", "6.80"), ("0.5", "0.5")] {
            let mut o = opts();
            o.cpus = Some(asked.into());
            assert_eq!(build_record(&o, resolved()).unwrap().cpus, recorded);
        }
    }

    #[test]
    fn the_node_ceiling_applies_without_limits_and_not_under_the_kubelet() {
        let c = build_record(&opts(), resolved()).unwrap();
        assert_eq!(c.memory_max, "512M");
        assert_eq!(c.cpus, "0.85");

        let mut o = opts();
        o.kube_cgroup_parent = Some("kubepods-burstable-podabc.slice".into());
        let c = build_record(&o, resolved()).unwrap();
        assert_eq!(c.memory_max, "max");
        assert_eq!(c.cpus, "");
    }

    #[test]
    fn an_invalid_kubelet_parent_is_refused() {
        let mut o = opts();
        o.kube_cgroup_parent = Some("../escape".into());
        assert!(build_record(&o, resolved()).is_err());
    }

    #[test]
    fn env_is_image_then_files_then_flags_then_cdi() {
        let mut o = opts();
        o.env = vec!["B=flag".into()];
        let mut r = resolved();
        r.image_env = vec!["A=image".into()];
        r.env_files = vec!["B=file\n".into()];
        r.cdi_env = vec!["C=cdi".into()];
        let c = build_record(&o, r).unwrap();
        assert_eq!(c.env, ["A=image", "B=file", "B=flag", "C=cdi"]);
        // The operator wrote B and C; A is the image's, which a secret may
        // override at start.
        assert_eq!(c.env_explicit, ["B", "C"]);
    }

    #[test]
    fn an_image_variable_set_again_with_dash_e_is_explicit() {
        let mut o = opts();
        o.env = vec!["A=flag".into()];
        let mut r = resolved();
        r.image_env = vec!["A=image".into(), "P=image".into()];
        let c = build_record(&o, r).unwrap();
        assert_eq!(c.env_explicit, ["A"]);
    }

    #[test]
    fn the_entrypoint_flag_composes_or_clears() {
        let mut o = opts();
        o.command = vec!["-c".into(), "true".into()];
        o.entrypoint = Some(vec!["/bin/ash".into()]);
        assert_eq!(
            build_record(&o, resolved()).unwrap().command,
            ["/bin/ash", "-c", "true"]
        );
        // An empty argv is what `--entrypoint ""` and `Entrypoint: []` both mean:
        // the image's ENTRYPOINT is gone and only the command runs.
        o.entrypoint = Some(Vec::new());
        assert_eq!(
            build_record(&o, resolved()).unwrap().command,
            ["-c", "true"]
        );
        o.command.clear();
        assert!(build_record(&o, resolved()).is_err());
    }

    /// A MULTI-element entrypoint keeps every element, in order, ahead of the
    /// command. The `["/bin/sh","-c","<script>"]` shape is the one that matters:
    /// while the override could hold a single program name, this reached the
    /// engine as a bare `/bin/sh` and the container died running the command as
    /// if it were a file to open.
    #[test]
    fn a_multi_element_entrypoint_keeps_every_element() {
        let mut o = opts();
        o.entrypoint = Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 300".into()]);
        o.command = vec!["sleep".into(), "300".into()];
        assert_eq!(
            build_record(&o, resolved()).unwrap().command,
            ["/bin/sh", "-c", "exec sleep 300", "sleep", "300"]
        );

        // With no command, the entrypoint alone is the argv — and the image's CMD
        // does NOT come back as its arguments, because the override replaced it.
        o.command.clear();
        assert_eq!(
            build_record(&o, resolved()).unwrap().command,
            ["/bin/sh", "-c", "exec sleep 300"]
        );
    }

    #[test]
    fn the_workdir_flag_wins_over_the_image() {
        let mut r = resolved();
        r.image_workdir = "/app".into();
        let mut o = opts();
        assert_eq!(
            build_record(&o, r.clone()).unwrap().workdir.as_deref(),
            Some("/app")
        );
        o.workdir = Some("/srv".into());
        assert_eq!(
            build_record(&o, r).unwrap().workdir.as_deref(),
            Some("/srv")
        );
    }

    #[test]
    fn no_userns_is_refused_only_in_rootless() {
        let mut o = opts();
        o.no_userns = true;
        let mut r = resolved();
        r.rootless = true;
        assert!(build_record(&o, r.clone()).is_err());
        r.rootless = false;
        assert!(!build_record(&o, r).unwrap().userns);
    }

    #[test]
    fn masked_paths_default_unless_given_or_privileged() {
        let c = build_record(&opts(), resolved()).unwrap();
        assert_eq!(c.masked_paths, ["/proc/kcore"]);
        let mut o = opts();
        o.privileged = true;
        assert!(build_record(&o, resolved())
            .unwrap()
            .masked_paths
            .is_empty());
    }

    #[test]
    fn bad_add_host_and_group_add_are_refused() {
        let mut o = opts();
        o.add_host = vec!["db:not-an-ip".into()];
        assert!(build_record(&o, resolved()).is_err());
        let mut o = opts();
        o.group_add = vec!["wheel".into()];
        assert!(build_record(&o, resolved()).is_err());
    }

    // ---- resolve_run over fake ports: the use case runs without the CLI ----

    use crate::ports::{DeviceEdits, ImageConfig};
    use std::cell::RefCell;

    struct Fake {
        calls: RefCell<Vec<String>>,
        image_user: String,
        /// A rootless host with no subordinate id range.
        single_uid: bool,
        /// The image's `EXPOSE` entries.
        exposed: Vec<String>,
        /// A root host (`rootless()` answers false).
        rooted: bool,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                calls: RefCell::new(Vec::new()),
                image_user: String::new(),
                single_uid: false,
                exposed: Vec::new(),
                rooted: false,
            }
        }
        fn with_image_user(user: &str) -> Self {
            Fake {
                image_user: user.into(),
                ..Fake::new()
            }
        }
        fn with_exposed(ports: &[&str]) -> Self {
            Fake {
                exposed: ports.iter().map(|p| p.to_string()).collect(),
                ..Fake::new()
            }
        }
        fn log(&self, s: impl Into<String>) {
            self.calls.borrow_mut().push(s.into());
        }
    }

    impl WorkloadImages for Fake {
        type Image = String;
        fn resolve(&self, reference: &str) -> Result<String> {
            self.log(format!("resolve {reference}"));
            Ok(reference.to_string())
        }
        fn config(&self, _: &String) -> ImageConfig {
            ImageConfig {
                entrypoint: vec!["/entry".into()],
                cmd: vec!["serve".into()],
                env: vec!["PATH=/bin".into()],
                working_dir: "/app".into(),
                user: self.image_user.clone(),
                exposed_ports: self.exposed.clone(),
                stop_signal: Some("SIGQUIT".into()),
            }
        }
        fn prepare_rootfs(
            &self,
            _: &String,
            id: &str,
            second_pass: bool,
            _ephemeral: bool,
        ) -> Result<String> {
            self.log(format!("rootfs {id} second_pass={second_pass}"));
            Ok(format!("/roots/{id}"))
        }
        fn resolve_user(&self, rootfs: &str, spec: &str) -> Result<(u32, Option<u32>)> {
            self.log(format!("user {spec} in {rootfs}"));
            Ok((101, Some(101)))
        }
    }

    impl WorkloadVolumes for Fake {
        fn resolve_mounts(&self, volumes: &[String], namespace: &str) -> Result<Vec<Mount>> {
            self.log(format!("mounts {} in {namespace}", volumes.len()));
            Ok(Vec::new())
        }
    }

    impl DeviceResolver for Fake {
        fn resolve(&self, gpus: Option<&str>, devices: &[String]) -> Result<DeviceEdits> {
            self.log(format!("devices {gpus:?} {}", devices.len()));
            Ok(DeviceEdits {
                devices: devices.to_vec(),
                env: vec!["GPU=1".into()],
                notices: vec![Notice::new("hooks not executed", &[])],
                ..Default::default()
            })
        }
    }

    impl RunHost for Fake {
        fn read_file(&self, path: &str) -> std::io::Result<String> {
            match path {
                "ok.env" => Ok("A=1\n".into()),
                _ => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")),
            }
        }
        fn default_memory(&self) -> String {
            "256M".into()
        }
        fn default_cpus(&self) -> String {
            "1.0".into()
        }
        fn elastic_cpus(&self) -> String {
            "6.80".into()
        }
        fn default_masked_paths(&self) -> Vec<String> {
            Vec::new()
        }
        fn default_readonly_paths(&self) -> Vec<String> {
            Vec::new()
        }
        fn rootless(&self) -> bool {
            !self.rooted
        }
        fn can_map_id_range(&self) -> bool {
            !self.single_uid
        }
        fn load_seccomp_profile(
            &self,
            path: &str,
        ) -> std::result::Result<(String, Vec<String>), String> {
            self.log(format!("seccomp {path}"));
            match path {
                "p.json" => Ok(("{}".into(), vec!["nosuchcall".into()])),
                _ => Err("No such file".into()),
            }
        }
        fn ensure_apparmor(&self, profile: &str) -> Result<()> {
            self.log(format!("apparmor {profile}"));
            Ok(())
        }
        fn check_secret(&self, name: &str) -> Result<()> {
            match name {
                "db" => Ok(()),
                _ => Err(Error::NotFound(format!("secret {name}"))),
            }
        }
        fn check_config(&self, name: &str) -> Result<()> {
            match name {
                "tune" => Ok(()),
                _ => Err(Error::NotFound(format!("config {name}"))),
            }
        }
        fn default_log_path(&self, id: &str) -> String {
            format!("/logs/{id}")
        }
    }

    fn run(o: &RunOpts, f: &Fake, second_pass: bool) -> Result<Resolved> {
        resolve_run(
            o,
            "id1".into(),
            "web".into(),
            "default".into(),
            second_pass,
            f,
            f,
            f,
            f,
        )
    }

    /// The image's USER is the default user (ADR-0062 D1): applied when `--user`
    /// is absent, overridden by `--user` (root included), never invented for an
    /// image that declares none or root. On a host that cannot hold a second
    /// uid it is not applied, and the run says so once.
    #[test]
    fn the_images_user_is_the_default_user() {
        let said = |r: &Resolved| {
            r.notices
                .iter()
                .any(|n| n.template.contains("declares USER"))
        };
        let asked = |f: &Fake| {
            f.calls
                .borrow()
                .iter()
                .find(|c| c.starts_with("user "))
                .cloned()
        };
        let o = opts();

        let f = Fake::with_image_user("odoo");
        let r = run(&o, &f, false).unwrap();
        assert_eq!(r.record.run_user, Some((101, Some(101))));
        assert_eq!(asked(&f).as_deref(), Some("user odoo in /roots/id1"));
        assert!(!said(&r), "an applied USER needs no warning");
        assert!(
            !r.record.user_fallback_to_root,
            "a successfully applied USER is not a fallback"
        );
        // The re-exec pass resolves the same user.
        let f = Fake::with_image_user("odoo");
        assert_eq!(
            run(&o, &f, true).unwrap().record.run_user,
            Some((101, Some(101)))
        );

        // `--user` wins, and is what gets resolved.
        let mut with_user = opts();
        with_user.user = Some("0".into());
        let f = Fake::with_image_user("odoo");
        run(&with_user, &f, false).unwrap();
        assert_eq!(asked(&f).as_deref(), Some("user 0 in /roots/id1"));

        for root in ["", "0", "root", "0:0", "root:root"] {
            let f = Fake::with_image_user(root);
            let r = run(&o, &f, false).unwrap();
            assert_eq!(r.record.run_user, None, "{root:?} is root");
            assert_eq!(asked(&f), None);
            assert!(
                !r.record.user_fallback_to_root,
                "an image that itself declares root is not a FALLBACK to root"
            );
        }

        // No subordinate range: uid 0, said on the first pass only. REGRESSION
        // (CaaS capability audit, gap #2): before `user_fallback_to_root`
        // existed, this exact scenario — a non-root `USER` silently downgraded
        // to root — left no trace anywhere a `ContainerStatus`/`inspect` call
        // could read; only the one-shot `Notice` below, printed to a stderr a
        // CRI caller never reads on the success path. Asserting it on the
        // PERSISTED `Container` (via `build_record`), not just on the
        // transient `ResolvedRun`, is the point: that is what `inspect` sees.
        let single = || Fake {
            single_uid: true,
            ..Fake::with_image_user("odoo")
        };
        let r = run(&o, &single(), false).unwrap();
        assert_eq!(r.record.run_user, None);
        assert!(r.record.user_fallback_to_root);
        assert!(said(&r));
        let second = run(&o, &single(), true).unwrap();
        assert!(!said(&second), "the notice is only printed once");
        assert!(
            second.record.user_fallback_to_root,
            "the FACT survives the re-exec pass even though the notice does not"
        );
        let persisted = build_record(&o, r.record).unwrap();
        assert!(
            persisted.user_fallback_to_root,
            "must reach the Container record `container inspect`/CRI `ContainerStatus` read, \
             not just the transient Notice"
        );

        assert!(image_user_is_non_root("101:101"));
        assert!(image_user_is_non_root("haproxy"));
    }

    /// Issue #1011: a rootless run on the default `--net host` whose image
    /// EXPOSEs a port below 1024 warns BEFORE the start, naming the port and
    /// both remedies — and ONLY that run: a `-p`, a named `--net` or a `--pod`
    /// member gets a namespace where the bind is legal, root can bind anyway,
    /// and the re-exec pass must not repeat it.
    #[test]
    fn rootless_host_net_warns_before_start_when_the_image_exposes_a_low_port() {
        let said = |r: &Resolved| {
            r.notices
                .iter()
                .find(|n| n.template.contains("cannot bind"))
                .map(|n| n.render())
        };
        let o = opts();

        let warned = said(&run(&o, &Fake::with_exposed(&["443/tcp", "80/tcp"]), false).unwrap())
            .expect("the bare default run must warn");
        assert!(warned.contains("exposes port 80"), "{warned}");
        assert!(
            warned.contains("-p 8080:80"),
            "the remedy names the lowest exposed port: {warned}"
        );
        assert!(warned.contains("--net <network>"), "{warned}");

        // The namespaces where the bind IS legal, root, and the re-exec pass.
        let mut with_p = opts();
        with_p.ports = vec!["8080:80".into()];
        assert!(said(&run(&with_p, &Fake::with_exposed(&["80/tcp"]), false).unwrap()).is_none());
        let mut with_net = opts();
        with_net.net = "mynet".into();
        assert!(said(&run(&with_net, &Fake::with_exposed(&["80/tcp"]), false).unwrap()).is_none());
        let mut in_pod = opts();
        in_pod.pod = Some("p1".into());
        assert!(said(&run(&in_pod, &Fake::with_exposed(&["80/tcp"]), false).unwrap()).is_none());
        let rooted = Fake {
            rooted: true,
            ..Fake::with_exposed(&["80/tcp"])
        };
        assert!(said(&run(&o, &rooted, false).unwrap()).is_none());
        assert!(said(&run(&o, &Fake::with_exposed(&["80/tcp"]), true).unwrap()).is_none());

        // Unprivileged or unparsable EXPOSE entries do not warn.
        assert!(
            said(&run(&o, &Fake::with_exposed(&["8080/tcp", "junk"]), false).unwrap()).is_none()
        );

        assert_eq!(lowest_privileged_exposed_port(&["53/udp".into()]), Some(53));
        assert_eq!(lowest_privileged_exposed_port(&["1024".into()]), None);
    }

    #[test]
    fn resolve_run_keeps_the_historical_order_and_builds_a_record() {
        let f = Fake::new();
        let mut o = opts();
        o.user = Some("nginx".into());
        o.env_file = vec!["ok.env".into()];
        let r = run(&o, &f, false).unwrap();
        assert_eq!(
            *f.calls.borrow(),
            [
                "mounts 0 in default",
                "devices None 0",
                "resolve alpine:3.20",
                "rootfs id1 second_pass=false",
                "user nginx in /roots/id1",
            ]
        );
        assert_eq!(r.rootfs, "/roots/id1");
        assert_eq!(r.notices.len(), 1);
        let c = build_record(&o, r.record).unwrap();
        assert_eq!(c.command, ["/entry", "serve"]);
        assert_eq!(c.env, ["PATH=/bin", "A=1", "GPU=1"]);
        assert_eq!(c.workdir.as_deref(), Some("/app"));
        assert_eq!((c.run_uid, c.run_gid), (Some(101), Some(101)));
        assert_eq!(c.memory_max, "256M");
        assert!(c.userns);
    }

    #[test]
    fn resolve_run_passes_the_second_pass_and_names_a_missing_env_file() {
        let f = Fake::new();
        let o = opts();
        run(&o, &f, true).unwrap();
        assert!(f
            .calls
            .borrow()
            .contains(&"rootfs id1 second_pass=true".to_string()));

        let mut o = opts();
        o.env_file = vec!["gone.env".into()];
        let err = run(&o, &Fake::new(), false).unwrap_err().to_string();
        assert!(err.contains("--env-file gone.env"), "{err}");
    }

    #[test]
    fn resolve_run_refuses_rm_with_a_restart_policy_before_touching_anything() {
        let f = Fake::new();
        let mut o = opts();
        o.rm = true;
        o.restart = "on-failure:3".into();
        let err = run(&o, &f, false).unwrap_err().to_string();
        assert!(err.contains("--rm and --restart on-failure:3"), "{err}");
        assert!(f.calls.borrow().is_empty(), "{:?}", f.calls.borrow());

        o.restart = "no".into();
        run(&o, &Fake::new(), false).unwrap();
    }

    #[test]
    fn env0_keeps_newlines_and_refuses_entries_without_a_key() {
        let got = parse_env0(b"A=1\0CERT=-----B-----\n x\n-----E-----\0", "f").unwrap();
        assert_eq!(got, ["A=1", "CERT=-----B-----\n x\n-----E-----"]);
        assert!(parse_env0(b"novalue\0", "f").is_err());
        assert!(parse_env0(b"=v\0", "f").is_err());
        assert!(parse_env0(&[b'A', b'=', 0xff, 0], "f").is_err());
    }

    #[test]
    fn security_opts_parse_like_docker() {
        let o = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let s = parse_security_opts(&o(&[
            "seccomp=unconfined",
            "apparmor=myprof",
            "no-new-privileges",
        ]))
        .unwrap();
        assert!(s.seccomp_unconfined);
        assert_eq!(s.apparmor.as_deref(), Some("myprof"));
        assert_eq!(s.no_new_privs, Some(true));
        assert!(parse_security_opts(&o(&["no-new-privileges=talvez"])).is_err());
        assert!(parse_security_opts(&o(&["label=disable"])).is_err());
    }

    #[test]
    fn resolve_run_reads_profiles_checks_secrets_and_places_the_log() {
        let f = Fake::new();
        let mut o = opts();
        o.detach = true;
        o.security_opt = vec!["seccomp=p.json".into(), "apparmor=unconfined".into()];
        o.secret = vec!["db".into()];
        let r = run(&o, &f, false).unwrap();
        assert_eq!(r.apparmor_profile.as_deref(), Some("unconfined"));
        assert!(r.notices.iter().any(|n| n.render().contains("nosuchcall")));
        let c = build_record(&o, r.record).unwrap();
        assert_eq!(c.seccomp_profile.as_deref(), Some("{}"));
        assert_eq!(c.apparmor, None, "unconfined is applied, not recorded");
        assert_eq!(c.secrets, ["db"]);
        assert_eq!(c.log_path.as_deref(), Some("/logs/id1"));

        let mut o = opts();
        o.secret = vec!["missing".into()];
        assert!(run(&o, &Fake::new(), false).is_err());
        let mut o = opts();
        o.security_opt = vec!["seccomp=gone.json".into()];
        let err = run(&o, &Fake::new(), false).unwrap_err().to_string();
        assert!(
            err.contains("--security-opt seccomp=gone.json: No such file"),
            "{err}"
        );
        let mut o = opts();
        o.detect = true;
        let c = build_record(&o, run(&o, &Fake::new(), false).unwrap().record).unwrap();
        assert_eq!(c.seccomp.as_deref(), Some("detect"));
        // A FOREGROUND run (detach=false, the `opts()` default) records the
        // default log path too — Docker/Podman parity: `container logs` used
        // to compute this very path and ENOENT on it, because only `-d`
        // filled it in here.
        assert_eq!(c.log_path.as_deref(), Some("/logs/id1"));
    }
}
