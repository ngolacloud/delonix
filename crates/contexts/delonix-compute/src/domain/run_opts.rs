//! The run specification of a container: what every entry point that starts one
//! builds — the CLI flags, a `kind: Container`/`Pod` document, a compose service,
//! a Docker Engine API create, a kind node, an app build — before one execution
//! path runs it.

use crate::HealthConfig;

/// The value of `cpus` that asks for every core the engine may use while they are
/// free. The node turns it into a number before anything is recorded.
pub const ELASTIC_CPUS: &str = "elastic";

/// Arguments for `container run` (CLI and manifest), grouped — the list passed
/// the `too_many_arguments` threshold long ago.
///
/// **`Default` + `#[serde(default)]` on everything new**: the new fields (parity
/// with a full `run` specification) were added all at once; internal callers that only want
/// the essentials (`stack apply`, `cluster create`) use `..Default::default()`
/// and don't have to enumerate them all.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RunOpts {
    pub detach: bool,
    /// Allocate a pseudo-terminal for a FOREGROUND run (Docker/Podman `-t`): the
    /// process's stdio is a pty slave, so `isatty(1)` is true inside it even
    /// when the operator's own stdout is a pipe. Only meaningful with
    /// `detach == false`; a detached `-t` has no operator terminal to pump to.
    #[serde(default)]
    pub tty: bool,
    /// Keep the operator's stdin attached to a FOREGROUND run (Docker/Podman
    /// `-i`). Without it the process's stdin is `/dev/null`, so `echo x |
    /// delonix run img cat` prints nothing, as in docker and podman. Ignored
    /// when `detach` (a detached process never had the operator's stdin) and
    /// on the `-t` path, whose stdin is the pty.
    #[serde(default)]
    pub stdin_open: bool,
    pub name: Option<String>,
    /// Internal hostname (`--hostname`). `None` = use the container name.
    #[serde(default)]
    pub hostname: Option<String>,
    /// The process user (`--user`, `uid[:gid]`|`name[:group]`). `None` = root.
    #[serde(default)]
    pub user: Option<String>,
    pub net: String,
    /// Start with the network CLOSED (default-deny both ways) until a policy
    /// document that governs this container has been applied (ADR-0069).
    /// Set by `stack apply` for a container some `NetworkPolicy` /
    /// `NetworkAccessRule` / `Dependency` names; released by the stack once the
    /// policy layers have run, and left closed if they fail.
    #[serde(default)]
    pub policy_hold: bool,
    /// Logical ISOLATION namespace (default `default`). See "namespace isolation" in AGENTS.md.
    #[serde(default)]
    pub namespace: Option<String>,
    /// HTTP port to auto-register in the L7 proxy under the internal FQDN (`--expose`).
    #[serde(default)]
    pub expose: Option<u16>,
    pub volumes: Vec<String>,
    /// Docker `--volumes-from`: containers whose mounts are copied into this one
    /// (`<name>[:ro|:rw]`). Resolved against the store by the CLI, not here.
    #[serde(default)]
    pub volumes_from: Vec<String>,
    pub ports: Vec<String>,
    /// Docker `--publish-all`/`-P`: publish every port the image EXPOSEs, each
    /// on an ephemeral host port. Resolved against the store by the CLI (which
    /// reads the image's exposed ports) into concrete `ports` entries, not here.
    #[serde(default)]
    pub publish_all: bool,
    pub privileged: bool,
    /// Override for the image's ENTRYPOINT, as a full argv — the same shape the
    /// image config itself uses. Three distinct states, and the difference
    /// between the last two is the whole reason this is an `Option<Vec<_>>` and
    /// not a `Vec<_>`:
    ///
    /// - `None` — no override; the image's own ENTRYPOINT applies.
    /// - `Some([])` — override to NOTHING, i.e. clear the image's ENTRYPOINT so
    ///   only the command runs. This is `--entrypoint ""`.
    /// - `Some(argv)` — run `argv`, with the command as its arguments.
    ///
    /// It was an `Option<String>` until 2026-10-16, which could carry only a
    /// program name. Every producer handed an argv had to throw the rest away:
    /// the Docker API's `Entrypoint` array kept element 0 and compose's
    /// `entrypoint:` kept token 0, so the overwhelmingly common
    /// `["/bin/sh","-c","<script>"]` reached the engine as a bare `/bin/sh` and
    /// the container died on a command nobody wrote. The CLI's `--entrypoint`
    /// is still ONE string (Docker's flag is too) — it just arrives here as a
    /// one-element argv rather than defining the type.
    pub entrypoint: Option<Vec<String>>,
    /// Working directory the process starts in. `None` = the image's own
    /// configured workdir, or `/`.
    #[serde(default)]
    pub workdir: Option<String>,
    pub rm: bool,
    pub restart: String,
    pub devices: Vec<String>,
    pub env: Vec<String>,
    pub labels: Vec<String>,
    /// Each `--label-file`: a `KEY=VAL`-per-line file whose entries become
    /// labels, exactly as `env_file` does for the environment. Applied before
    /// `labels`, so an explicit `--label` on the same key wins.
    #[serde(default)]
    pub label_file: Vec<String>,
    /// OCI annotations (`--annotation key=value`): non-identifying metadata that
    /// lands on [`crate::Container::annotations`], SEPARATE from `labels`.
    #[serde(default)]
    pub annotations: Vec<String>,
    pub image: String,
    pub command: Vec<String>,
    /// Don't print the ID at the end of `-d`. For internal callers that compose
    /// their own output (e.g. `cluster create`, which starts N nodes and shows
    /// kind-style progress — the IDs in the middle were noise).
    #[serde(default)]
    pub quiet: bool,
    // ---- parity with a full `run` specification (all #[serde(default)]) ----
    #[serde(default)]
    pub memory: Option<String>,
    /// Docker `--memory-reservation` → `memory.low` (soft floor).
    #[serde(default)]
    pub memory_reservation: Option<String>,
    /// Docker `--memory-swap` (memory+swap total; `-1` = unlimited swap).
    #[serde(default)]
    pub memory_swap: Option<String>,
    /// Docker `--pids-limit` → `pids.max` (`-1` ⇒ unlimited).
    #[serde(default)]
    pub pids_limit: Option<String>,
    /// Docker `--stop-signal`: signal `stop` sends first (default `SIGTERM`).
    #[serde(default)]
    pub stop_signal: Option<String>,
    /// Docker `--stop-timeout`: grace before `SIGKILL`, seconds.
    #[serde(default)]
    pub stop_timeout: Option<u64>,
    /// A number of cores, or [`ELASTIC_CPUS`].
    #[serde(default)]
    pub cpus: Option<String>,
    #[serde(default)]
    pub cpu_weight: Option<String>,
    #[serde(default)]
    pub cpuset: Option<String>,
    #[serde(default)]
    pub cgroup_parent: Option<crate::CgroupParent>,
    /// The kubelet's cgroup for the pod (ADR 0038) — set only by the CRI.
    #[serde(default)]
    pub kube_cgroup_parent: Option<String>,
    /// CRI `LinuxContainerResources.oom_score_adj` — set only by the CRI
    /// (ADR 0038 item 3). `None` leaves whatever the kernel/cgroup gives the
    /// process; this is never guessed at for a plain `container run`.
    #[serde(default)]
    pub oom_score_adj: Option<i32>,
    /// CRI `LinuxContainerResources.cpuset_mems` — set only by the CRI (ADR 0038
    /// item 3). No `container run` flag exists for this; a request the node's
    /// cgroup leaf cannot enforce is refused before `StartContainer` reports
    /// success, never silently ignored.
    #[serde(default)]
    pub cpuset_mems: Option<String>,
    /// CRI `LinuxContainerResources.hugepage_limits` — set only by the CRI (ADR
    /// 0038 item 3). Each entry is `(page_size, limit_bytes)`, written verbatim
    /// to `hugetlb.<page_size>.limit_in_bytes` on the leaf.
    #[serde(default)]
    pub hugepage_limits: Vec<(String, u64)>,
    /// CRI `LinuxContainerResources.unified` — set only by the CRI (ADR 0038
    /// item 3). Each entry is a raw cgroup v2 `(file, value)` pair
    /// (`"memory.high"`, `"io.weight"`, …), written verbatim to the leaf.
    #[serde(default)]
    pub unified: Vec<(String, String)>,
    #[serde(default)]
    pub io_weight: Option<String>,
    /// Composed cgroup-v2 `io.max` value half (`rbps=… wbps=…`), device excluded
    /// — the engine prepends the store device. `None` = no absolute ceiling.
    pub io_max: Option<String>,
    /// Caller cannot safely `fork()` — see `should_supervise` in the CLI. Set by the
    /// `serve docker-api` server, which is multi-threaded; everything else
    /// leaves it `false`.
    #[serde(default)]
    pub no_supervisor: bool,
    /// Create the container's record in `Created` state WITHOUT starting its
    /// process — the engine's `docker create`. `container start` later launches
    /// it from the record, exactly as it does a stopped container. Only the
    /// `create` / `container create` verb sets it; `run` leaves it `false`.
    #[serde(default)]
    pub no_start: bool,
    // (see `compose_io_max` for how the four `--device-*` flags become this)
    #[serde(default)]
    pub read_only: bool,
    /// Docker `--init`: run a tiny reaping init as pid 1.
    #[serde(default)]
    pub init: bool,
    /// Podman `--umask`: the file-mode creation mask the init `execve`s with.
    /// `None` keeps the runtime default (`0022`). Parsed as octal, e.g. `0077`.
    #[serde(default)]
    pub umask: Option<u32>,
    /// Docker/Podman `--cgroupns=private`: give the container its own cgroup
    /// namespace (its `/proc/self/cgroup` root becomes `/`) instead of sharing
    /// the host's view. `false` = `host` (the current behaviour).
    #[serde(default)]
    pub cgroupns_private: bool,
    #[serde(default)]
    pub cap_add: Vec<String>,
    /// Anti-spoofing: source prefixes this container may use besides its own
    /// address, for a container that routes (`--allow-source`). Granted only by
    /// the node policy; see `cmd/policy.rs`.
    #[serde(default)]
    pub allow_source: Vec<String>,
    /// Anti-spoofing switched off for this container (`--no-source-check`).
    /// Exceptional, granted only by the node policy, and logged.
    #[serde(default)]
    pub no_source_check: bool,
    #[serde(default)]
    pub cap_drop: Vec<String>,
    #[serde(default)]
    pub security_opt: Vec<String>,
    #[serde(default)]
    pub apparmor: Option<String>,
    #[serde(default)]
    pub selinux: Option<String>,
    #[serde(default)]
    pub userns: bool,
    #[serde(default)]
    pub no_userns: bool,
    #[serde(default)]
    pub host_pid: bool,
    #[serde(default)]
    pub host_ipc: bool,
    /// Docker `--uts host`: share the host's UTS namespace.
    #[serde(default)]
    pub uts_host: bool,
    #[serde(default)]
    pub detect: bool,
    #[serde(default)]
    pub secret: Vec<String>,
    #[serde(default)]
    pub secret_files: bool,
    /// Referenced configs (`--config`): the cleartext sibling of `secret`.
    #[serde(default)]
    pub config: Vec<String>,
    /// `--config-files`: deliver the configs as files at `/run/config` instead of
    /// env vars (mirrors `secret_files`).
    #[serde(default)]
    pub config_files: bool,
    #[serde(default)]
    pub env_file: Vec<String>,
    #[serde(default)]
    pub tmpfs: Vec<String>,
    #[serde(default)]
    pub ulimit: Vec<String>,
    #[serde(default)]
    pub dns: Vec<String>,
    #[serde(default)]
    pub dns_search: Vec<String>,
    #[serde(default)]
    pub dns_option: Vec<String>,
    #[serde(default)]
    pub group_add: Vec<String>,
    #[serde(default)]
    pub masked_path: Vec<String>,
    #[serde(default)]
    pub readonly_path: Vec<String>,
    #[serde(default)]
    pub sysctl: Vec<String>,
    #[serde(default)]
    pub gpus: Option<String>,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub network_alias: Vec<String>,
    /// `--add-host name:ip` — extra `/etc/hosts` entries, PERSISTED so they
    /// survive the rewrite that every start does.
    #[serde(default)]
    pub add_host: Vec<String>,
    /// `--wait`: block until the image's HEALTHCHECK passes. Not persisted —
    /// it is a property of THIS invocation, not of the container.
    #[serde(default)]
    pub wait_healthy: bool,
    #[serde(default)]
    pub wait_timeout: u64,
    /// Continuous health check. PERSISTED (unlike `--wait`): it describes the
    /// container, and the monitor has to find it again after a `restart`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthConfig>,
    /// Docker/Podman `--no-healthcheck`: disable the image's HEALTHCHECK
    /// entirely. PERSISTED on the record so every surface that would otherwise
    /// pick the image's HEALTHCHECK up (the continuous monitor, `container
    /// healthcheck`, `--wait`) short-circuits to "no probe".
    #[serde(default)]
    pub no_healthcheck: bool,
    #[serde(default)]
    pub knows: Vec<String>,
    #[serde(default)]
    pub knows_none: bool,
    #[serde(default)]
    pub pod: Option<String>,
    /// (internal) init PID of the pod's infra container. When set, this container
    /// joins the infra's IPC/UTS namespaces (shared pod IPC + hostname). Set by

    /// `cmd::pod` for the pod's app containers; flows through the `--pod` re-exec.
    #[serde(default)]
    pub pod_infra_pid: Option<i32>,
    /// (internal) k8s `shareProcessNamespace`: this pod member joins the infra
    /// container's PID namespace (via `pod_infra_pid`) instead of creating its
    /// own, so the pod's containers see each other's processes. Set by
    /// `cmd::pod` from the `Pod` spec; flows through the `--pod` re-exec.
    #[serde(default)]
    pub pod_shared_pid: bool,
    /// (internal, ADR-0092) The host pid of a per-pod PID-namespace anchor ("pause")
    /// whose PID namespace this member joins on THIS pass — decoupled from
    /// `pod_infra_pid` (which also drives IPC/UTS and is gated to the `--pod`
    /// re-exec). Set by the CRI's root `shareProcessNamespace` path, where the
    /// member is single-pass and root can `setns(CLONE_NEWPID)` without a holder
    /// user namespace. Affects ONLY the PID namespace: suppresses `CLONE_NEWPID`
    /// and `setns`es into the anchor; IPC/UTS are untouched.
    #[serde(default)]
    pub pod_pidns_pid: Option<i32>,
    #[serde(default)]
    pub net_bps: Option<String>,
    #[serde(default)]
    pub net_burst: Option<String>,
    #[serde(default)]
    pub log_driver: Option<String>,
    #[serde(default)]
    pub log_file: Option<String>,
    #[serde(default)]
    pub log_cri: bool,
    /// (internal, set only by the CRI) See `Container::attach`.
    #[serde(default)]
    pub attach: bool,
    /// (internal, set only by the CRI) See `Container::attach_stdin`.
    #[serde(default)]
    pub attach_stdin: bool,
    /// (internal, set only by the CRI) See `Container::attach_stdin_once`.
    #[serde(default)]
    pub attach_stdin_once: bool,
    /// Docker/Podman `--cidfile`: write the created container's full id to this
    /// path (refused if it already exists). CLI-only; a manifest has the id in
    /// the record already.
    #[serde(default)]
    pub cidfile: Option<String>,
}

/// An intermediate cgroup level shared by a GROUP of containers, with its own
/// aggregate ceiling. See [`crate::Container::cgroup_parent`].
///
/// The limits are the group's, not any container's: `memory_max` bounds what every
/// container under this name can hold TOGETHER, however many they are and whatever
/// each one declares for itself.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct CgroupParent {
    /// Directory name of the group. A SINGLE path segment — see `safe_cgroup_segment`.
    pub name: String,
    /// Aggregate `memory.max` (e.g. `1073741824`). `None` = no memory ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<String>,
    /// Aggregate CPU in cores (e.g. `2`, `0.5`). `None` = no CPU ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<String>,
    /// Aggregate `pids.max`. `None` = no process ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids_max: Option<String>,
}
