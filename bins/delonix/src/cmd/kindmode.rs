//! **Native kind mode** — a local Kubernetes cluster in containers, **without
//! Docker and without the `kind` binary**.
//!
//! Real `kind` is a Docker client: it speaks `docker run/ps/inspect/
//! network/exec/logs`. Supporting it would require a Docker compatibility shim
//! (large). This module skips that layer: it boots the `kindest/node` nodes
//! DIRECTLY on the Delonix engine (`cmd::container`) and runs `kubeadm` inside
//! them — the same destination, without the façade.
//!
//! # The rootless recipe (each step cost an investigation)
//!
//! A rootless Kind node does not boot "on the first try"; these are the
//! non-obvious steps, all validated end to end (control-plane `Ready`, see AGENTS.md):
//!
//! 1. **`--privileged` + label `io.x-k8s.kind.*`** — enables in the engine the
//!    dedicated cgroup2 delegation (`setup_node_cgroup_ns`), the masking of the
//!    systemd units that fail in rootless (`mask_slow_node_units`) and the
//!    `seed_kind_nft` (without it the entrypoint picks the *legacy* iptables
//!    backend, unreadable in a userns, and dies).
//! 2. **`-p <port>:6443`** — this is not only to expose the apiserver: it is what
//!    makes the container gain its OWN netns with slirp4netns. It is mandatory — with
//!    `--net host` the netns belongs to the host, it is not "owned" by our userns, and
//!    so `CAP_NET_ADMIN` is worthless there: nft/iptables fail and the node does not boot.
//! 3. **`KubeletInUserNamespace: true`** — The decisive step. Without it the kubelet
//!    dies at `open /dev/kmsg`. (Giving it a `/dev/kmsg` does NOT fix it: the host's
//!    is `root:adm 0640` and a symlink to `/dev/console` only swaps ENOENT for EIO.)
//! 4. **`--fail-swap-on=false`** — a container inherits the HOST's `/proc/swaps`.
//! 5. **`conntrack.maxPerCore/min = 0`** in the kube-proxy — `nf_conntrack_max` is a
//!    global sysctl, not writable from a userns (otherwise: CrashLoopBackOff).
//! 6. **CNI** — the `/kind/manifests/default-cni.yaml` from the image itself.
//! 7. **Default StorageClass** — the image's `/kind/manifests/default-storage.yaml`
//!    (local-path-provisioner), as real `kind` installs it; see
//!    [`install_default_storage`].

use std::time::{Duration, Instant};

use delonix_compute::Container;
use delonix_model::{Error, Result};
use delonix_oci::ImageStore;
use delonix_state::Store;

use super::container::{self, RunOpts};

/// Default node image (pinned by digest — a moving tag would make the
/// clusters irreproducible across machines).
pub(crate) const DEFAULT_NODE_IMAGE: &str =
    "kindest/node:v1.37.0@sha256:a1ed56cfb0e7b93589bdf97c8cd566405a265939e3620fc4f5de89adff580ae5";

/// Parameters of a kind-mode cluster (coming from the flags or the manifest).
pub(crate) struct KindCluster {
    pub name: String,
    pub image: String,
    /// `None` = delonix picks a free one (see `pick_api_port`).
    pub api_port: Option<u16>,
    pub pod_subnet: String,
    pub service_subnet: String,
    /// `default` = the image's CNI (kindnet); `none` = install none
    /// (the node stays `NotReady` until the user applies theirs — behavior
    /// of plain `kubeadm`, deliberate and documented).
    pub cni: String,
    /// Kubernetes version (e.g. "1.34"). `None` = the version the node
    /// image's tag names (`kindest/node:v1.34.0` -> `v1.34.0`), see
    /// `kubeadm_version_line`.
    pub k8s_version: Option<String>,
    /// How many workers to join to the control-plane (0 = control-plane only, no taint).
    pub workers: u32,
    /// How many control-planes. >1 is HA — delonix runs an HAProxy container as
    /// the stable endpoint (VIP) in front of them.
    pub control_planes: u32,
    /// Keep the nodes of a create that fails, to look into them.
    pub retain: bool,
}

/// Is the port free? Checks the TWO places that matter: no live container
/// publishes it (our store) and nothing on the host holds it (test bind).
/// The store alone is not enough — any process on the machine could be there.
///
/// **The ingress needs no third check here**, and that was measured rather
/// than assumed: a `hostfwd` on the shared slirp really does bind its host
/// port — `ss` reports `LISTEN 127.0.0.1:<port>` even for one whose target
/// address does not exist — so the bind below already refuses it, and a
/// second publication of the same port is refused by the slirp itself. What
/// the bind cannot do is say WHO has it, which is [`port_taken_by`]'s job.
fn port_free(store: &Store, port: u16) -> bool {
    if super::container::port_owner(store, &port.to_string())
        .ok()
        .flatten()
        .is_some()
    {
        return false;
    }
    // The test bind releases right after (the listener drops). There is a race
    // window until slirp takes it — unavoidable without a central allocator, and
    // benign: at worst the `run` fails with the clear port-in-use error.
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Why `port` is not free, in words a reader can act on. Only called on the
/// failure path of an EXPLICIT `--api-port`, where the user asked for THAT
/// port and deserves to know who has it — the automatic pick just moves on to
/// the next one and says nothing.
///
/// The second branch is the one worth having. A host port published through
/// the shared ingress by something that no longer exists is held by the
/// slirp, not by a container, so `port_owner` finds nobody and the message
/// used to end at "already in use" with no subject — a dead end, because the
/// holder appears in neither `delonix ps` nor `kubectl`, and `ss` only ever
/// names `slirp4netns`. Naming the ingress, and the command that releases the
/// port, turns that into something the reader can finish.
fn port_taken_by(store: &Store, port: u16) -> String {
    if let Ok(Some(name)) = super::container::port_owner(store, &port.to_string()) {
        return super::po::tf(" (by container '{name}')", &[("name", &name)]);
    }
    if delonix_sdn::infra::published_host_ports().contains(&port) {
        // No container owns it and yet the ingress forwards it: whatever
        // published it is gone. Name the one command that clears it, because
        // this state is invisible to `ps`, to `ss` and to `kubectl` alike.
        return super::po::tf(
            " (published through the shared ingress by something that is no longer here; release it with `delonix net netns unpublish {p}`)",
            &[("p", &port.to_string())],
        );
    }
    String::new()
}

/// Picks the apiserver port.
///
/// **Explicit wins; default is smart.** With `--api-port` given, it is honored and
/// it fails clearly if it is busy (the user asked for THAT port — silently giving
/// them another would be worse than the error). Without the flag, it tries 6443 (the
/// convention) and, if it is taken — typically by another cluster already running —
/// it picks a free high one instead of nagging: creating a 2nd cluster should not
/// force inventing ports by hand.
fn pick_api_port(store: &Store, preferred: Option<u16>, cluster: &str) -> Result<u16> {
    if let Some(p) = preferred {
        if !port_free(store, p) {
            let by = port_taken_by(store, p);
            return Err(Error::Invalid(super::po::tf(
                "port {p} is already in use{by} — pick another with `--api-port` or drop the flag so delonix picks a free one",
                &[("p", &p.to_string()), ("by", &by)],
            )));
        }
        return Ok(p);
    }
    if port_free(store, DEFAULT_API_PORT) {
        return Ok(DEFAULT_API_PORT);
    }
    // 6443 taken: look for a free high one. The range is in the high ephemerals,
    // far from the service ports.
    for p in 36443..36543 {
        if port_free(store, p) {
            super::output::info(&super::po::tf(
                "port {default} in use — cluster '{cluster}' uses {p}",
                &[
                    ("default", &DEFAULT_API_PORT.to_string()),
                    ("cluster", cluster),
                    ("p", &p.to_string()),
                ],
            ));
            return Ok(p);
        }
    }
    Err(Error::Invalid(
        super::po::t("no free port found for the apiserver (6443 and 36443-36542 all taken)")
            .into(),
    ))
}

/// The conventional apiserver port — the first choice.
pub(crate) const DEFAULT_API_PORT: u16 = 6443;

/// The cluster directory on the HOST, mounted at `/kind/delonix` inside each node.
///
/// **Why a bind mount and not writing into the rootfs**: with `--net <net>` the
/// container is created by the 2nd step of the re-exec, which runs inside the MOUNT
/// namespace of the holder — the rootfs overlay is mounted THERE and is invisible from here.
/// From the host, `merged/` appears empty and any file we wrote there
/// (or read) would never reach the container: that is how kubeadm ended up
/// saying `unable to read config from /kind/delonix-kubeadm.conf` with the file
/// existing on disk. No path resolution fixes this — the mount
/// simply is not in our namespace.
/// A bind mount is mounted BY THE RUNTIME during container creation, inside
/// the right namespace, and the same directory is visible on both sides: it is the
/// missing bridge (and the mechanism already existed, `-v /host:/dest`).
fn cluster_dir(name: &str) -> std::path::PathBuf {
    super::util::state_root().join("clusters").join(name)
}

/// The file a running `cluster create` keeps in the cluster's directory, with
/// its pid. It goes when the create returns, failed or not; it is left behind
/// only when the process was killed, and then the pid in it is dead.
const CREATE_PID: &str = "create.pid";

/// Held by `create` for as long as it runs. Removing the file on drop covers
/// both endings: success, and an error that returns — in each the create is
/// over, and a node without `admin.conf` from then on is a create that died.
pub(crate) struct CreateInProgress(std::path::PathBuf);

impl CreateInProgress {
    pub(crate) fn mark(name: &str) -> Result<Self> {
        Self::mark_in(&cluster_dir(name))
    }

    fn mark_in(dir: &std::path::Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(CREATE_PID);
        std::fs::write(&path, std::process::id().to_string())?;
        Ok(Self(path))
    }
}

impl Drop for CreateInProgress {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Is a `cluster create` of `name` still running? The pid in its file must be
/// alive AND be a delonix process: a pid the kernel has since handed to
/// something else does not keep a dead create looking alive.
fn create_in_progress(name: &str) -> bool {
    create_in_progress_in(&cluster_dir(name))
}

fn create_in_progress_in(dir: &std::path::Path) -> bool {
    let Ok(pid) = std::fs::read_to_string(dir.join(CREATE_PID)) else {
        return false;
    };
    let Ok(pid) = pid.trim().parse::<u32>() else {
        return false;
    };
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|cmd| {
            cmd.split(|b| *b == 0)
                .next()
                .is_some_and(|argv0| argv0.ends_with(b"delonix"))
        })
        .unwrap_or(false)
}

/// The apiserver PORT of a VM cluster, read from its exported kubeconfig's
/// `server:` URL — the REAL endpoint the cluster hands kubectl, not a guess.
/// `cluster ls` shows it in the API PORT column so a VM cluster is no longer
/// blank there. `-` when there is no cached kubeconfig (a cluster created
/// elsewhere), the same honesty the rest of the row keeps. Read, never
/// probed: `ls` stays a cheap local listing with no SSH to the nodes.
fn vm_api_port(name: &str) -> String {
    let kubeconfig = super::util::state_root()
        .join("clusters")
        .join(format!("{name}-kubeconfig.yaml"));
    std::fs::read_to_string(&kubeconfig)
        .ok()
        .and_then(|t| api_port_from_kubeconfig(&t))
        .unwrap_or_else(|| "-".into())
}

/// The port of the `server:` URL in a kubeconfig — pure, so the parsing is
/// tested without a file. `https://10.253.141.83:6443` -> `6443`: the last
/// `:`-separated field of an IPv4 `host:port`. `None` for no `server:` line or a
/// field that is not digits (an IPv6 literal URL would need bracket parsing;
/// this engine's kubeconfigs are IPv4, and a non-numeric tail is refused rather
/// than shown).
fn api_port_from_kubeconfig(content: &str) -> Option<String> {
    content
        .lines()
        .find_map(|l| l.trim().strip_prefix("server:").map(str::trim))
        .and_then(|url| url.rsplit(':').next())
        .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        .map(String::from)
}

/// Where `cluster_dir` appears INSIDE the node.
const NODE_SHARED: &str = "/kind/delonix";

/// Runs a command inside the node and returns the exit code.
///
/// **The command's stdout/stderr is INHERITED** — it goes straight to the user's
/// terminal. Only use when that is what you WANT; for everything else,
/// [`node_exec_capture`].
fn node_exec(c: &Container, script: &str) -> Result<i32> {
    let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
    Ok(delonix_linux::exec(c, &argv, false)?)
}

/// `kubectl` inside a running control-plane of the kind-mode cluster `name`, for a
/// host that has none: every node image carries it. `None` when there is no such
/// node. A file of this host named in `args` is handed over through the directory
/// the node shares (`-f -` reads this stdin).
pub(crate) fn kubectl_in_node(name: &str, args: &[String]) -> Option<Result<i32>> {
    let node = running_control_plane(name)?;
    if let Some(verb) = kubectl_verb(args).filter(|v| ["cp", "port-forward", "proxy"].contains(v)) {
        return Some(Err(Error::Unavailable(super::po::tf(
            "`kubectl {verb}` works on the machine it runs on, and this one has no kubectl. \
             Install it to use this command.",
            &[("verb", verb)],
        ))));
    }
    let handover = Handover(cluster_dir_of(&node).join(format!(".kubectl-{}", std::process::id())));
    let args = match hand_over_files(args, &handover.0) {
        Ok(args) => args,
        Err(e) => return Some(Err(e)),
    };
    let mut argv: Vec<String> = ["env", "KUBECONFIG=/etc/kubernetes/admin.conf", "kubectl"]
        .map(String::from)
        .to_vec();
    argv.extend(args.iter().cloned());
    let tty = {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
    };
    Some(delonix_linux::exec(&node, &argv, tty).map_err(Into::into))
}

/// The files a `kubectl` inside a node was given, deleted when it ends.
struct Handover(std::path::PathBuf);

impl Drop for Handover {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The subcommand of a `kubectl` line, past the global flags that take a value.
fn kubectl_verb(args: &[String]) -> Option<&str> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-n" | "--namespace" | "--context" | "--cluster" | "--user" | "-s" | "--server"
            | "-v" | "--request-timeout" => {
                it.next();
            }
            f if f.starts_with('-') => {}
            verb => return Some(verb),
        }
    }
    None
}

/// Copies every file or directory of this host that `args` names into `dir`, which
/// the node sees under [`NODE_SHARED`], and returns the line with the node's paths.
/// `kubectl` in the node would answer «does not exist» about a file that does.
fn hand_over_files(args: &[String], dir: &std::path::Path) -> Result<Vec<String>> {
    const FLAGS: [&str; 5] = [
        "--filename",
        "--kustomize",
        "--from-file",
        "--from-env-file",
        "--patch-file",
    ];
    // `logs -f` follows, and takes no file.
    let short = !matches!(kubectl_verb(args), Some("logs" | "log"));
    let is_path_flag = |f: &str| FLAGS.contains(&f) || (short && (f == "-f" || f == "-k"));
    let mut copied = 0;
    let mut one = |flag: &str, value: &str| -> Result<String> {
        // `--from-file=key=path` names the key; without one it is the file's name,
        // which the copy keeps.
        let (key, path) = match value.split_once('=') {
            Some((k, p)) if flag == "--from-file" => (format!("{k}="), p),
            _ => (String::new(), value),
        };
        if path == "-" || path.starts_with("https://") || path.starts_with("http://") {
            return Ok(value.to_string());
        }
        let source = std::path::Path::new(path);
        // Not `canonicalize`: `-f <(command)` is a pipe, with no path to resolve.
        std::fs::metadata(source).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::NotFound(super::po::tf("file {path}", &[("path", path)]))
            } else {
                Error::Invalid(format!("{path}: {e}"))
            }
        })?;
        let base = source.file_name();
        let base = base.map_or("files".into(), |n| n.to_string_lossy().into_owned());
        copied += 1;
        let slot = dir.join(copied.to_string());
        let bad = |e: std::io::Error| Error::Invalid(format!("{path}: {e}"));
        let there = if matches!(flag, "-k" | "--kustomize") && source.is_dir() {
            copy_kustomization(source, &slot).map_err(bad)?
        } else {
            copy_tree(source, &slot, &base).map_err(bad)?;
            base
        };
        let of_run = dir.file_name().unwrap_or_default().to_string_lossy();
        Ok(format!("{key}{NODE_SHARED}/{of_run}/{copied}/{there}"))
    };
    let mut many = |flag: &str, value: &str| -> Result<String> {
        if !matches!(flag, "-f" | "--filename") {
            return one(flag, value);
        }
        let all: Result<Vec<_>> = value.split(',').map(|v| one(flag, v)).collect();
        Ok(all?.join(","))
    };
    if kubectl_verb(args) == Some("kustomize") {
        return kustomize_line(args, |path| one("-k", path));
    }
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            out.push(a.clone());
            out.extend(it.cloned());
            break;
        }
        match a.split_once('=') {
            Some((flag, value)) if is_path_flag(flag) => {
                out.push(format!("{flag}={}", many(flag, value)?))
            }
            None if is_path_flag(a) => {
                out.push(a.clone());
                if let Some(value) = it.next() {
                    out.push(many(a, value)?);
                }
            }
            _ => out.push(a.clone()),
        }
    }
    Ok(out)
}

/// `kubectl kustomize [DIR]`: the directory is a plain argument, and `.` without one.
fn kustomize_line(
    args: &[String],
    mut hand_over: impl FnMut(&str) -> Result<String>,
) -> Result<Vec<String>> {
    let is_output = |a: &String| a.starts_with("-o") || a.starts_with("--output");
    if args.iter().any(is_output) {
        return Err(Error::Invalid(
            super::po::t(
                "`kubectl kustomize --output` would write inside the node — use `kustomize DIR > FILE`",
            )
            .into(),
        ));
    }
    let mut out = args.to_vec();
    let verb = args.iter().position(|a| a == "kustomize").unwrap_or(0);
    let given = args[verb + 1..].iter().position(|a| !a.starts_with('-'));
    match given.map(|i| i + verb + 1) {
        // A remote one (`github.com/…`) is fetched by kubectl.
        Some(i) if std::path::Path::new(&args[i]).exists() => out[i] = hand_over(&args[i])?,
        Some(_) => {}
        None => out.insert(verb + 1, hand_over(".")?),
    }
    Ok(out)
}

/// Copies into `slot` the files the kustomization in `root` reaches, at the same
/// distance from each other, and returns where `root` is under it. An overlay names
/// its base as `../../base`, outside the directory the command was given.
fn copy_kustomization(root: &std::path::Path, slot: &std::path::Path) -> std::io::Result<String> {
    let root = root.canonicalize()?;
    let mut reached = std::collections::BTreeSet::new();
    reach_kustomization(&root, &mut reached);
    // Without a kustomization file, kubectl is the one to say so.
    reached.insert(root.clone());
    let mut top = root.as_path();
    while !reached.iter().all(|p| p.starts_with(top)) {
        top = top.parent().unwrap_or(std::path::Path::new("/"));
    }
    let under = |p: &std::path::Path| slot.join(p.strip_prefix(top).unwrap_or(p));
    use std::os::unix::fs::DirBuilderExt;
    let mut private = std::fs::DirBuilder::new();
    private.recursive(true).mode(0o700).create(under(&root))?;
    for p in reached.iter().filter(|p| **p != root) {
        let (to, name) = (under(p), p.file_name().unwrap_or_default());
        copy_tree(p, to.parent().unwrap_or(slot), &name.to_string_lossy())?;
    }
    let at = root.strip_prefix(top).unwrap_or(std::path::Path::new(""));
    Ok(at.to_string_lossy().into_owned())
}

/// The kustomization file of `dir`, and every local file it names, directly or
/// through another kustomization.
fn reach_kustomization(
    dir: &std::path::Path,
    reached: &mut std::collections::BTreeSet<std::path::PathBuf>,
) {
    const NAMES: [&str; 3] = ["kustomization.yaml", "kustomization.yml", "Kustomization"];
    let Some(file) = NAMES.iter().map(|n| dir.join(n)).find(|f| f.is_file()) else {
        return;
    };
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    if !reached.insert(file) {
        return;
    }
    let mut named = Vec::new();
    if let Ok(doc) = serde_yaml::from_str(&text) {
        named_files(&doc, false, &mut named);
    }
    for name in named {
        // `files: [key=path]` names the key.
        let path = name.split_once('=').map_or(name.as_str(), |(_, p)| p);
        // A URL, or an inline patch, is no file; a missing one is kubectl's to report.
        let Ok(path) = dir.join(path).canonicalize() else {
            continue;
        };
        if path.is_dir() && NAMES.iter().any(|n| path.join(n).is_file()) {
            reach_kustomization(&path, reached);
        } else {
            reached.insert(path);
        }
    }
}

/// The values of the kustomization fields that hold paths.
fn named_files(value: &serde_yaml::Value, holds_paths: bool, out: &mut Vec<String>) {
    const FIELDS: [&str; 16] = [
        "resources",
        "bases",
        "components",
        "path",
        "patchesStrategicMerge",
        "configurations",
        "crds",
        "generators",
        "transformers",
        "validators",
        "files",
        "envs",
        "env",
        "chartHome",
        "valuesFile",
        "additionalValuesFiles",
    ];
    match value {
        serde_yaml::Value::String(s) if holds_paths => out.push(s.clone()),
        serde_yaml::Value::Sequence(items) => {
            items.iter().for_each(|v| named_files(v, holds_paths, out))
        }
        serde_yaml::Value::Mapping(fields) => {
            for (k, v) in fields {
                named_files(v, k.as_str().is_some_and(|k| FIELDS.contains(&k)), out);
            }
        }
        _ => {}
    }
}

/// Copies `from`, a file or a whole directory, to `slot/base`. Private to this
/// user: a manifest may hold a Secret.
fn copy_tree(from: &std::path::Path, slot: &std::path::Path, base: &str) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(slot)?;
    let to = slot.join(base);
    if !from.is_dir() {
        // Read and written, not `fs::copy`: `-f <(command)` is a pipe.
        return std::fs::write(to, std::fs::read(from)?);
    }
    std::fs::create_dir_all(&to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        copy_tree(&entry.path(), &to, &entry.file_name().to_string_lossy())?;
    }
    Ok(())
}

/// The names of the cluster's DaemonSets, asked inside a control-plane.
pub(crate) fn daemonsets_in_node(name: &str) -> Option<Result<(i32, String)>> {
    let node = running_control_plane(name)?;
    Some(node_exec_capture_as(
        &node,
        "KUBECONFIG=/etc/kubernetes/admin.conf kubectl get daemonset --all-namespaces -o name",
        "-daemonsets",
    ))
}

fn running_control_plane(name: &str) -> Option<Container> {
    let (_, store) = super::util::open_stores().ok()?;
    nodes_of(&store, name).ok()?.into_iter().find(|c| {
        is_control_plane(c) && matches!(c.status, delonix_model::records::Status::Running)
    })
}

/// Like [`node_exec`], but **captures** the output instead of dumping it to the terminal.
/// Returns `(exit code, combined output)`.
///
/// # Why this way, and not with an `exec` that captures
///
/// `delonix_linux::exec` inherits the parent process's stdio and has no capture
/// variant. Instead of touching a central engine API just for this,
/// it redirects INSIDE the node to a file in the shared directory (which is
/// a bind mount, see `cluster_dir`) and reads it from the host. Zero changes to the engine.
///
/// This was what was missing for the logs: the `systemctl is-active` of `wait_in_node`
/// printed `inactive`/`activating`/`active` on each probe, and the node's
/// systemd errors ("System has not been booted with systemd as init system",
/// "Failed to connect to bus") came out in the middle of the `cluster create` output as
/// if they were our failures. They are expected noise from inside the node — they belong to
/// the diagnostics of a step that fails, not the happy path.
fn node_exec_capture(c: &Container, script: &str) -> Result<(i32, String)> {
    node_exec_capture_as(c, script, "")
}

/// [`node_exec_capture`] with its own output file. `tag` keeps a read-only
/// probe (`cluster ls`, the wait in `cluster start`) from sharing the file a
/// `cluster create` running at the same time is writing for the same node.
fn node_exec_capture_as(c: &Container, script: &str, tag: &str) -> Result<(i32, String)> {
    // Per-node file: the workers run in PARALLEL and share this directory.
    let out_rel = format!(".out-{}{tag}", c.name);
    let code = node_exec(
        c,
        &format!("{{ {script} ; }} >{NODE_SHARED}/{out_rel} 2>&1"),
    )?;
    let path = cluster_dir_of(c).join(&out_rel);
    let out = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    Ok((code, out))
}

/// Is `node_cidr` a node PodCIDR the anti-spoofing table may authorise for a
/// cluster whose pod subnet is `cluster_cidr`? A canonical prefix, inside the
/// cluster's, and STRICTLY narrower: the cluster CIDR itself would let one
/// node forge every other node's pods.
fn node_pod_cidr_ok(node_cidr: &str, cluster_cidr: &str) -> bool {
    let (Some(node), Some(cluster)) = (
        delonix_sdn::Cidr::parse(node_cidr),
        delonix_sdn::Cidr::parse(cluster_cidr),
    ) else {
        return false;
    };
    node_cidr.contains('/')
        && format!("{}/{}", delonix_sdn::Cidr::fmt_u32(node.base), node.len) == node_cidr
        && node.len > cluster.len
        && cluster.contains(node.base)
}

/// The `name<TAB>podCIDR` lines `kubectl get nodes` prints with the jsonpath
/// below. A node without a PodCIDR yet gives an empty second field.
fn parse_node_pod_cidrs(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter_map(|l| {
            let (name, cidr) = l.split_once('\t')?;
            Some((name.trim().to_string(), cidr.trim().to_string()))
        })
        .filter(|(n, _)| !n.is_empty())
        .collect()
}

/// Gives each node of a multi-node cluster its own PodCIDR as an authorised
/// source on its own interface (see `delonix_sdn::infra::SPOOF_TABLE`), and
/// records it so a `start` re-applies it. The PodCIDR is what the cluster's
/// controller-manager assigned (`.spec.podCIDR`), read from the API, and is
/// checked against the cluster's pod subnet before it reaches the holder.
///
/// A CNI with its own address management and native routing (not kindnet's
/// `.spec.podCIDR`) would still be cut; an encapsulating one is not, because
/// the outer source is the node's own address.
fn authorise_node_pod_cidrs(
    store: &Store,
    cp: &Container,
    cluster: &str,
    pod_subnet: &str,
) -> Result<()> {
    let (code, out) = node_exec_capture(
        cp,
        "KUBECONFIG=/etc/kubernetes/admin.conf kubectl get nodes \
         -o jsonpath='{range .items[*]}{.metadata.name}{\"\\t\"}{.spec.podCIDR}{\"\\n\"}{end}'",
    )?;
    if code != 0 {
        return Err(Error::Invalid(format!(
            "cluster {cluster}: could not read the nodes' PodCIDRs: {}",
            out.trim()
        )));
    }
    for (node, cidr) in parse_node_pod_cidrs(&out) {
        if cidr.is_empty() {
            return Err(Error::Invalid(format!(
                "cluster {cluster}: node {node} has no PodCIDR assigned, so its pods' traffic \
                 to other nodes would be dropped as spoofed"
            )));
        }
        if !node_pod_cidr_ok(&cidr, pod_subnet) {
            return Err(Error::Invalid(format!(
                "cluster {cluster}: node {node} reports PodCIDR {cidr}, which is not a prefix \
                 strictly inside the cluster's pod subnet {pod_subnet}; refusing to authorise it"
            )));
        }
        let Some(c) = store.list()?.into_iter().find(|c| {
            c.name == node
                && c.labels.get("io.x-k8s.kind.cluster").map(String::as_str) == Some(cluster)
        }) else {
            continue;
        };
        delonix_sdn::infra::spoof_allow(&c.id, std::slice::from_ref(&cidr))?;
        store.update(&c.id, |rec| {
            rec.allowed_sources = vec![cidr.clone()];
            true
        })?;
    }
    Ok(())
}

/// The `cluster_dir` of a node, from its label — `node_exec_capture` does not
/// have the `cfg` at hand.
fn cluster_dir_of(c: &Container) -> std::path::PathBuf {
    let name = c
        .labels
        .get("io.x-k8s.kind.cluster")
        .cloned()
        .unwrap_or_default();
    cluster_dir(&name)
}

/// Like [`node_exec_capture`], but fails if the command does not return 0 — and then (and
/// only then) shows what the node said, which is exactly when it matters.
/// The kindnet manifest the `kindest/node` image ships.
const KINDNET_MANIFEST: &str = "/kind/manifests/default-cni.yaml";
/// Attempts of the CNI apply, 2 s apart: about two minutes for an apiserver
/// that `kubeadm init` reported up but that a loaded host has not yet made
/// answer every request.
const CNI_APPLY_ATTEMPTS: u32 = 60;

/// The in-node script that installs kindnet. PURE, so the two call sites (create
/// and the HA path) cannot drift, and a test can run it against a fake
/// `kubectl`.
///
/// It used to be ONE `kubectl apply … >/dev/null 2>&1` right after `kubeadm
/// init`. Measured 2026-12-03 on a host at load ~25: the control plane took
/// 6m42s, the apply hit an apiserver not yet answering, and the user got
/// `CNI failed on node '…' (exit 1)` with nothing after it — the only output
/// that would have said why had been thrown away. A retry minutes later
/// passed. Now it retries for a bounded time and, if it still fails, prints
/// kubectl's last answer, which `node_must` puts in the error.
fn kindnet_apply_script(manifest: &str, pod_subnet: &str, attempts: u32) -> String {
    format!(
        "m=$(sed 's|{{{{ .PodSubnet }}}}|{pods}|g; s|{{{{.PodSubnet}}}}|{pods}|g' {manifest}) || exit 1; {apply}",
        pods = pod_subnet,
        apply = apply_retrying(attempts),
    )
}

/// The local-path-provisioner manifest the `kindest/node` image ships: its
/// Deployment, its RBAC and the `standard` StorageClass marked default. Its
/// two images (`kindest/local-path-provisioner`, `kindest/local-path-helper`)
/// are already in the node's containerd, as kindnet's are, so applying it
/// pulls nothing.
const STORAGE_MANIFEST: &str = "/kind/manifests/default-storage.yaml";

/// The in-node script that installs the default StorageClass. The manifest
/// is applied as the image wrote it — unlike kindnet's it has no template
/// field — with the same bounded retry as the CNI, for the same apiserver.
fn storage_apply_script(manifest: &str, attempts: u32) -> String {
    format!(
        "m=$(cat {manifest}) || exit 1; {apply}",
        apply = apply_retrying(attempts)
    )
}

/// The tail both apply scripts share: `kubectl apply` the manifest held in
/// `$m`, retrying `attempts` times 2 s apart, and on the last failure print
/// kubectl's own answer to stderr so `node_must` can carry it.
fn apply_retrying(attempts: u32) -> String {
    format!(
        "i=0; \
         while :; do \
           if out=$(printf '%s\\n' \"$m\" | KUBECONFIG=/etc/kubernetes/admin.conf kubectl apply -f - 2>&1); then exit 0; fi; \
           i=$((i+1)); [ \"$i\" -ge {attempts} ] && break; sleep 2; \
         done; \
         printf '%s\\n' \"$out\" >&2; exit 1"
    )
}

/// Installs the default StorageClass, as real `kind` does right after the CNI.
///
/// Without it the cluster had NO StorageClass at all, and every
/// PersistentVolumeClaim that names none sat `Pending` forever on «pod has
/// unbound immediate PersistentVolumeClaims» (init audit 2026-12-04, B11):
/// every stateful chart was untestable here, and `app deploy` had to fall
/// back to an `emptyDir` database. The provisioner keeps the volumes under
/// `/var/local-path-provisioner` on the node that runs the pod, so the data
/// lives as long as the node does.
///
/// A node image that ships no manifest (a custom one) still makes a working
/// cluster — only one without a default class — so that is a warning naming
/// the consequence, not a failed create.
fn install_default_storage(c: &Container, p: &mut super::output::Progress) -> Result<()> {
    let (shipped, _) = node_exec_capture(c, &format!("[ -f {STORAGE_MANIFEST} ]"))?;
    if shipped != 0 {
        super::output::warn(&super::po::tf(
            "node image ships no {manifest}: the cluster has no default StorageClass, \
             so a PersistentVolumeClaim that names none stays Pending",
            &[("manifest", STORAGE_MANIFEST)],
        ));
        return Ok(());
    }
    p.step(
        super::po::t("Installing default StorageClass (local-path)"),
        "💾",
    );
    node_must(
        c,
        "StorageClass",
        &storage_apply_script(STORAGE_MANIFEST, CNI_APPLY_ATTEMPTS),
    )?;
    p.ok();
    Ok(())
}

fn node_must(c: &Container, what: &str, script: &str) -> Result<()> {
    let (code, out) = node_exec_capture(c, script)?;
    if code == 0 {
        return Ok(());
    }
    // The last lines are enough to diagnose and do not drown the terminal; the
    // whole output of a `kubeadm init` is hundreds of lines.
    let tail: Vec<&str> = out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(12)
        .collect();
    let detalhe = tail
        .into_iter()
        .rev()
        .map(|l| format!("\n    {l}"))
        .collect::<String>();
    Err(Error::Invalid(super::po::tf(
        "{what} failed on node '{name}' (exit {code}){detail}",
        &[
            ("what", what),
            ("name", &c.name),
            ("code", &code.to_string()),
            ("detail", &detalhe),
        ],
    )))
}

/// Waits for a condition inside the node (command with exit 0), with a timeout.
///
/// **Load-aware (C1-1).** A `cluster create` on a contended host aborted at
/// «timeout waiting for containerd (90s)» even though the node was alive and
/// still bringing the service up — a transient-load failure read as an engine
/// failure, and it left the create half-done. The timeout is now a *soft*
/// deadline: when it elapses, a node that is STILL ALIVE (its entrypoint has not
/// died) gets ONE bounded extension (2×) with a warning, because "slow under
/// load" and "stuck" are different states. A node that has DIED fails
/// immediately — there is nothing to wait for. So a healthy-but-slow bring-up
/// survives a load spike, while a genuinely broken node still fails fast with
/// the same diagnostics.
fn wait_in_node(c: &Container, what: &str, check: &str, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    let mut deadline = timeout;
    let mut extended = false;
    loop {
        // Capture: the `systemctl is-active` writes the state to stdout on each
        // probe, and without this the user would see `inactive`/`activating`/`active`
        // trickling down the terminal during the whole boot.
        if node_exec_capture(c, check).map(|(rc, _)| rc).unwrap_or(1) == 0 {
            return Ok(());
        }
        if start.elapsed() >= deadline {
            // Soft deadline: extend ONCE for a node that is still alive (slow
            // under load), fail now for one that has died (stuck).
            if !extended && c.is_live() {
                extended = true;
                deadline = timeout.saturating_mul(2);
                super::output::warn(&super::po::tf(
                    "node '{name}': {what} slow to come up ({secs}s) but the node is alive — \
                     waiting longer (host under load?)",
                    &[
                        ("name", &c.name),
                        ("what", what),
                        ("secs", &timeout.as_secs().to_string()),
                    ],
                ));
                continue;
            }
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    // The timeout used to be the WHOLE message: it named the service that never
    // came up and said nothing about why, so `timeout waiting for containerd`
    // was the only trace of a node whose entrypoint had exited 1 seconds after
    // start. The two things that actually diagnose it are the node's own last
    // lines and whether it is still alive at all — both cheap, both here.
    let alive = c.is_live();
    let tail = node_log_tail(c, 8);
    Err(Error::Invalid(super::po::tf(
        "timeout waiting for {what} on node '{name}' ({secs}s){state}{detail}",
        &[
            ("what", what),
            ("name", &c.name),
            ("secs", &timeout.as_secs().to_string()),
            (
                "state",
                if alive {
                    ""
                } else {
                    " — the node is NOT running (it exited); the wait never had a chance"
                },
            ),
            ("detail", &tail),
        ],
    )))
}

/// The last `n` lines of a node's log, formatted for an error message.
///
/// Empty when there is nothing to show, so a message with no log reads cleanly
/// rather than ending in a dangling header.
fn node_log_tail(c: &Container, n: usize) -> String {
    let path = super::util::state_root()
        .join("containers")
        .join(&c.id)
        .join("log");
    let Ok(txt) = std::fs::read_to_string(&path) else {
        return String::new();
    };
    let lines: Vec<&str> = txt.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return String::new();
    }
    let start = lines.len().saturating_sub(n);
    let body: String = lines[start..]
        .iter()
        .map(|l| format!("\n    {l}"))
        .collect();
    format!("\n  last lines from the node:{body}")
}

/// The join data that the control-plane emits, extracted from
/// `kubeadm token create --print-join-command`.
#[derive(Debug, PartialEq)]
struct JoinInfo {
    endpoint: String,
    token: String,
    ca_hash: String,
}

/// Extracts `(endpoint, token, CA hash)` from the line that `kubeadm token create
/// --print-join-command` returns:
///
/// ```text
/// kubeadm join 10.0.0.2:6443 --token ab.cd --discovery-token-ca-cert-hash sha256:ef…
/// ```
///
/// # Why the line must be taken apart instead of run
///
/// The line is a complete command with positional arguments. Running it **and**
/// adding `--config` to it is what kubeadm refuses:
/// `can not mix '--config' with arguments [discovery-token-ca-cert-hash token]`.
/// Since the rootless node NEEDS its own config, the right path is the opposite:
/// take the data from here and put it INSIDE a `JoinConfiguration`, leaving the
/// `join` with only `--config`. It is what `kind` does.
fn parse_join_command(s: &str) -> Result<JoinInfo> {
    let toks: Vec<&str> = s.split_whitespace().collect();
    let flag = |name: &str| -> Option<String> {
        toks.iter()
            .position(|t| *t == name)
            .and_then(|i| toks.get(i + 1))
            .map(|v| v.to_string())
    };
    // The endpoint is the 1st token after "join" that is not a flag.
    let endpoint = toks
        .iter()
        .position(|t| *t == "join")
        .and_then(|i| toks.get(i + 1))
        .filter(|t| !t.starts_with('-'))
        .map(|t| t.to_string())
        .ok_or_else(|| {
            Error::Invalid(format!(
                "{}: {s:?}",
                super::po::t("could not read the join endpoint")
            ))
        })?;
    let token = flag("--token").ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "join without --token: {s}",
            &[("s", &format!("{s:?}"))],
        ))
    })?;
    let ca_hash = flag("--discovery-token-ca-cert-hash").ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "join without --discovery-token-ca-cert-hash: {s}",
            &[("s", &format!("{s:?}"))],
        ))
    })?;
    Ok(JoinInfo {
        endpoint,
        token,
        ca_hash,
    })
}

/// A worker's `JoinConfiguration`.
///
/// **Only JoinConfiguration, no KubeletConfiguration**: `kubeadm join` pulls the
/// kubelet config from the cluster's `kubelet-config` ConfigMap, which `init` already
/// wrote with `KubeletInUserNamespace` and `failSwapOn: false`. The workers
/// inherit the rootless recipe without repeating it — and repeating it here would only create two
/// sources of truth that diverge.
fn join_config_yaml(j: &JoinInfo) -> String {
    format!(
        "apiVersion: kubeadm.k8s.io/v1beta4\n\
         kind: JoinConfiguration\n\
         discovery:\n  bootstrapToken:\n    apiServerEndpoint: \"{ep}\"\n    token: \"{tok}\"\n    caCertHashes:\n    - \"{hash}\"\n\
         nodeRegistration:\n  criSocket: unix:///run/containerd/containerd.sock\n",
        ep = j.endpoint,
        tok = j.token,
        hash = j.ca_hash,
    )
}

/// A control-plane's `JoinConfiguration` — the worker's, plus the `controlPlane`
/// block that turns a `kubeadm join` into "join AS a control-plane": its own
/// `localAPIEndpoint` (the apiserver this CP will advertise) and the
/// `certificateKey` that decrypts the cluster certs `kubeadm init --upload-certs`
/// stashed in a Secret. Same single-source-of-truth discipline as
/// [`join_config_yaml`] — no KubeletConfiguration here either.
fn cp_join_config_yaml(j: &JoinInfo, cp_ip: &str, cert_key: &str) -> String {
    format!(
        "{base}\
         controlPlane:\n  localAPIEndpoint:\n    advertiseAddress: {ip}\n    bindPort: 6443\n  certificateKey: \"{key}\"\n",
        base = join_config_yaml(j),
        ip = cp_ip,
        key = cert_key,
    )
}

/// The image of the HA control-plane load balancer (a plain HAProxy container, not
/// a `kindest/node`). Pinned; `haproxy.cfg` comes from [`super::lb::build_haproxy_cfg`].
const LB_IMAGE: &str = "haproxy:lts-alpine";

/// The role label of the container [`boot_lb`] starts. It belongs to the cluster
/// and is not a node of it: Kubernetes never lists it (#1784).
const LB_ROLE: &str = "external-load-balancer";

/// Boots the HA load balancer: an HAProxy CONTAINER on the cluster network,
/// TCP-balancing `6443` across the control-planes' IPs, publishing `api_port` to
/// the host (so `kubectl` reaches the cluster through the LB). Returns the running
/// container and its IP on the cluster network — the `controlPlaneEndpoint`.
///
/// The config is written to the cluster's shared dir (the same bind mount the
/// nodes use) and read from there; the entrypoint is overridden to `haproxy` so
/// the image's own launcher is bypassed. `-db` keeps HAProxy in the foreground as
/// the container's PID 1.
fn boot_lb(
    images: &ImageStore,
    store: &Store,
    cfg: &KindCluster,
    cp_ips: &[String],
    api_port: u16,
) -> Result<(Container, String)> {
    super::util::resolve_or_pull(images, LB_IMAGE)?;
    let cfgfile = super::lb::build_haproxy_cfg(cp_ips);
    std::fs::write(cluster_dir(&cfg.name).join("haproxy.cfg"), &cfgfile)?;
    let node = format!("{}-external-load-balancer", cfg.name); // kind's name for it
    container::cmd_run(
        images,
        store,
        RunOpts {
            detach: true,
            name: Some(node.clone()),
            net: cluster_net(&cfg.name),
            volumes: vec![format!(
                "{}:{NODE_SHARED}",
                cluster_dir(&cfg.name).display()
            )],
            ports: vec![format!("{api_port}:6443")],
            restart: "no".to_string(),
            entrypoint: Some(vec!["haproxy".to_string()]),
            command: vec![
                "-f".to_string(),
                format!("{NODE_SHARED}/haproxy.cfg"),
                "-db".to_string(),
            ],
            labels: vec![
                format!("io.x-k8s.kind.role={LB_ROLE}"),
                format!("io.x-k8s.kind.cluster={}", cfg.name),
            ],
            image: LB_IMAGE.to_string(),
            quiet: true,
            ..Default::default()
        },
    )?;
    let c = store
        .list()?
        .into_iter()
        .find(|c| c.name == node)
        .ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "load balancer '{node}' was not registered in the store",
                &[("node", &node)],
            ))
        })?;
    let ip = c.ip.clone().ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "load balancer '{node}' got no IP on the cluster network",
            &[("node", &node)],
        ))
    })?;
    Ok((c, ip))
}

/// The 64-hex certificate key from `kubeadm init --upload-certs` /
/// `kubeadm init phase upload-certs`: the last whitespace token that is 64 hex
/// chars. PURE.
fn extract_cert_key(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .rev()
        .find(|t| t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|s| s.to_string())
}

/// HA path of [`create`]: N control-planes behind an HAProxy container. Mirrors
/// the single-control-plane flow — same rootless kubeadm config, same kindnet
/// CNI, same worker join — with a load balancer as the `controlPlaneEndpoint`,
/// `kubeadm init --upload-certs`, and the other control-planes joining with
/// [`cp_join_config_yaml`].
fn create_ha(images: &ImageStore, store: &Store, cfg: &KindCluster) -> Result<()> {
    super::output::info(&format!(
        "{} \"{}\" (HA, {} control-planes)",
        super::po::t("Creating cluster"),
        cfg.name,
        cfg.control_planes
    ));
    let mut p = super::output::Progress::new();

    if !delonix_linux::cgroup_limits_apply() {
        super::output::warn(super::po::t(
            "rootless without cgroup delegation: the nodes' CPU/memory/PIDs limits are not enforced \
             (namespace/seccomp isolation still holds). For limits, run under \
             `systemd-run --user --scope -p Delegate=yes`.",
        ));
    }
    super::util::silence_cgroup_warning();

    std::fs::create_dir_all(cluster_dir(&cfg.name))?;
    let net = cluster_net(&cfg.name);
    let nstore = delonix_sdn::NetworkStore::open(super::util::state_root())?;
    super::network::ensure_cluster_node_network(&nstore, &net, &cluster_ranges(cfg))?;

    let short_ref = cfg
        .image
        .split('@')
        .next()
        .unwrap_or(&cfg.image)
        .to_string();
    p.step(
        &format!("{} ({short_ref})", super::po::t("Ensuring node image")),
        "🖼",
    );
    super::util::resolve_or_pull(images, &cfg.image)?;
    p.ok();

    let api_port = pick_api_port(store, cfg.api_port, &cfg.name)?;

    // --- boot the N control-plane node containers, leader first ---
    let cp_names: Vec<String> = (1..=cfg.control_planes)
        .map(|i| {
            if i == 1 {
                format!("{}-control-plane", cfg.name)
            } else {
                format!("{}-control-plane{i}", cfg.name)
            }
        })
        .collect();
    p.step(
        &format!(
            "{} {} control-plane(s)",
            super::po::t("Preparing"),
            cfg.control_planes
        ),
        "📦",
    );
    let mut cps: Vec<Container> = Vec::new();
    for name in &cp_names {
        // The CPs do NOT publish the api port — the LB does (and is the endpoint).
        cps.push(boot_node(
            images,
            store,
            cfg,
            name,
            "control-plane",
            Vec::new(),
        )?);
    }
    let cp_ips: Vec<String> = cps
        .iter()
        .map(|c| {
            c.ip.clone().ok_or_else(|| {
                Error::Invalid(super::po::tf(
                    "node '{n}' got no IP on the cluster network",
                    &[("n", &c.name)],
                ))
            })
        })
        .collect::<Result<_>>()?;
    p.ok();

    // --- the load balancer (the stable endpoint) ---
    p.step(super::po::t("Provisioning the HAProxy load balancer"), "⚖️");
    let (_lb, lb_ip) = boot_lb(images, store, cfg, &cp_ips, api_port)?;
    let endpoint = format!("{lb_ip}:6443");
    p.ok();

    // --- kubeadm config on the leader: controlPlaneEndpoint = the LB ---
    p.step(super::po::t("Writing configuration"), "📜");
    let version = kubeadm_version_line(cfg);
    let kubeadm_conf = format!(
        "apiVersion: kubeadm.k8s.io/v1beta4\n\
         kind: InitConfiguration\n\
         localAPIEndpoint:\n  advertiseAddress: {ip}\n  bindPort: 6443\n\
         nodeRegistration:\n  criSocket: unix:///run/containerd/containerd.sock\n\
         ---\n\
         apiVersion: kubeadm.k8s.io/v1beta4\n\
         kind: ClusterConfiguration\n{version}\
         controlPlaneEndpoint: \"{endpoint}\"\n\
         networking:\n  podSubnet: {pods}\n  serviceSubnet: {svcs}\n\
         apiServer:\n  certSANs:\n  - \"127.0.0.1\"\n  - \"localhost\"\n  - \"{lb_ip}\"\n\
         ---\n\
         {kubelet}\
         ---\n\
         apiVersion: kubeproxy.config.k8s.io/v1alpha1\n\
         kind: KubeProxyConfiguration\n\
         conntrack:\n  maxPerCore: 0\n  min: 0\n",
        ip = cp_ips[0],
        pods = cfg.pod_subnet,
        svcs = cfg.service_subnet,
        kubelet = kubelet_config_yaml(),
    );
    std::fs::write(cluster_dir(&cfg.name).join("kubeadm.conf"), &kubeadm_conf)?;
    p.ok();

    // --- init the leader, uploading the certs so the other CPs can pull them ---
    p.step(super::po::t("Starting control-plane (kubeadm init)"), "🕹️");
    let leader = &cps[0];
    node_must(
        leader,
        "kubeadm init",
        &kubeadm_init_script("--upload-certs"),
    )?;
    let (_, up_out) = node_exec_capture(
        leader,
        "KUBECONFIG=/etc/kubernetes/admin.conf kubeadm init phase upload-certs --upload-certs 2>/dev/null",
    )?;
    let cert_key = extract_cert_key(&up_out).ok_or_else(|| {
        Error::Invalid(
            super::po::t(
                "could not read the certificate key from `kubeadm init phase upload-certs`",
            )
            .into(),
        )
    })?;
    p.ok();

    // --- CNI (kindnet), once ---
    if cfg.cni == "default" {
        p.step(super::po::t("Installing CNI (kindnet)"), "🔌");
        node_must(
            leader,
            "CNI",
            &kindnet_apply_script(KINDNET_MANIFEST, &cfg.pod_subnet, CNI_APPLY_ATTEMPTS),
        )?;
        p.ok();
    }

    // --- default StorageClass, once (cluster-scoped, like the CNI) ---
    install_default_storage(leader, &mut p)?;

    // --- the other control-planes join (sequential: etcd membership changes) ---
    node_must(
        leader,
        super::po::t("generate the join command"),
        &format!(
            "KUBECONFIG=/etc/kubernetes/admin.conf kubeadm token create --print-join-command \
             > {NODE_SHARED}/join.sh 2>/dev/null"
        ),
    )?;
    let join_cmd =
        std::fs::read_to_string(cluster_dir(&cfg.name).join("join.sh")).map_err(|e| {
            Error::Invalid(format!("{}: {e}", super::po::t("reading the join command")))
        })?;
    let join = parse_join_command(&join_cmd)?;
    p.step(
        &format!(
            "{} {} control-plane(s)",
            super::po::t("Joining"),
            cfg.control_planes - 1
        ),
        "🎮",
    );
    for i in 1..cps.len() {
        let conf = format!("join-{}.conf", cp_names[i]);
        std::fs::write(
            cluster_dir(&cfg.name).join(&conf),
            cp_join_config_yaml(&join, &cp_ips[i], &cert_key),
        )?;
        node_must(
            &cps[i],
            &super::po::tf("join of control-plane '{n}'", &[("n", &cp_names[i])]),
            &format!(
                "kubeadm join --config {NODE_SHARED}/{conf} \
                 --ignore-preflight-errors=Swap,SystemVerification,FileContent--proc-sys-net-bridge-bridge-nf-call-iptables,Mem,NumCPU"
            ),
        )
        .map_err(|e| explain_join(&cps[i], e))?;
    }
    p.ok();

    // --- workers (parallel), exactly as the single-CP path ---
    if cfg.workers > 0 {
        let join_yaml = join_config_yaml(&join);
        p.step(
            &format!("{} {} worker(s)", super::po::t("Joining"), cfg.workers),
            "🚜",
        );
        let errors: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (1..=cfg.workers)
                .map(|i| {
                    let wnode = worker_name(&cfg.name, i);
                    let join_yaml = &join_yaml;
                    scope.spawn(move || -> Result<()> {
                        let conf = format!("join-{wnode}.conf");
                        std::fs::write(cluster_dir(&cfg.name).join(&conf), join_yaml)?;
                        let w = boot_node(images, store, cfg, &wnode, "worker", Vec::new())?;
                        node_must(
                            &w,
                            &super::po::tf("join of worker '{wnode}'", &[("wnode", &wnode)]),
                            &format!(
                                "kubeadm join --config {NODE_SHARED}/{conf} \
                                 --ignore-preflight-errors=Swap,SystemVerification,FileContent--proc-sys-net-bridge-bridge-nf-call-iptables,Mem,NumCPU"
                            ),
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| match h.join() {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(_) => Some(super::po::t("a worker thread panicked").to_string()),
                })
                .collect()
        });
        if !errors.is_empty() {
            return Err(Error::Invalid(super::po::tf(
                "{n} worker(s) failed:\n  {list}",
                &[
                    ("n", &errors.len().to_string()),
                    ("list", &errors.join("\n  ")),
                ],
            )));
        }
        p.ok();
    } else {
        // CP-only: untaint so workloads schedule (coredns, the user's pods).
        let _ = node_exec(
            leader,
            "KUBECONFIG=/etc/kubernetes/admin.conf kubectl taint nodes --all \
             node-role.kubernetes.io/control-plane- >/dev/null 2>&1",
        );
    }

    // --- wait for every node Ready ---
    let want = cfg.control_planes + cfg.workers;
    p.step(
        &super::po::tf(
            "Waiting for all {n} node(s) to be Ready",
            &[("n", &want.to_string())],
        ),
        "⏳",
    );
    wait_in_node(
        leader,
        &super::po::tf("the {n} node(s) to become Ready", &[("n", &want.to_string())]),
        &format!(
            "[ \"$(KUBECONFIG=/etc/kubernetes/admin.conf kubectl get nodes --no-headers 2>/dev/null | grep -cw Ready)\" = \"{want}\" ]"
        ),
        Duration::from_secs(240 + 60 * u64::from(want)),
    )?;
    p.ok();

    // Cross-node pod traffic leaves each node with the POD's address as source
    // (kindnet routes the cluster CIDR without masquerade); the bridge
    // anti-spoofing drops a source a port was not given. An HA cluster is
    // multi-node by definition, so this is REQUIRED here (same reason the
    // worker path does it) — each node's own PodCIDR is authorised on its port.
    authorise_node_pod_cidrs(store, leader, &cfg.name, &cfg.pod_subnet)?;

    // Export the kubeconfig (host → LB → apiservers) and merge it into ~/.kube/config.
    write_kubeconfig(leader, &cfg.name, api_port)?;
    if cfg.cni == "default" {
        let _ = super::net_profiles_install::write_record(
            &cfg.name,
            &super::net_profiles_install::ProfileRecord {
                cni: "default".to_string(),
                version: "kindnet".to_string(),
                kube_proxy: "iptables".to_string(),
                pod_subnet: cfg.pod_subnet.clone(),
                service_subnet: cfg.service_subnet.clone(),
                ..Default::default()
            },
        );
    }
    super::output::info(&super::po::tf(
        "cluster \"{name}\" ready (HA)",
        &[("name", &cfg.name)],
    ));
    Ok(())
}

/// Invents a cluster name (king + place + suffix), avoiding the ones already used.
///
/// Without this, `create` without `--name` always used "delonix" and collided on the second
/// invocation ("the node 'delonix-control-plane' already exists"), forcing the user
/// to invent names by hand. A readable name is better than a hash: it appears in
/// `cluster ls`, in the nodes and in the kubeconfig — and these are read and spoken.
///
/// Randomness without new dependencies: clock nanos + pid. It is not
/// cryptographic nor does it need to be; what matters is not colliding, and that is
/// guaranteed by the check against the existing names (the space is ~50k
/// combinations, a collision is unlikely and, if it happens, it tries another).
pub(crate) fn random_cluster_name(store: &Store) -> Result<String> {
    let existing: Vec<String> = store
        .list()?
        .iter()
        .filter_map(|c| c.labels.get("io.x-k8s.kind.cluster").cloned())
        .collect();
    super::names::random_name(|n| existing.iter().any(|e| e == n)).ok_or_else(|| {
        Error::Invalid(super::po::t("could not invent a free name — pass `--name`").into())
    })
}

/// Name of worker `i` (1-based), in the `kind` convention: the first is
/// `<cluster>-worker`, the following ones `<cluster>-worker2`, `-worker3`, …
fn worker_name(cluster: &str, i: u32) -> String {
    if i == 1 {
        format!("{cluster}-worker")
    } else {
        format!("{cluster}-worker{i}")
    }
}

/// Name of the cluster network. Each cluster has ITS OWN — like `kind`, which creates
/// one bridge per cluster. It is what lets the nodes see each other: without a shared network
/// a worker never reaches the apiserver (with `--net host -p`, each node is in its
/// own netns with NAT, isolated from the others).
fn cluster_net(name: &str) -> String {
    format!("dlx-{name}")
}

/// The cluster's own address ranges, `(label, cidr)` — what its node network
/// must never be placed on.
fn cluster_ranges(cfg: &KindCluster) -> [(&str, &str); 2] {
    [
        ("pod subnet", cfg.pod_subnet.as_str()),
        ("service subnet", cfg.service_subnet.as_str()),
    ]
}

/// Boots ONE node of the cluster (control-plane or worker) on the shared network.
fn boot_node(
    images: &ImageStore,
    store: &Store,
    cfg: &KindCluster,
    node: &str,
    role: &str,
    publish: Vec<String>,
) -> Result<Container> {
    let limits = delonix_linux::cgroup_limits_apply();
    // No `eprintln` here: the progress is the caller's (see `Progress`), and this is
    // called in PARALLEL by the workers — each one writing its own line would give
    // interleaved output.
    container::cmd_run(
        images,
        store,
        RunOpts {
            detach: true,
            name: Some(node.to_string()),
            // Cluster network: this is what makes the nodes see each other (see `cluster_net`).
            net: cluster_net(&cfg.name),
            // The host<->node bridge (see `cluster_dir`): without this there is no way to put the
            // kubeadm.conf inside nor to bring the join/kubeconfig back out.
            volumes: vec![format!(
                "{}:{NODE_SHARED}",
                cluster_dir(&cfg.name).display()
            )],
            // `/dev/fuse`: the Kind entrypoint picks the
            // `fuse-overlayfs` snapshotter in userns, and without this device the
            // `containerd-fuse-overlayfs` dies in a loop ("fuse: device not
            // found") — containerd cannot extract A SINGLE image and
            // kubeadm fails at preflight with `[ERROR ImagePull]`. Docker's
            // `--privileged` exposes the whole host /dev and brings the
            // fuse for free; our /dev is a tmpfs with a curated list, so
            // it is requested explicitly. It is safe in rootless: on the host
            // /dev/fuse is crw-rw-rw-.
            devices: ["/dev/fuse"]
                .into_iter()
                .filter(|d| std::path::Path::new(d).exists())
                .map(str::to_string)
                .collect(),
            ports: publish,
            privileged: true,
            entrypoint: None,
            rm: false,
            // The node's systemd is PID 1 and already supervises what runs inside.
            restart: "no".to_string(),
            env: Vec::new(),
            labels: vec![
                format!("io.x-k8s.kind.role={role}"),
                format!("io.x-k8s.kind.cluster={}", cfg.name),
            ],
            image: cfg.image.clone(),
            // Asked for only where they can be applied: a create warns about a host
            // without delegation and goes on, and a limit asked for is refused there.
            memory: limits.then(delonix_linux::node_memory_max),
            cpus: limits.then(|| delonix_linux::ELASTIC_CPUS.to_string()),
            pids_limit: limits.then(|| "max".to_string()),
            command: Vec::new(),
            // The progress belongs to `Progress`; the node IDs in the middle were noise.
            quiet: true,
            ..Default::default()
        },
    )?;
    let c = store
        .list()?
        .into_iter()
        .find(|c| c.name == node)
        .ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "node '{node}' was not registered in the store",
                &[("node", node)],
            ))
        })?;
    wait_in_node(
        &c,
        "containerd",
        "systemctl is-active containerd",
        Duration::from_secs(90),
    )?;
    // Before kubeadm: the kubelet reads this directory from its first sync.
    node_must(
        &c,
        "containerd snapshotter",
        &link_fuse_overlayfs_root_script(NODE_CONTAINERD_CONFIG, "/var/lib"),
    )?;
    node_must(&c, "IPv4 forwarding", ENABLE_IP_FORWARD)?;
    Ok(c)
}

/// The `kubeadm init` of a kind node. Its status is the command's own: piped into
/// `tail`, it was `tail`'s, so a refused preflight counted as a control-plane that
/// had started, and the create failed minutes later naming the CNI. [`node_must`]
/// already shows only the last lines. PURE.
fn kubeadm_init_script(extra: &str) -> String {
    format!(
        "kubeadm init --config {NODE_SHARED}/kubeadm.conf {extra} \
         --ignore-preflight-errors=Swap,SystemVerification,\
         FileContent--proc-sys-net-bridge-bridge-nf-call-iptables,Mem,NumCPU 2>&1"
    )
}

/// Turns on IPv4 forwarding in the node's OWN network namespace, and checks it
/// took. A new namespace copies the host's value, so on a host that does not
/// route — a stock Debian, the macOS guest — `kubeadm init` stopped at the
/// preflight `FileContent--proc-sys-net-ipv4-ip_forward` (#1768).
const ENABLE_IP_FORWARD: &str = "echo 1 > /proc/sys/net/ipv4/ip_forward; \
     [ \"$(cat /proc/sys/net/ipv4/ip_forward)\" = 1 ]";

/// containerd's configuration in the kind node image.
const NODE_CONTAINERD_CONFIG: &str = "/etc/containerd/config.toml";

/// In-node script that makes the `imageFs` directory containerd announces exist
/// when the node uses `fuse-overlayfs`. PURE.
///
/// `fuse-overlayfs` is a PROXY plugin: a separate daemon keeps the layers, and
/// the node image runs it over `/var/lib/containerd-fuse-overlayfs`. containerd
/// does not know that path — the proxy exports no `root` — and answers
/// `ImageFsInfo` with the name a built-in snapshotter would use,
/// `io.containerd.snapshotter.v1.fuse-overlayfs`, which nobody creates. The
/// kubelet's `stat` of it failed on every sync, so node-pressure eviction and
/// image GC never ran and `/stats/summary` answered 500 (#1334).
///
/// A symlink and not `proxy_plugins.….exports`: the kubelet's `stat` follows it
/// to the filesystem that holds the layers, containerd needs no restart, and it
/// does not depend on the containerd version of the node image.
///
/// Does nothing on `overlayfs`/`native`, whose directory is containerd's own,
/// nor over an entry that already exists.
fn link_fuse_overlayfs_root_script(config: &str, var_lib: &str) -> String {
    format!(
        "grep -q '^[[:space:]]*snapshotter = \"fuse-overlayfs\"' {config} || exit 0; \
         d={var_lib}/containerd/io.containerd.snapshotter.v1.fuse-overlayfs; \
         [ -e \"$d\" ] || [ -L \"$d\" ] || ln -s {var_lib}/containerd-fuse-overlayfs \"$d\""
    )
}

/// Refuses early when the cgroup controllers a Kubernetes node needs are not
/// delegated.
///
/// The check is cheap and the alternative is expensive and misleading: an image
/// pull, a container start, and a 90-second wait for `containerd` inside a node
/// whose entrypoint already exited 1 with `UserNS: cpu controller needs to be
/// delegated` — a message the operator never sees, because the failure surfaces
/// as a timeout on a different service.
fn preflight_cgroup_controllers() -> Result<()> {
    if !delonix_linux::is_rootless() {
        return Ok(()); // real root owns the whole tree
    }
    let Some(cur) = delonix_linux::current_cgroup_v2() else {
        return Ok(()); // cannot tell — do not block on a guess
    };
    let have: Vec<String> = std::fs::read_to_string(format!("{cur}/cgroup.controllers"))
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();
    if have.is_empty() {
        return Ok(()); // unreadable: same reasoning as above
    }
    // Only `cpu` is fatal. `cpuset`/`io` are missing on plenty of working hosts
    // and the node boots fine without them, so blocking on those would refuse
    // clusters that would have worked.
    if have.iter().any(|c| c == "cpu") {
        return Ok(());
    }
    // The fix below is EXACTLY the manual escape hatch this error used to just
    // print and leave to the operator — do it for them, transparently, instead
    // of making every `cluster create` start with a copy-pasted `systemd-run`
    // prefix. `DELONIX_NO_AUTO_DELEGATE` opts out (scripts/CI that want the
    // plain error instead of a re-exec), and `DELONIX_DELEGATE_ATTEMPTED`
    // guards the one retry: a host where the fresh scope STILL doesn't
    // delegate `cpu` must surface the real error, not loop forever.
    if std::env::var_os("DELONIX_NO_AUTO_DELEGATE").is_none()
        && std::env::var_os("DELONIX_DELEGATE_ATTEMPTED").is_none()
    {
        if let Some(code) = reexec_under_delegated_scope("systemd-run") {
            std::process::exit(code);
        }
    }
    Err(Error::Invalid(super::po::tf(
        "the `cpu` cgroup controller is not delegated to this shell, and a Kubernetes node cannot \
         boot without it (its entrypoint exits with `UserNS: cpu controller needs to be \
         delegated`). Delegated here: {have}.\n\n  Try this first — no root, no reboot:\n    \
         systemd-run --user --scope -p Delegate=yes -- delonix cluster create …\n\n  \
         `delonix system setup` explains it, and only sends you to /etc if that is not enough.",
        &[("have", &have.join(" "))],
    )))
}

/// The inotify instances one node of the default image holds: 36 to 40 in a ready
/// cluster of three control-planes (measured, #1782).
const INOTIFY_PER_NODE: u64 = 40;

/// Refuses a cluster the user's inotify limit cannot hold. Past it the last
/// kubelet restarts in a loop, and minutes later the error names etcd.
fn preflight_inotify(nodes: u32) -> Result<()> {
    let limit = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_instances")
        .ok()
        .and_then(|t| t.trim().parse().ok());
    match limit {
        Some(limit) => check_inotify(limit, inotify_in_use(), nodes),
        None => Ok(()),
    }
}

/// The instances this user's processes hold: the limit is per user, not per process.
fn inotify_in_use() -> u64 {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return 0;
    };
    procs
        .flatten()
        .filter_map(|p| std::fs::read_dir(p.path().join("fd")).ok())
        .flat_map(|fds| fds.flatten())
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .filter(|l| l.as_os_str() == "anon_inode:inotify")
        .count() as u64
}

fn check_inotify(limit: u64, used: u64, nodes: u32) -> Result<()> {
    let need = INOTIFY_PER_NODE * u64::from(nodes);
    if used + need <= limit {
        return Ok(());
    }
    Err(Error::Unavailable(super::po::tf(
        "{nodes} node(s) need about {need} inotify instances and this user has {free} of {limit} \
         left (fs.inotify.max_user_instances). Raise it:\n    \
         sudo sysctl -w fs.inotify.max_user_instances=8192",
        &[
            ("nodes", &nodes.to_string()),
            ("need", &need.to_string()),
            ("free", &limit.saturating_sub(used).to_string()),
            ("limit", &limit.to_string()),
        ],
    )))
}

/// Adds what the node's kubelet says to a join that failed: kubeadm blames etcd
/// for a kubelet that could not start (#1782).
fn explain_join(node: &Container, e: Error) -> Error {
    let kubelet = node_exec_capture(
        node,
        "journalctl -u kubelet --no-pager 2>/dev/null | grep -m1 'too many open files'",
    );
    match kubelet {
        Ok((0, line)) if !line.trim().is_empty() => Error::Unavailable(super::po::tf(
            "{err}\n  the node's kubelet cannot start: too many open files — raise \
             fs.inotify.max_user_instances on this host and create the cluster again",
            &[("err", &e.to_string())],
        )),
        _ => e,
    }
}

/// Re-execs THIS SAME invocation (same argv, unchanged) inside a fresh
/// `systemd-run --user --scope -p Delegate=yes` transient scope — the
/// delegated cgroup a rootless Kubernetes node needs to boot.
///
/// `None` means the wrapper itself couldn't even be tried (no `systemd-run`
/// on this host, or it isn't a systemd system at all): the caller falls
/// through to the normal error unchanged, same as before this existed.
/// `Some(code)` is the re-exec'd process's own exit code, whatever it was —
/// this call's result becomes `create`'s exit, not just this preflight's.
///
/// Spawn-and-wait, not `exec(2)`: matches the re-exec convention already used
/// for entering a netns (`reexec_start`) rather than introducing a second
/// idiom for the same kind of "run myself again, differently housed" step.
///
/// `runner` is `"systemd-run"` in production — a parameter only so the tests
/// below can swap in `/bin/true`/`/bin/false`/a name that doesn't exist,
/// without needing a real systemd user session (or root) to exercise the
/// "wrapper missing" and "exit code propagates" branches.
fn reexec_under_delegated_scope(runner: &str) -> Option<i32> {
    let exe = delonix_node::own_exe().ok()?;
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let status = std::process::Command::new(runner)
        .args(["--user", "--scope", "--quiet", "-p", "Delegate=yes", "--"])
        .arg(&exe)
        .args(&args)
        .env("DELONIX_DELEGATE_ATTEMPTED", "1")
        .status()
        .ok()?;
    Some(status.code().unwrap_or(1))
}

/// Creates the cluster: boots the control-plane node and bootstraps it with `kubeadm`.
pub(crate) fn create(images: &ImageStore, store: &Store, cfg: &KindCluster) -> Result<()> {
    // The name is joined into `<root>/clusters/<name>` and `<name>-kubeconfig.yaml`
    // (and `delete` runs `remove_dir_all` on the former): a `--name ../..` must
    // never get that far.
    super::cluster::check_cluster_name(&cfg.name)?;

    // Fail-fast addressing check, BEFORE the network, the state dir or the
    // ~425 MB image pull — a bad pair left a half-built cluster (orphan network
    // + state) before. The same DX-1704 helper the declarative path uses, so a
    // cluster is refused identically whether it arrives as a manifest, as
    // `cluster create` flags, or as a `kind.x-k8s.io` `--config`. On the kind
    // path the size check always applies: kindnet and a bring-your-own CNI both
    // take their per-node /24 pod range from the controller-manager.
    let pod = super::net_profiles::parse_cidr_field("--pod-subnet", &cfg.pod_subnet)?;
    let service = super::net_profiles::parse_cidr_field("--service-subnet", &cfg.service_subnet)?;
    super::net_profiles::validate_cluster_cidrs(
        pod,
        &cfg.pod_subnet,
        service,
        &cfg.service_subnet,
        cfg.control_planes + cfg.workers,
        true,
    )?;
    // And against the networks this engine already has — the check the kubeadm
    // path always made and kind mode never did. The cluster's own network is
    // left out: `ensure_cluster_node_network` judges it with a message that
    // says what to remove.
    super::net_profiles::check_cidrs_env_overlap(
        pod,
        service,
        &super::cluster::engine_networks(Some(&cluster_net(&cfg.name))),
    )?;

    let node = format!("{}-control-plane", cfg.name); // kind naming convention
    if store.list()?.iter().any(|c| c.name == node) {
        return Err(Error::Invalid(super::po::tf(
            "node '{node}' already exists — use `delonix delete clusters {name}` or another name",
            &[("node", &node), ("name", &cfg.name)],
        )));
    }

    if cfg.control_planes == 0 {
        return Err(Error::Invalid(
            super::po::t("--control-planes must be >= 1").into(),
        ));
    }
    // PREFLIGHT, before pulling ~425 MB and waiting 90 s for a node that cannot
    // boot. `kindest/node`'s entrypoint refuses to start without the `cpu`
    // controller and exits 1 immediately; the only thing the operator saw was
    // `timeout waiting for containerd`, which names a service that never had a
    // chance to run. Reported live on this host, where `system setup` said
    // limits APPLY (they do — `memory` and `pids` were delegated) while `cpu`
    // was not.
    preflight_cgroup_controllers()?;
    preflight_inotify(cfg.control_planes + cfg.workers)?;
    // From here on, a `cluster ls` that finds a node without `admin.conf` must
    // tell a create still on its way from one that died: this file says which.
    let had_state = cluster_dir(&cfg.name).exists();
    let _in_progress = CreateInProgress::mark(&cfg.name)?;
    let created = if cfg.control_planes > 1 {
        // HA: several control-planes behind a stable endpoint. Delonix now
        // provisions that endpoint — an HAProxy CONTAINER on the cluster network,
        // TCP-balancing 6443 across the control-planes (what `kind` does with
        // `kindest/haproxy`) — so `controlPlaneEndpoint` points at the LB, not at
        // one CP. See `create_ha`.
        create_ha(images, store, cfg)
    } else {
        create_single(images, store, cfg, node)
    };
    if created.is_err() {
        if cfg.retain {
            super::output::warn(&super::po::tf(
                "the nodes were kept (--retain) — `delonix delete clusters {name}` removes them",
                &[("name", &cfg.name)],
            ));
        } else {
            discard_failed_create(images, store, &cfg.name, had_state);
        }
    }
    created
}

/// Takes down what a failed `cluster create` left: nodes that belong to no
/// working cluster kept their ports, memory and name, so the retry was refused
/// with «node already exists». Best-effort — the create's own error is the one to
/// report. `had_state`: the directory was there before this create, and may be
/// another cluster's (a `mode: vm` one keeps its SSH key in it), so it stays.
fn discard_failed_create(images: &ImageStore, store: &Store, name: &str, had_state: bool) {
    for n in nodes_of(store, name).unwrap_or_default() {
        if let Err(e) = container::remove_container(images, store, &n, true) {
            super::output::warn(&super::po::tf(
                "could not remove node '{node}' of the failed create: {err}",
                &[("node", &n.name), ("err", &e.to_string())],
            ));
        }
    }
    if cluster_network_exists(name) {
        remove_cluster_network(name);
    }
    if !had_state {
        let _ = std::fs::remove_dir_all(cluster_dir(name));
    }
}

/// The single-control-plane path of [`create`].
fn create_single(
    images: &ImageStore,
    store: &Store,
    cfg: &KindCluster,
    node: String,
) -> Result<()> {
    super::output::info(&format!(
        "{} \"{}\"",
        super::po::t("Creating cluster"),
        cfg.name
    ));
    let mut p = super::output::Progress::new();

    // Each node boots via a re-exec (its own process) and, in rootless without
    // cgroup delegation, each one would print the same 7-line warning block —
    // 4× in a 4-node cluster, in the middle of the progress. It is warned ONCE here (with the
    // same test the engine does, `cgroup_limits_apply`) and ALL the
    // nodes are silenced via env — inherited by the whole re-exec chain.
    if !delonix_linux::cgroup_limits_apply() {
        super::output::warn(
            super::po::t("rootless without cgroup delegation: the nodes' CPU/memory/PIDs limits are not enforced \
                 (namespace/seccomp isolation still holds). For limits, run under \
                 `systemd-run --user --scope -p Delegate=yes`."),
        );
    }
    super::util::silence_cgroup_warning();

    // The shared dir must exist BEFORE the 1st node (it is the bind mount target).
    std::fs::create_dir_all(cluster_dir(&cfg.name))?;
    // The cluster network: the nodes must all be born on it.
    let net = cluster_net(&cfg.name);
    let nstore = delonix_sdn::NetworkStore::open(super::util::state_root())?;
    // Through `netops::create_bridge` (and not `infra::network_create`) because
    // there are TWO coordinated stores: the declarative registry + the holder's
    // physical plan, with the same prefix. Only the physical one left `run --net`
    // refusing with "no such container: network <x>" — caught while testing
    // multi-node. And never on the cluster's own pod/service ranges.
    super::network::ensure_cluster_node_network(&nstore, &net, &cluster_ranges(cfg))?;

    // The node image is ensured ONCE, here, before any parallelism.
    // If missing, it is pulled; if already in the store, it is reused (the `resolve` accepts
    // the digest-pinned reference). **This is not cosmetic**: the workers
    // boot in parallel and, without this step, N threads would call
    // `resolve_or_pull` at the same time and pull the SAME image N times.
    let short_ref = cfg
        .image
        .split('@')
        .next()
        .unwrap_or(&cfg.image)
        .to_string();
    p.step(
        &format!("{} ({short_ref})", super::po::t("Ensuring node image")),
        "🖼",
    );
    super::util::resolve_or_pull(images, &cfg.image)?;
    p.ok();

    // Resolve the port BEFORE booting the node: a 2nd cluster should not blow up
    // just because 6443 is taken.
    let api_port = pick_api_port(store, cfg.api_port, &cfg.name)?;
    p.step(
        &format!("{} ({})", super::po::t("Preparing nodes"), 1 + cfg.workers),
        "📦",
    );
    let c = boot_node(
        images,
        store,
        cfg,
        &node,
        "control-plane",
        vec![format!("{api_port}:6443")],
    )?;
    p.ok();
    // The node's REAL IP on the cluster network. With `--net host -p` it was the slirp's
    // (10.0.2.100, the same on every node and unreachable from outside it); on a shared
    // network each node has its own — and it is this one that the apiserver advertises and the
    // workers use in the `join`.
    let cp_ip = c.ip.clone().ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "node '{node}' got no IP on network '{net}'",
            &[("node", &node), ("net", &net)],
        ))
    })?;

    // --- kubeadm config: EVERYTHING rootless needs, in a single pass ---
    //
    // One could run `kubeadm init` with flags and patch afterwards, but that
    // forces init to FAIL first (it waits 4min for a kubelet that
    // never becomes ready without the feature gate) and then run the phases by hand.
    // A config file carries the 3 tweaks BEFORE the kubelet boots —
    // a single pass, no patches. It is also what `kind` does (/kind/kubeadm.conf).
    p.step(super::po::t("Writing configuration"), "📜");
    let version = kubeadm_version_line(cfg);
    let kubeadm_conf = format!(
        "apiVersion: kubeadm.k8s.io/v1beta4\n\
         kind: InitConfiguration\n\
         localAPIEndpoint:\n  advertiseAddress: {ip}\n  bindPort: 6443\n\
         nodeRegistration:\n  criSocket: unix:///run/containerd/containerd.sock\n\
         ---\n\
         apiVersion: kubeadm.k8s.io/v1beta4\n\
         kind: ClusterConfiguration\n{version}\
         networking:\n  podSubnet: {pods}\n  serviceSubnet: {svcs}\n\
         apiServer:\n  certSANs:\n\
         \x20 # The exported kubeconfig points at 127.0.0.1:<published port> — the\n\
         \x20 # apiserver only listens on the slirp IP (10.0.2.100), which does not\n\
         \x20 # exist out here. Without these SANs the HOST's `kubectl` blows up with\n\
         \x20 # `x509: certificate is valid for 10.0.2.100, not 127.0.0.1`.\n\
         \x20 - \"127.0.0.1\"\n  - \"localhost\"\n\
         ---\n\
         {kubelet}\
         ---\n\
         apiVersion: kubeproxy.config.k8s.io/v1alpha1\n\
         kind: KubeProxyConfiguration\n\
         conntrack:\n  # nf_conntrack_max is a GLOBAL sysctl: not writable from a userns.\n  maxPerCore: 0\n  min: 0\n",
        ip = cp_ip,
        pods = cfg.pod_subnet,
        svcs = cfg.service_subnet,
        kubelet = kubelet_config_yaml(),
    );
    std::fs::write(cluster_dir(&cfg.name).join("kubeadm.conf"), &kubeadm_conf)?;
    p.ok();

    // `kubeadm init` pulls the control-plane images in here — it is the slowest
    // step of all.
    p.step(super::po::t("Starting control-plane"), "🕹️");
    node_must(&c, "kubeadm init", &kubeadm_init_script(""))?;

    p.ok();

    // --- CNI (otherwise the node stays NotReady forever) ---
    if cfg.cni == "default" {
        p.step(super::po::t("Installing CNI (kindnet)"), "🔌");
        node_must(
            &c,
            "CNI",
            &kindnet_apply_script(KINDNET_MANIFEST, &cfg.pod_subnet, CNI_APPLY_ATTEMPTS),
        )?;
        p.ok();
    }

    // --- default StorageClass (otherwise every unnamed PVC stays Pending) ---
    install_default_storage(&c, &mut p)?;

    // Single node: without removing the taint, nothing user (not even coredns) schedules.
    // With workers, the taint STAYS — that is what they exist for (it is what kind does).
    if cfg.workers == 0 {
        let _ = node_exec(
            &c,
            "KUBECONFIG=/etc/kubernetes/admin.conf kubectl taint nodes --all \
         node-role.kubernetes.io/control-plane- >/dev/null 2>&1",
        );
    }

    p.step(super::po::t("Waiting for control-plane to be Ready"), "⏳");
    wait_in_node(
        &c,
        super::po::t("the control-plane to become Ready"),
        "KUBECONFIG=/etc/kubernetes/admin.conf kubectl get nodes --no-headers 2>/dev/null | grep -qw Ready",
        Duration::from_secs(180),
    )?;

    p.ok();

    // --- workers: they join via the cluster network (see `cluster_net`) ---
    if cfg.workers > 0 {
        // The `join` token is valid for 24h and comes from the control-plane. `--print-join-command`
        // returns the whole line (token + CA hash) — we do not build it by hand.
        // The CP writes the join into the SHARED dir — and the host reads it from there. Reading from
        // the rootfs would not work (see `cluster_dir`).
        node_must(
            &c,
            super::po::t("generate the join command"),
            &format!(
                "KUBECONFIG=/etc/kubernetes/admin.conf kubeadm token create --print-join-command \
                 > {NODE_SHARED}/join.sh 2>/dev/null"
            ),
        )?;
        let join_cmd =
            std::fs::read_to_string(cluster_dir(&cfg.name).join("join.sh")).map_err(|e| {
                Error::Invalid(format!("{}: {e}", super::po::t("reading the join command")))
            })?;
        // Take the line apart into (endpoint, token, hash) and write a
        // `JoinConfiguration` — see `parse_join_command` for why: running the
        // line AND passing `--config` is what kubeadm refuses with
        // "can not mix '--config' with arguments [...]", and that was what made
        // ALL the workers fail the join silently (the `cluster create`
        // carried on and only blew up at the end, with a "timeout waiting for workers
        // Ready" that said nothing about the cause).
        let join = parse_join_command(&join_cmd)?;
        let join_yaml = join_config_yaml(&join);

        p.step(
            &format!("{} {} worker(s)", super::po::t("Joining"), cfg.workers),
            "🚜",
        );
        // In PARALLEL: each worker is independent (boots, joins, done) and
        // in series the time added up. Each thread writes ITS OWN
        // `join-<node>.conf` — a shared file would be a race.
        let errors: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (1..=cfg.workers)
                .map(|i| {
                    let wnode = worker_name(&cfg.name, i);
                    let join_yaml = &join_yaml;
                    scope.spawn(move || -> Result<()> {
                        let conf = format!("join-{wnode}.conf");
                        std::fs::write(cluster_dir(&cfg.name).join(&conf), join_yaml)?;
                        let w = boot_node(images, store, cfg, &wnode, "worker", Vec::new())?;
                        node_must(
                            &w,
                            &super::po::tf("join of worker '{wnode}'", &[("wnode", &wnode)]),
                            &format!(
                                "kubeadm join --config {NODE_SHARED}/{conf} \
                                 --ignore-preflight-errors=Swap,SystemVerification,FileContent--proc-sys-net-bridge-bridge-nf-call-iptables,Mem,NumCPU"
                            ),
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| match h.join() {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    // A panic in a thread cannot pass for "worker ok".
                    Err(_) => Some(super::po::t("a worker thread panicked").to_string()),
                })
                .collect()
        });
        if !errors.is_empty() {
            return Err(Error::Invalid(super::po::tf(
                "{n} worker(s) failed:\n  {list}",
                &[
                    ("n", &errors.len().to_string()),
                    ("list", &errors.join("\n  ")),
                ],
            )));
        }

        // Only now do we wait: the joins already returned OK, this is each one's
        // kubelet registering. The timeout scales with the number of workers — 3 nodes
        // pulling images at the same time take longer than 1.
        let wait = Duration::from_secs(180 + 60 * u64::from(cfg.workers));
        wait_in_node(
            &c,
            &super::po::tf(
                "the {n} worker(s) to become Ready",
                &[("n", &cfg.workers.to_string())],
            ),
            &format!(
                "[ \"$(KUBECONFIG=/etc/kubernetes/admin.conf kubectl get nodes --no-headers 2>/dev/null | grep -cw Ready)\" = \"{}\" ]",
                cfg.workers + 1
            ),
            wait,
        )?;
        // Pod traffic between nodes leaves each node with the POD's address as its
        // source (kindnet routes the cluster CIDR without masquerade), and the
        // bridge anti-spoofing table drops any source a port was not given. Each
        // node gets its own PodCIDR on its own interface — never the cluster's.
        authorise_node_pod_cidrs(store, &c, &cfg.name, &cfg.pod_subnet)?;
        p.ok();
    }

    write_kubeconfig(&c, &cfg.name, api_port)?;

    // Record the DESIRED pod network, exactly as the vm/ssh install path does
    // (see `net_profiles_install::write_record` at the end of the pod-network
    // install). Without this, `cluster network status` reads no record for a
    // kind cluster and reports `desired unknown` for the common case — created
    // by THIS engine, moments ago — and the DX-6703/DX-6704 drift checks can
    // never fire, because both require a non-empty desired. kindnet ships in
    // the node image rather than being fetched, so there is no artefact digest,
    // dataplane or managed MTU to record; the fields left at their defaults are
    // skipped by the status display. `cni: none` records nothing on purpose:
    // the operator means to apply their own, so an absent agent is not drift.
    if cfg.cni == "default" {
        let _ = super::net_profiles_install::write_record(
            &cfg.name,
            &super::net_profiles_install::ProfileRecord {
                cni: "default".to_string(),
                version: "kindnet".to_string(),
                kube_proxy: "iptables".to_string(),
                pod_subnet: cfg.pod_subnet.clone(),
                service_subnet: cfg.service_subnet.clone(),
                ..Default::default()
            },
        );
    }

    // Install the context into the user's kubeconfig — without this the cluster only
    // exists for whoever passes `--kubeconfig <file>` by hand, and it does not appear in
    // `kubectl config get-contexts`. It is what `kind` does at the end.
    let ctx = context_name(&cfg.name);
    match install_kubecontext(&cfg.name) {
        Ok(path) => {
            p.step(
                &format!("{} \"{ctx}\"", super::po::t("Setting kubectl context to")),
                "📇",
            );
            p.ok();
            let _ = path;
        }
        // Not a reason to fail the cluster: it IS up and its own kubeconfig
        // works. Say what went wrong and how to use it anyway.
        Err(e) => {
            let e = e.to_string();
            super::output::warn(&super::po::tf(
                "could not install the context into ~/.kube/config: {e}",
                &[("e", &e)],
            ));
            let path = kubeconfig_path(&cfg.name).display().to_string();
            eprintln!(
                "   {}",
                super::output::dim(&super::po::tf(
                    "use: kubectl --kubeconfig {path} get nodes",
                    &[("path", &path)],
                ))
            );
        }
    }
    drop(p);

    println!();
    println!("{}", super::po::t("You can now use your cluster:"));
    println!();
    println!(
        "  {}",
        super::output::bold(&format!("delonix cluster --name {} get nodes", cfg.name))
    );
    println!(
        "  {}",
        super::output::bold(&format!("kubectl cluster-info --context {ctx}"))
    );
    println!();
    Ok(())
}

/// The context/cluster/user name in the kubeconfig. `kind` uses
/// `kind-<name>`; the prefix says whose the cluster is and avoids colliding with a
/// real context with the same name.
fn context_name(cluster: &str) -> String {
    format!("delonix-{cluster}")
}

/// Path of the user's kubeconfig (`$KUBECONFIG` with ONLY ONE file, otherwise
/// the default).
///
/// With `$KUBECONFIG` listing SEVERAL files (`a:b:c`), kubectl merges them and
/// writes into the first — replicating that precedence here was easy to get wrong and
/// silently destructive. In that case we do not guess: we use the default.
fn user_kubeconfig_path() -> Option<std::path::PathBuf> {
    if let Some(kc) = std::env::var_os("KUBECONFIG") {
        let s = kc.to_string_lossy().to_string();
        if s.is_empty() {
            return home_kubeconfig();
        }
        if s.contains(':') {
            return home_kubeconfig();
        }
        return Some(std::path::PathBuf::from(s));
    }
    home_kubeconfig()
}

fn home_kubeconfig() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".kube").join("config"))
}

/// Merges the cluster's kubeconfig into the user's, with the entries renamed
/// to `delonix-<cluster>`, and makes it the current context.
///
/// **Not destructive**: reads what is there, replaces only the entries with OUR
/// name (a repeated `cluster create` updates instead of duplicating) and keeps
/// everything else. Writes to `.tmp` + `rename` — a crash midway does not leave the
/// user without `~/.kube/config`, which would be serious damage.
/// The `clusters[]`/`users[]` entries a kind cluster's kubeconfig contributes
/// to the operator's, renamed to `name`: the first of each list, reduced to the
/// fields kubeadm's `admin.conf` carries — the same rule the kubeadm path
/// applies (`cluster::safe_*_entry`). The file comes out of the node container,
/// and an `exec:` user or `insecure-skip-tls-verify` written there by anything
/// running in it would otherwise land in the operator's own kubeconfig and run
/// on their next `kubectl` (2026-12-02 production review).
fn kind_context_entries(
    new_cfg: &serde_yaml::Value,
    name: &str,
) -> Result<(serde_yaml::Value, serde_yaml::Value)> {
    use serde_yaml::Value;
    let pick =
        |v: &Value, key: &str| -> Option<Value> { v.get(key)?.as_sequence()?.first().cloned() };
    let raw_cl = pick(new_cfg, "clusters")
        .ok_or_else(|| Error::Invalid(super::po::t("kubeconfig has no clusters").into()))?;
    let raw_us = pick(new_cfg, "users")
        .ok_or_else(|| Error::Invalid(super::po::t("kubeconfig has no users").into()))?;
    Ok((
        super::cluster::safe_cluster_entry(name, &raw_cl),
        super::cluster::safe_user_entry(name, &raw_us),
    ))
}

fn install_kubecontext(cluster: &str) -> Result<std::path::PathBuf> {
    use serde_yaml::Value;
    let name = context_name(cluster);
    let src = kubeconfig_path(cluster);
    let raw = std::fs::read_to_string(&src).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf("reading {path}", &[("path", &src.display().to_string())])
        ))
    })?;
    let new_cfg: Value = serde_yaml::from_str(&raw).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::t("invalid cluster kubeconfig")
        ))
    })?;

    let dest = user_kubeconfig_path()
        .ok_or_else(|| Error::Invalid(super::po::t("no $HOME nor $KUBECONFIG").into()))?;
    let mut cfg: Value = match std::fs::read_to_string(&dest) {
        Ok(t) if !t.trim().is_empty() => serde_yaml::from_str(&t).map_err(|e| {
            Error::Invalid(format!(
                "{}: {e}",
                super::po::tf(
                    "existing {path} is not valid YAML",
                    &[("path", &dest.display().to_string())],
                )
            ))
        })?,
        // Does not exist (or is empty): start a kubeconfig from scratch.
        _ => serde_yaml::from_str(
            "apiVersion: v1\nkind: Config\nclusters: []\nusers: []\ncontexts: []\n",
        )
        .unwrap(),
    };

    let (cl, us) = kind_context_entries(&new_cfg, &name)?;
    let ctx: Value = serde_yaml::from_str(&format!(
        "name: {name}\ncontext:\n  cluster: {name}\n  user: {name}\n"
    ))
    .map_err(|e| Error::Invalid(e.to_string()))?;

    // Replace the entry with our name, if it is already there; otherwise append it.
    let upsert = |cfg: &mut Value, key: &str, item: Value| {
        let seq = cfg
            .as_mapping_mut()
            .unwrap()
            .entry(key.into())
            .or_insert_with(|| Value::Sequence(vec![]));
        if !seq.is_sequence() {
            *seq = Value::Sequence(vec![]);
        }
        let s = seq.as_sequence_mut().unwrap();
        let item_name = item.get("name").cloned();
        if let Some(pos) = s.iter().position(|e| e.get("name") == item_name.as_ref()) {
            s[pos] = item;
        } else {
            s.push(item);
        }
    };
    upsert(&mut cfg, "clusters", cl);
    upsert(&mut cfg, "users", us);
    upsert(&mut cfg, "contexts", ctx);
    if let Some(m) = cfg.as_mapping_mut() {
        m.insert("current-context".into(), name.clone().into());
        m.entry("apiVersion".into()).or_insert_with(|| "v1".into());
        m.entry("kind".into()).or_insert_with(|| "Config".into());
    }

    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let out = serde_yaml::to_string(&cfg).map_err(|e| Error::Invalid(e.to_string()))?;
    // 0600 FROM CREATION: the kubeconfig carries the cluster's admin
    // credentials. A plain write left them at the umask's mode until the chmod
    // after it, and a fixed `.delonix.tmp` name beside it was followable.
    delonix_state::write_atomic_mode(&dest, out.as_bytes(), Some(0o600))?;
    Ok(dest)
}

pub(crate) fn kubeconfig_path(name: &str) -> std::path::PathBuf {
    super::util::state_root()
        .join("clusters")
        .join(format!("{name}-kubeconfig.yaml"))
}

/// Brings the node's `admin.conf` to the host, with the address rewritten to the
/// published port (inside the node it points to the slirp IP, which does not exist out here).
fn write_kubeconfig(c: &Container, name: &str, api_port: u16) -> Result<()> {
    let path = kubeconfig_path(name);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // The node writes into the SHARED dir; the host reads from there (see `cluster_dir`).
    node_must(
        c,
        super::po::t("export the kubeconfig"),
        &format!(
            "sed 's|server: https://.*:6443|server: https://127.0.0.1:{api_port}|' \
             /etc/kubernetes/admin.conf > {NODE_SHARED}/kubeconfig.yaml"
        ),
    )?;
    let src = cluster_dir(name).join("kubeconfig.yaml");
    let data = std::fs::read(&src).map_err(|e| {
        Error::Invalid(format!(
            "{} ({}): {e}",
            super::po::t("reading the node kubeconfig"),
            src.display()
        ))
    })?;
    // 0600 from creation (it is cluster-admin), and the node's copy in the
    // shared directory goes: it was written with the node's umask.
    delonix_state::write_atomic_mode(&path, &data, Some(0o600))?;
    let _ = std::fs::remove_file(&src);
    eprintln!("kubeconfig: {}", path.display()); // universal label
    Ok(())
}

/// The nodes of a kind-mode cluster, from the `io.x-k8s.kind.cluster` label (the
/// single source of truth — see [`list`]). With `name: None`, resolves the ONLY
/// existing cluster; 0 or several is an error naming the alternatives, never a
/// blind pick (same rule as `resolve_vm_image` in `cluster.rs`).
fn cluster_nodes(store: &Store, name: Option<&str>) -> Result<(String, Vec<Container>)> {
    use std::collections::BTreeMap;
    let mut by_cluster: BTreeMap<String, Vec<Container>> = BTreeMap::new();
    for mut c in store.list()? {
        let Some(n) = c.labels.get("io.x-k8s.kind.cluster").cloned() else {
            continue;
        };
        delonix_linux::reconcile_status(&mut c);
        by_cluster.entry(n).or_default().push(c);
    }
    match name {
        Some(n) => {
            let nodes = by_cluster.remove(n).ok_or_else(|| unresolved(n))?;
            Ok((n.to_string(), nodes))
        }
        None if by_cluster.len() == 1 => Ok(by_cluster.into_iter().next().unwrap()),
        None if by_cluster.is_empty() => Err(Error::Invalid(
            super::po::t("no kind-mode cluster — create one with `delonix cluster create`")
                .to_string(),
        )),
        None => {
            let names: Vec<String> = by_cluster.into_keys().collect();
            Err(Error::Invalid(super::po::tf(
                "several clusters ({names}) — say which one",
                &[("names", &names.join(", "))],
            )))
        }
    }
}

/// The kind-mode nodes labelled for `name`, WITHOUT the 0/1/many resolution
/// [`cluster_nodes`] does for an omitted one. An empty vector is an answer
/// here, not an error: the callers that reach for this one (`delete`,
/// `destroy`, `prune`) each have something different to say about a cluster
/// that has no nodes, and only they know which.
pub(crate) fn nodes_of(store: &Store, name: &str) -> Result<Vec<Container>> {
    Ok(store
        .list()?
        .into_iter()
        .filter(|c| c.labels.get("io.x-k8s.kind.cluster").map(String::as_str) == Some(name))
        .map(|mut c| {
            delonix_linux::reconcile_status(&mut c);
            c
        })
        .collect())
}

/// What `<root>/clusters` still holds for one cluster: the state directory
/// (`kubeadm.conf`, the exported `kubeconfig.yaml`, and for a `mode: vm`
/// cluster the SSH key `cluster kubeadm` generated) and the kubeconfig
/// exported beside it. Both are absent for a cluster that never existed, and
/// both OUTLIVE one whose nodes went away by another route — which is the
/// whole reason `prune` exists, and the reason a name has to be resolvable
/// against this and not only against containers.
struct Leftovers {
    dir: Option<std::path::PathBuf>,
    kubeconfig: Option<std::path::PathBuf>,
}

impl Leftovers {
    fn any(&self) -> bool {
        self.dir.is_some() || self.kubeconfig.is_some()
    }

    /// The paths that are actually there, so a message can name them instead
    /// of asserting that state exists somewhere the reader has to guess.
    fn paths(&self) -> Vec<String> {
        self.dir
            .iter()
            .chain(self.kubeconfig.iter())
            .map(|p| p.display().to_string())
            .collect()
    }
}

fn leftovers_in(root: &std::path::Path, name: &str) -> Leftovers {
    let dir = root.join("clusters").join(name);
    let kubeconfig = root
        .join("clusters")
        .join(format!("{name}-kubeconfig.yaml"));
    Leftovers {
        dir: dir.is_dir().then_some(dir),
        kubeconfig: kubeconfig.is_file().then_some(kubeconfig),
    }
}

fn leftovers(name: &str) -> Leftovers {
    leftovers_in(&super::util::state_root(), name)
}

/// How many VMs of a cluster named `name` this host still has — by the same
/// predicate `cluster destroy` resolves a VM cluster with
/// (`cluster::is_cluster_vm`), which covers the `-lb` and `-etcd<N>` nodes
/// that [`vm_clusters`]'s control-plane/worker convention deliberately does
/// not. A host with no VM backend at all has none, which is an answer and
/// not a failure.
fn vm_node_count(name: &str) -> usize {
    delonix_vm::list(&super::util::state_root())
        .map(|vms| {
            vms.iter()
                .filter(|v| super::cluster::is_cluster_vm(&v.name, name))
                .count()
        })
        .unwrap_or(0)
}

/// Why `name` did not resolve to kind-mode nodes — three answers that the one
/// `no such cluster kind '<name>'` used to flatten into a sentence that was
/// wrong for two of them.
///
/// Lived through on 2026-10-15: every container on the host had been removed
/// out of band, and `cluster health lab` — a `mode: vm` cluster — answered
/// `no such cluster kind 'lab'`, which reads as if `kind` described the
/// cluster's own MODE. Ten cluster state directories were sitting in
/// `<root>/clusters` at the time, so "no such cluster" was not true either:
/// what was gone were the nodes, and the state the operator then had to
/// `rm -rf` by hand was right there.
fn unresolved(name: &str) -> Error {
    let vms = vm_node_count(name);
    if vms > 0 {
        return Error::Invalid(super::po::tf(
            "cluster '{name}' is VM-provisioned ({n} VM(s) — see `delonix vm ls`); this command \
             serves kind-mode clusters only, whose nodes are containers",
            &[("name", name), ("n", &vms.to_string())],
        ));
    }
    let left = leftovers(name);
    if left.any() {
        return Error::Invalid(super::po::tf(
            "cluster '{name}' has no nodes left — its state is still on disk ({paths}). Collect \
             it with `delonix cluster prune {name}`",
            &[("name", name), ("paths", &left.paths().join(", "))],
        ));
    }
    Error::NotFound(super::po::tf(
        "kind-mode cluster '{name}'",
        &[("name", name)],
    ))
}

/// The snapshotter configured in the node's containerd (`fuse-overlayfs` in a
/// rootless kind node, `overlayfs` under real root).
///
/// **Why this has to be read and passed explicitly:** `ctr images import` does
/// NOT use the CRI plugin's snapshotter — it uses containerd's global default
/// (`overlayfs`), which cannot mount inside a rootless userns. Reported live:
/// the import failed with `failed to mount ... fstype: overlay ... invalid
/// argument` on a node whose config says `snapshotter = "fuse-overlayfs"`.
/// Real `kind` passes `--snapshotter` for the same reason.
///
/// `None` (config unreadable/absent) leaves containerd's default in place rather
/// than guessing a snapshotter the node may not have compiled in.
fn node_snapshotter(c: &Container) -> Option<String> {
    let (code, out) = node_exec_capture(
        c,
        "awk -F'\"' '/snapshotter = /{print $2; exit}' /etc/containerd/config.toml",
    )
    .ok()?;
    let s = out.trim().to_string();
    (code == 0 && !s.is_empty() && s.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-'))
        .then_some(s)
}

/// The FULLY-QUALIFIED reference containerd must register the image under.
///
/// **Found live:** importing under the short name (`nginx:alpine`, as the user
/// types it and as `ctr images ls` then shows it) makes the kubelet report
/// `ErrImageNeverPull` for a pod requesting that very image — the CRI resolves
/// the docker-normalized form (`docker.io/library/nginx:alpine`) and finds
/// nothing. Real `kind` never hits this because it feeds `ctr` the name docker
/// already normalized. PURE.
///
/// Only the docker default is applied: a reference that already names a registry
/// (a first segment with a `.` or `:`, or `localhost`) is left ALONE — rewriting
/// `10.232.67.14:5000/app:1` would point the node at the wrong place entirely.
/// The name `cluster load` registers in the node for the argument `arg`, which
/// resolved to `image` (#1099). A `name:tag` (pinned or not) is the name the
/// manifests use, so it is kept. An id or a `name@sha256:…` names no tag:
/// registering it built `docker.io/library/<id>:latest`, a name no manifest can
/// say. Then the image's own tag is used when it has exactly one, and the load
/// is refused, naming them, when it has several or none.
fn load_ref_name(arg: &str, image: &delonix_oci::image::Image) -> Result<String> {
    use delonix_oci::image::tag_without_digest;
    let named = tag_without_digest(arg);
    let names_a_tag = !named.contains('@')
        && image
            .repo_tags
            .iter()
            .any(|t| containerd_ref(tag_without_digest(t)) == containerd_ref(named));
    if names_a_tag {
        return Ok(containerd_ref(named));
    }
    let mut tags: Vec<String> = image
        .repo_tags
        .iter()
        .map(|t| tag_without_digest(t))
        .filter(|t| !t.contains('@'))
        .map(containerd_ref)
        .collect();
    tags.sort();
    tags.dedup();
    match tags.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(Error::Invalid(super::po::tf(
            "cluster load {arg}: the image has no name:tag, and a node can only be given one a manifest can say — tag it first (`delonix image tag {arg} <name>:<tag>`)",
            &[("arg", arg)],
        ).to_string())),
        _ => Err(Error::Invalid(super::po::tf(
            "cluster load {arg}: the image carries several tags ({tags}) — load it by the one your manifests use",
            &[("arg", arg), ("tags", &tags.join(", "))],
        ).to_string())),
    }
}

fn containerd_ref(reference: &str) -> String {
    let tagged = delonix_oci::image::normalise_tag(reference);
    let first = tagged.split('/').next().unwrap_or("");
    let has_registry = tagged.contains('/')
        && (first.contains('.') || first.contains(':') || first == "localhost");
    if has_registry {
        return tagged;
    }
    if tagged.contains('/') {
        // `myorg/app:1` → Docker Hub, but NOT the `library/` namespace.
        format!("docker.io/{tagged}")
    } else {
        format!("docker.io/library/{tagged}")
    }
}

/// Does this node's `ctr` accept `--local` on `images import`?
///
/// **Why it matters:** containerd 2.x routes `ctr images import` through the
/// **transfer service** by default, and that path refuses to unpack unless the
/// daemon has unpack platforms configured — reported live as `unable to
/// initialize unpacker: no unpack platforms defined`, with the exact same
/// archive, snapshotter and `--platform` that succeed via `--local` (the
/// classic client-side import). The flag does not exist on containerd 1.6, so it
/// is probed rather than assumed: passing an unknown flag would turn a working
/// import into a parse error.
fn node_ctr_supports_local(c: &Container) -> bool {
    node_exec_capture(c, "ctr images import --help 2>&1 | grep -q -- '--local'")
        .map(|(code, _)| code == 0)
        .unwrap_or(false)
}

/// `cluster load <IMAGE>...` — the equivalent of `kind load docker-image`:
/// imports images from the LOCAL store straight into every node's containerd,
/// **with no registry in between**.
///
/// # Why this is the right shape for this engine
///
/// The real `kind load` shells out to `docker save` and pipes it into the node.
/// Here both halves are already ours: [`delonix_oci::write_oci_archive`] packs
/// the store's blobs verbatim, and the nodes already bind-mount
/// [`cluster_dir`] at [`NODE_SHARED`] (the channel `cluster create` uses for
/// `kubeadm.conf`/`kubeconfig`) — so the archive crosses into the node as a plain
/// file, with no stdin plumbing and no second copy of the rootfs.
///
/// **Every running node gets the image** (a pod can be scheduled on any of them),
/// and a node that is NOT running is reported, never skipped in silence.
pub(crate) fn load(
    images: &ImageStore,
    store: &Store,
    refs: &[String],
    name: Option<&str>,
) -> Result<()> {
    let (cluster, mut nodes) = cluster_nodes(store, name)?;
    // The load balancer has no containerd to import into (#1784).
    nodes.retain(|c| !is_load_balancer(c));
    let running: Vec<&Container> = nodes
        .iter()
        .filter(|c| matches!(c.status, delonix_model::records::Status::Running))
        .collect();
    if running.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "cluster '{name}' has no running node — start it before loading images",
            &[("name", &cluster)],
        )));
    }
    for n in nodes
        .iter()
        .filter(|c| !matches!(c.status, delonix_model::records::Status::Running))
    {
        eprintln!(
            "{}",
            super::po::tf(
                "warning: node '{node}' is not running — it will NOT get the images",
                &[("node", &n.name)],
            )
        );
    }

    super::output::info(&format!(
        "{} \"{cluster}\"",
        super::po::t("Loading images into cluster")
    ));
    let dir = cluster_dir(&cluster);
    std::fs::create_dir_all(&dir)?;
    let mut p = super::output::Progress::new();
    for r in refs {
        let image = images.resolve(r)?;
        // The name the node registers, hence what a Deployment's `image:` must
        // say. Built from the user's OWN reference (`delonix-web:v1.2.3`), not the
        // store's first tag: an image can carry several tags and importing under a
        // name the manifests never mention pins the wrong thing.
        let ref_name = load_ref_name(r, &image)?;
        p.step(&format!("{} {ref_name}", super::po::t("Packing")), "📦");
        // The archive is a full second copy of the image on disk. The guard
        // removes it on EVERY exit — a failed pack (a half-written tar) and a
        // `?` out of `node_exec_capture` used to leave it behind, and the store
        // root already hit disk-pressure on this host once.
        let guard = RemoveOnDrop(dir.join(format!(".load-{}.tar", image.short_id())));
        let tar = &guard.0;
        delonix_oci::write_oci_archive(images, &image, &ref_name, tar)?;
        p.ok();

        // Every node IN PARALLEL (U9): each import is its own `ctr` in its own
        // node, reading the same archive through the shared mount, and in
        // series a cluster of N nodes waited N times as long. Every failure is
        // reported, not just the first — the same rule as the workers' join.
        p.step(
            &super::po::tf(
                "{image} → {count} node(s)",
                &[("image", &ref_name), ("count", &running.len().to_string())],
            ),
            "🚚",
        );
        let file = tar.file_name().unwrap_or_default().to_string_lossy();
        let plat = format!("linux/{}", image.config.architecture);
        let errors: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = running
                .iter()
                .map(|node| {
                    let (file, plat) = (&file, &plat);
                    scope.spawn(move || -> Result<()> {
                        // `--snapshotter`: `ctr` would otherwise extract with
                        // containerd's GLOBAL default (overlayfs), which cannot
                        // mount in a rootless userns — see `node_snapshotter`.
                        let snap = node_snapshotter(node)
                            .map(|s| format!(" --snapshotter {s}"))
                            .unwrap_or_default();
                        // `--platform` with the image's OWN architecture, and
                        // deliberately NOT `--all-platforms`: found live on
                        // containerd 2.1 — once the snapshotter above lets the
                        // unpack actually run, `--all-platforms` fails it with `no
                        // unpack platforms defined`. A concrete platform also
                        // stops ctr from filtering the archive down to nothing
                        // against its default matcher.
                        let local = if node_ctr_supports_local(node) {
                            " --local"
                        } else {
                            ""
                        };
                        let (code, out) = node_exec_capture(
                            node,
                            &format!(
                                "ctr -n k8s.io images import{local} --platform {plat}{snap} {NODE_SHARED}/{file}"
                            ),
                        )?;
                        if code != 0 {
                            return Err(Error::Invalid(super::po::tf(
                                "`ctr images import` failed on node '{node}' (exit {code}): {out}",
                                &[
                                    ("node", &node.name),
                                    ("code", &code.to_string()),
                                    ("out", out.trim()),
                                ],
                            )));
                        }
                        Ok(())
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| match h.join() {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    // A panic in a thread cannot pass for "imported".
                    Err(_) => Some(super::po::t("an import thread panicked").to_string()),
                })
                .collect()
        });
        if !errors.is_empty() {
            // The open step closes with ✗ on drop (see `Progress::drop`).
            return Err(Error::Invalid(errors.join("; ")));
        }
        p.ok();
    }
    eprintln!(
        "{}",
        super::po::t("images available to the kubelet — use `imagePullPolicy: IfNotPresent`")
    );
    Ok(())
}

/// Removes the file it names when it goes out of scope, whatever the exit path.
pub(crate) struct RemoveOnDrop(pub(crate) std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The clusters that have state on disk but not one node left, running or
/// stopped — read once, so a preview and the sweep that follows it cannot
/// disagree.
///
/// A cluster EXISTS when containers carry its `io.x-k8s.kind.cluster` label
/// (or, for `mode: vm`, when VMs carry its naming convention); `cluster ls`
/// has always derived it that way rather than keeping a registry that could
/// drift. The corollary is that a cluster whose nodes were removed by hand —
/// a `container rm`, a `system prune`, a host that lost its rootfs — leaves
/// its directory, its kubeconfig and its `~/.kube/config` context behind, and
/// nothing ever collects them. That last one is not cosmetic: the context
/// still names `127.0.0.1:<port>`, and that port may by now belong to
/// something else entirely.
pub(crate) fn doomed_clusters(store: &Store) -> Result<Vec<String>> {
    let kind_live: std::collections::HashSet<String> = store
        .list()?
        .into_iter()
        .filter_map(|c| c.labels.get("io.x-k8s.kind.cluster").cloned())
        .collect();
    let root = super::util::state_root();
    // A `mode: vm` cluster's nodes are VMs, and no VM carries a container
    // label — so reading containers alone made every live VM cluster on this
    // host look like a leftover. What that state directory holds is the SSH
    // key `cluster kubeadm` generated for it (`<root>/clusters/<name>/
    // id_ed25519`): a `cluster prune` would have locked the operator out of a
    // cluster that was UP. Found 2026-10-15, giving `prune` its name filter.
    let vms: Vec<String> = delonix_vm::list(&root)
        .map(|l| l.into_iter().map(|v| v.name).collect())
        .unwrap_or_default();
    Ok(doomed_in(&root, &kind_live, &vms))
}

/// The pure half of [`doomed_clusters`]: the names under `<root>/clusters`
/// that neither a labelled container nor a VM accounts for. Split out so the
/// "a live cluster is never a candidate" rule is testable without a store, a
/// VM backend, or a real `$HOME` — the rule is the only thing standing
/// between `prune` and a cluster somebody is using.
fn doomed_in(
    root: &std::path::Path,
    kind_live: &std::collections::HashSet<String>,
    vms: &[String],
) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    let Ok(rd) = std::fs::read_dir(root.join("clusters")) else {
        return Vec::new();
    };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        // Both shapes the state takes: the directory `<name>/` and the
        // exported `<name>-kubeconfig.yaml` beside it.
        let name = n
            .strip_suffix("-kubeconfig.yaml")
            .map(str::to_string)
            .unwrap_or(n);
        if name.is_empty() || kind_live.contains(&name) {
            continue;
        }
        if vms.iter().any(|v| super::cluster::is_cluster_vm(v, &name)) {
            continue;
        }
        // A cluster being created has no nodes until its image is pulled, and
        // its directory went from under it (#1769).
        if create_in_progress_in(&root.join("clusters").join(&name)) {
            continue;
        }
        names.insert(name);
    }
    names.into_iter().collect()
}

/// What `cluster prune [NAMES]...` is going to collect.
///
/// No name = every orphan, which is the behaviour the help and the published
/// examples document and the only one this command had. With names, each one
/// has to BE an orphan: a cluster that still has nodes is refused BY NAME
/// (`cluster destroy`/`delete clusters <name>` are the verbs that take a live
/// cluster down), and so is a name nothing on disk accounts for — collecting
/// zero things and reporting `removed: 0` is how a typo reads as "already
/// clean".
pub(crate) fn prune_selection(store: &Store, names: &[String]) -> Result<Vec<String>> {
    let doomed = doomed_clusters(store)?;
    if names.is_empty() {
        return Ok(doomed);
    }
    for n in names {
        // The names end up in `remove_dir_all(cluster_dir(name))`, the same
        // reason `delete` checks them before touching anything.
        super::cluster::check_cluster_name(n)?;
    }
    let (selected, unmatched) = partition_doomed(&doomed, names);
    if let Some(n) = unmatched.first() {
        return Err(why_not_doomed(store, n)?);
    }
    Ok(selected)
}

/// Pure: splits the asked-for names into the ones this host has leftovers
/// for and the ones it does not, preserving the order they were given in and
/// collapsing a name repeated on the command line.
fn partition_doomed(doomed: &[String], names: &[String]) -> (Vec<String>, Vec<String>) {
    let mut selected: Vec<String> = Vec::new();
    let mut unmatched: Vec<String> = Vec::new();
    for n in names {
        if doomed.iter().any(|d| d == n) {
            if !selected.contains(n) {
                selected.push(n.clone());
            }
        } else if !unmatched.contains(n) {
            unmatched.push(n.clone());
        }
    }
    (selected, unmatched)
}

/// Why a name `cluster prune` was given is not a leftover — said in the terms
/// of THIS verb, which is what sends the operator to the right one instead of
/// to `--help`.
fn why_not_doomed(store: &Store, name: &str) -> Result<Error> {
    if create_in_progress(name) {
        return Ok(Error::Conflict(super::po::tf(
            "cluster '{name}' is being created right now — wait for it, or stop that command",
            &[("name", name)],
        )));
    }
    let nodes = nodes_of(store, name)?.len();
    if nodes > 0 {
        return Ok(Error::Invalid(super::po::tf(
            "cluster '{name}' still has {n} node(s) — `cluster prune` only collects clusters \
             with none left; remove it with `delonix cluster destroy {name}`",
            &[("name", name), ("n", &nodes.to_string())],
        )));
    }
    let vms = vm_node_count(name);
    if vms > 0 {
        return Ok(Error::Invalid(super::po::tf(
            "cluster '{name}' still has {n} VM(s) — `cluster prune` only collects clusters with \
             no nodes left; take it down with `delonix cluster destroy {name}`",
            &[("name", name), ("n", &vms.to_string())],
        )));
    }
    Ok(Error::NotFound(super::po::tf(
        "cluster '{name}' — nothing under {dir} left to collect",
        &[
            ("name", name),
            (
                "dir",
                &super::util::state_root()
                    .join("clusters")
                    .display()
                    .to_string(),
            ),
        ],
    )))
}

/// `cluster prune` — the leftovers of clusters whose nodes are already gone.
///
/// Takes the list [`prune_selection`] resolved and the confirmation prompt
/// just showed, instead of deriving it a second time: the preview and the
/// removal being the same set is not something to leave to two reads of the
/// same directory. A cluster with nodes — running or stopped — never reaches
/// here; `cluster destroy`/`delete clusters <name>` are the verbs for that.
pub(crate) fn prune(doomed: &[String]) -> Result<usize> {
    for name in doomed {
        collect_leftovers(name);
        println!("{name}");
    }
    Ok(doomed.len())
}

/// Everything a cluster whose nodes are gone still owns on this host: the
/// exported kubeconfig, the state directory, the network created FOR it, and
/// its `~/.kube/config` context.
///
/// ONE implementation, shared by [`prune`] and by [`delete`] on a cluster
/// with no nodes left — a second notion of "what a dead cluster leaves
/// behind" is how the two start to disagree about the kube context, and that
/// is the entry that actually hurts: it still names `127.0.0.1:<port>`, and
/// by now that port may answer for something else.
///
/// Best-effort by design (`remove_file`/`remove_dir_all` of what may already
/// be gone), except the kubeconfig context, where a failure is reported —
/// silently leaving a context pointing at a dead port is the defect.
fn collect_leftovers(name: &str) {
    // BEFORE the kubeconfig is deleted, because the kubeconfig is the only
    // record of which host port this cluster published. See
    // `unpublish_api_port`.
    unpublish_api_port(name);
    // The network goes first here, unlike in `delete`, where it has to wait
    // for the nodes: this path's precondition is that there are NO nodes and
    // no VMs, so nothing holds the bridge and the order is free.
    remove_cluster_network(name);
    collect_leftovers_in(
        &super::util::state_root(),
        user_kubeconfig_path().as_deref(),
        name,
    );
}

/// Releases the shared ingress's forward for this cluster's apiserver port.
///
/// Only this path needs it, and only for the case it exists to serve: a
/// cluster whose nodes are ALREADY gone. Removing a node unpublishes the
/// ports it published, so the ordinary `delete` needs nothing here; a node
/// that disappeared without that step — killed and reaped, or lost with the
/// state that named it — leaves its `hostfwd` behind, and
/// `collect_leftovers` used to take the network, the state directory, the
/// kubeconfig and the kube context while leaving the port forwarded.
///
/// That leftover is not harmless: the slirp keeps the host port BOUND, so
/// the port stays unusable — by a new cluster or by anything else — until
/// somebody runs `delonix system prune`, whose orphan-hostfwd reaper is the
/// only other thing that removes it. The symptom is a port that is "already
/// in use" by no container anybody can find.
///
/// Found by reading this path, not by reproducing it: the live failure that
/// sent me looking turned out to have a different cause, and the honest
/// scope of this change is the leak above and nothing more.
///
/// The port is read from the cached kubeconfig, the only place this cluster's
/// choice was written down, so this must run BEFORE `collect_leftovers_in`
/// deletes it. No kubeconfig (a cluster created elsewhere, or one already
/// half-collected) means there is nothing to identify and nothing to do —
/// silence, not a warning.
///
/// Best effort by design. With the ingress down there is no slirp to talk to,
/// and no forward to remove either.
fn unpublish_api_port(name: &str) {
    let kubeconfig = super::util::state_root()
        .join("clusters")
        .join(format!("{name}-kubeconfig.yaml"));
    let Some(port) = std::fs::read_to_string(&kubeconfig)
        .ok()
        .and_then(|t| api_port_from_kubeconfig(&t))
        .and_then(|p| p.parse::<u16>().ok())
    else {
        return;
    };
    if !delonix_sdn::infra::published_host_ports().contains(&port) {
        return;
    }
    // The DNAT behind it as well, not only the slirp's hostfwd: a rule left in
    // the ingress `pre` chain sat IN FRONT of the next publication of the same
    // port and sent its connections to this cluster's dead node.
    delonix_sdn::infra::unpublish_port_proto(&port.to_string(), Some("tcp"));
    super::output::info(&super::po::tf(
        "released the ingress forward for port {p}, which cluster '{name}' published",
        &[("p", &port.to_string()), ("name", name)],
    ));
}

/// The removal half of [`collect_leftovers`], over the two locations it
/// touches — the state root and the operator's kubeconfig — taken as
/// parameters so BOTH naming conventions can be exercised without mutating
/// `$HOME` or the real state root. The network is removed by the caller: it
/// lives in a store, not under either of these paths.
///
/// Both conventions are cleaned here because `cluster destroy` funnels both
/// kinds of cluster through this one path. A kind cluster's three entries are
/// all named `delonix-<name>`; a `mode: ssh` cluster — remote hosts this
/// engine never created a machine for, so it has no VMs and never reaches
/// `cluster::destroy_vm_cluster` — is merged as `<name>`/`<name>`/
/// `<name>-admin` instead. Cleaning only the first convention is what left an
/// ssh cluster's three entries in `~/.kube/config` after its kubeconfig and
/// state directory were already gone.
fn collect_leftovers_in(root: &std::path::Path, kubeconfig: Option<&std::path::Path>, name: &str) {
    let clusters = root.join("clusters");
    let _ = std::fs::remove_file(clusters.join(format!("{name}-kubeconfig.yaml")));
    let _ = std::fs::remove_dir_all(clusters.join(name));
    let Some(dest) = kubeconfig else {
        return;
    };
    if let Err(e) = remove_kubecontext_at(dest, &context_name(name)) {
        super::output::warn(&super::po::tf(
            "could not remove context '{ctx}' from kubeconfig: {err}",
            &[("ctx", &context_name(name)), ("err", &e.to_string())],
        ));
    }
    if let Err(e) = super::cluster::remove_ssh_kubeconfig_entries(dest, name) {
        super::output::warn(&super::po::tf(
            "could not remove context '{ctx}' from kubeconfig: {err}",
            &[("ctx", name), ("err", &e.to_string())],
        ));
    }
}

/// Is the network created FOR this cluster (`dlx-<name>`) still registered?
/// Asked separately from removing it so `delete` only shows the step when
/// there is one to show.
fn cluster_network_exists(name: &str) -> bool {
    delonix_sdn::NetworkStore::open(super::util::state_root())
        .map(|nstore| nstore.get(&cluster_net(name)).is_ok())
        .unwrap_or(false)
}

/// Removes `dlx-<name>`, the network this engine created for the cluster. A
/// network the OPERATOR created is never touched — same boundary `delete`
/// has always kept, and the reason this takes a cluster name and not a
/// network name.
fn remove_cluster_network(name: &str) {
    let net = cluster_net(name);
    if let Ok(nstore) = delonix_sdn::NetworkStore::open(super::util::state_root()) {
        if nstore.get(&net).is_ok() {
            let _ = nstore.remove(&net);
            delonix_sdn::infra::network_remove(&net);
        }
    }
}

pub(crate) fn delete(images: &ImageStore, store: &Store, name: &str) -> Result<()> {
    // `delete` ends in `remove_dir_all(cluster_dir(name))` — refuse a name that
    // could point outside `<root>/clusters` before anything is touched.
    super::cluster::check_cluster_name(name)?;
    let nodes = nodes_of(store, name)?;
    if nodes.is_empty() {
        return delete_without_nodes(name);
    }
    super::output::info(&format!("{} \"{name}\"", super::po::t("Deleting cluster")));
    let mut p = super::output::Progress::new();
    for n in &nodes {
        // Show EACH node being removed (ports/network freed, rootfs deleted)
        // — the delete stops looking magical, just like the create.
        p.step(
            &format!("{} '{}'", super::po::t("Removing node"), n.name),
            "🗑️",
        );
        container::remove_container(images, store, n, true)?;
        p.ok();
    }
    // The cluster network (`dlx-<name>`) was created FOR this cluster — it goes away with it
    // (unlike a user network, which a `container rm` never deletes).
    // This way the subnet/bridge become free to reuse. Volumes are NOT touched:
    // they are explicit, like in docker.
    if cluster_network_exists(name) {
        p.step(
            &format!(
                "{} '{}'",
                super::po::t("Freeing network"),
                cluster_net(name)
            ),
            "🌐",
        );
        remove_cluster_network(name);
        p.ok();
    }
    p.step(super::po::t("Cleaning up kubeconfig and context"), "🧹");
    let _ = std::fs::remove_file(kubeconfig_path(name));
    let _ = std::fs::remove_dir_all(cluster_dir(name));
    // Remove the context from ~/.kube/config — otherwise `kubectl config get-contexts`
    // would keep listing a cluster that no longer exists, and a careless `kubectl`
    // would point to a port that may in the meantime belong to SOMETHING ELSE.
    if let Err(e) = remove_kubecontext(name) {
        p.step("", ""); // closes the cleanup step with ✗ before the warning
        let ctx = context_name(name);
        let err = e.to_string();
        super::output::warn(&super::po::tf(
            "could not remove context '{ctx}' from kubeconfig: {err}",
            &[("ctx", &ctx), ("err", &err)],
        ));
    } else {
        p.ok();
    }
    drop(p);
    println!("{}", removed_line(name, nodes.len()));
    Ok(())
}

/// The line `destroy` ends with. Two sentences and not `node(s)`: the count is
/// known, so the noun can agree with it.
fn removed_line(name: &str, nodes: usize) -> String {
    if nodes == 1 {
        super::po::tf("cluster '{name}' removed (1 node)", &[("name", name)])
    } else {
        super::po::tf(
            "cluster '{name}' removed ({n} nodes)",
            &[("name", name), ("n", &nodes.to_string())],
        )
    }
}

/// `delete clusters <name>` on a cluster that has no nodes left.
///
/// Name resolution goes through container labels, so an orphan — nodes gone
/// by `container rm`, a `system prune`, a lost rootfs, a collapsed rootless
/// netns — used to be unreachable BY NAME: `delete` answered `no such
/// cluster kind '<name>'` while its state directory, its exported kubeconfig
/// and its `~/.kube/config` context were all still on disk. `cluster prune`,
/// which takes no name and collects every orphan at once, was the only verb
/// that could reach them, so "clean up just this one" ended in `rm -rf` plus
/// a manual `kubectl config delete-context` (lived through 2026-10-15, with
/// ten orphaned state directories on one host).
fn delete_without_nodes(name: &str) -> Result<()> {
    // A `mode: vm` cluster has no containers either, and the state directory
    // holds the SSH key its VMs are reachable BY — collecting it here would
    // lock the operator out of a cluster that is up. `cluster destroy` is the
    // verb that knows how to take one of those down (`destroy_vm_cluster`).
    let vms = vm_node_count(name);
    if vms > 0 {
        return Err(Error::Invalid(super::po::tf(
            "cluster '{name}' is VM-provisioned ({n} VM(s) — see `delonix vm ls`); take it down \
             with `delonix cluster destroy {name}`",
            &[("name", name), ("n", &vms.to_string())],
        )));
    }
    let left = leftovers(name);
    if !left.any() {
        // Nothing by any route: the name is simply not a cluster here.
        return Err(unresolved(name));
    }
    super::output::info(&super::po::tf(
        "Deleting the leftover state of cluster \"{name}\" — it has no nodes left",
        &[("name", name)],
    ));
    collect_leftovers(name);
    println!(
        "{}",
        super::po::tf(
            "cluster '{name}' removed (no nodes left: state, kubeconfig and the \
             `~/.kube/config` context collected)",
            &[("name", name)],
        )
    );
    Ok(())
}

/// `cluster destroy` — the same removal [`delete`] does, behind a
/// confirmation prompt. `delete clusters <name>` (the generic verb every
/// Kind gets) calls `delete` directly with none — this is the more
/// discoverable spelling inside `cluster --help`, guarded the same way
/// `cluster prune` already is, not a second removal path.
pub(crate) fn destroy(
    images: &ImageStore,
    store: &Store,
    name: Option<&str>,
    force: bool,
) -> Result<()> {
    // An orphan is a legitimate target here too: `destroy` is documented as
    // the same removal `delete` does with a prompt in front, and `delete`
    // reaches one now. Only for an EXPLICIT name — resolving an omitted one
    // stays a question about live clusters, and quietly picking a cluster
    // whose nodes are already gone as "the only one" is not what a bare
    // `cluster destroy` should do.
    if let Some(n) = name {
        super::cluster::check_cluster_name(n)?;
        if nodes_of(store, n)?.is_empty() && vm_node_count(n) == 0 && leftovers(n).any() {
            if !super::prune::confirm(
                force,
                &super::po::tf(
                    "`cluster destroy` collects what is left of cluster '{name}', which has no \
                     nodes — pass --force to confirm when not on a terminal",
                    &[("name", n)],
                ),
                Some(super::po::tf(
                    "Cluster '{name}' has no nodes left. This will remove its state directory, \
                     its exported kubeconfig, and the matching ~/.kube/config context.",
                    &[("name", n)],
                )),
                super::po::t("Continue? [y/N]"),
            )? {
                return Ok(());
            }
            return delete_without_nodes(n);
        }
    }
    let (resolved, nodes) = cluster_nodes(store, name)?;
    if !super::prune::confirm(
        force,
        &super::po::tf(
            "`cluster destroy` removes cluster '{name}' — pass --force to confirm when not on \
             a terminal",
            &[("name", &resolved)],
        ),
        Some(super::po::tf(
            "This will remove {n} node(s) of cluster '{name}', its network, its cached \
             kubeconfig, and the matching ~/.kube/config context. Volumes are left alone.",
            &[("n", &nodes.len().to_string()), ("name", &resolved)],
        )),
        super::po::t("Continue? [y/N]"),
    )? {
        return Ok(());
    }
    delete(images, store, &resolved)
}

/// `cluster stop` — every node of one cluster, in one call. Workers first,
/// control-plane last: a worker losing its apiserver mid-shutdown just
/// retries and gives up cleanly, but the reverse (apiserver gone while
/// workers are still mid-stop) has nothing to report to.
pub(crate) fn stop(store: &Store, name: Option<&str>) -> Result<()> {
    let (resolved, mut nodes) = cluster_nodes(store, name)?;
    nodes.sort_by_key(is_control_plane);
    super::output::info(&format!(
        "{} \"{resolved}\"",
        super::po::t("Stopping cluster")
    ));
    for n in &nodes {
        container::cmd_stop(store, &n.id, 10)?;
    }
    super::output::info(&super::po::tf(
        "cluster \"{name}\": stopped ({n} node(s))",
        &[("name", &resolved), ("n", &kube_nodes(&nodes).to_string())],
    ));
    Ok(())
}

/// `cluster start` — the reverse order of [`stop`]: control-plane first, so
/// the apiserver is there by the time workers come back looking for it.
///
/// With `wait`, it then follows the cluster until every node is `Ready`,
/// printing each state it passes through (see [`ClusterState`]), and fails
/// once the deadline is gone. Containers running is not a cluster that
/// answers: the apiserver takes a minute or more after that, and a `kubectl`
/// in between gets EOFs or "the server doesn't have a resource type".
pub(crate) fn start(
    images: &ImageStore,
    store: &Store,
    name: Option<&str>,
    wait: Option<Duration>,
) -> Result<()> {
    let (resolved, mut nodes) = cluster_nodes(store, name)?;
    nodes.sort_by_key(|c| !is_control_plane(c));
    super::output::info(&format!(
        "{} \"{resolved}\"",
        super::po::t("Starting cluster")
    ));
    // A node that is ALREADY up is skipped, not fatal (#807): `cmd_start(...)?`
    // here used to abort at the first one and leave every later node stopped —
    // the common shape after a `cluster stop` that gave up on one node (DX-8101)
    // and left the others running. The command fails only for a node that
    // should have started and did not, and then it names all of them, because
    // stopping at the first failure hides how many are really broken.
    let mut skipped: Vec<&str> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for n in &nodes {
        if container::already_running(store, &n.id)? {
            skipped.push(&n.name);
            continue;
        }
        if let Err(e) = container::cmd_start(images, store, &n.id) {
            failed.push(format!("{}: {e}", n.name));
        }
    }
    let (note, failure) = start_outcome(&skipped, &failed);
    if let Some(note) = note {
        super::output::info(&note);
    }
    if let Some(e) = failure {
        return Err(e);
    }
    match wait {
        Some(timeout) => wait_ready(store, &resolved, timeout),
        None => Ok(()),
    }
}

/// Where a kind-mode cluster is on the way from stopped to usable — the
/// STATE column of `cluster ls`, the `State` of `cluster describe`, and the
/// steps `cluster start` prints while it waits.
///
/// The old column said `up` as soon as every node CONTAINER was running,
/// which is the moment the apiserver starts booting, not the moment the
/// cluster answers. Each state here is a different thing to do next:
/// `starting` and `not-ready` are "wait", `partial` is "something died",
/// `ready` is "use it".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClusterState {
    /// No node container is running.
    Stopped,
    /// Some node containers are running and some are not.
    Partial { running: usize, total: usize },
    /// Every node is running and the apiserver does not answer `/readyz` yet.
    Starting,
    /// Every node is running, `kubeadm` never ran on the control-plane (it has
    /// no `admin.conf`), and no `cluster create` is still at work on it: the
    /// create died between booting the nodes and bootstrapping them. Nothing
    /// will ever move it on — waiting is the wrong advice, `destroy` the right one.
    Incomplete,
    /// The apiserver answers and not every node is `Ready`.
    NotReady { ready: usize, total: usize },
    /// Every node is `Ready` inside, and the apiserver does NOT answer at the
    /// address this host's kubeconfig points at — so `kubectl` here times out.
    Unreachable,
    /// The apiserver answers, every node is `Ready`, and so does the address
    /// in this host's kubeconfig (when there is one to try).
    Ready,
}

impl ClusterState {
    /// The value in a table: one word (plus a count), not translated, the way
    /// `kubectl` prints `Ready`/`NotReady` — it is read by scripts too.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Stopped => "stopped".into(),
            Self::Partial { running, total } => format!("partial {running}/{total}"),
            Self::Starting => "starting".into(),
            Self::Incomplete => "incomplete".into(),
            Self::NotReady { ready, total } => format!("not-ready {ready}/{total}"),
            Self::Unreachable => "unreachable".into(),
            Self::Ready => "ready".into(),
        }
    }

    /// What the state means, for a person watching `cluster start`.
    fn narration(&self) -> String {
        match self {
            Self::Stopped => super::po::t("no node is running").to_string(),
            Self::Partial { running, total } => super::po::tf(
                "{running}/{total} node(s) running",
                &[
                    ("running", &running.to_string()),
                    ("total", &total.to_string()),
                ],
            ),
            Self::Starting => {
                super::po::t("nodes running, apiserver not answering yet").to_string()
            }
            Self::Incomplete => {
                super::po::t("its create stopped before kubeadm ran — nothing will bring it up")
                    .to_string()
            }
            Self::NotReady { ready, total } => super::po::tf(
                "apiserver answering, {ready}/{total} node(s) Ready",
                &[("ready", &ready.to_string()), ("total", &total.to_string())],
            ),
            Self::Unreachable => super::po::t(
                "every node Ready, but the apiserver does not answer at this host's kubeconfig \
                 address (kubectl here will time out)",
            )
            .to_string(),
            Self::Ready => super::po::t("every node Ready").to_string(),
        }
    }
}

/// What the control-plane said when asked, inside its own node.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadinessProbe {
    /// `/readyz` answered with success.
    api: bool,
    /// The `kubectl get nodes --no-headers` lines (empty when `api` is false).
    node_lines: Vec<String>,
    /// `/readyz` did not answer AND the node has no `/etc/kubernetes/admin.conf`
    /// — `kubeadm init` never got as far as writing it. Only an explicit line
    /// from the node sets this: a probe that could not run says nothing.
    no_admin_conf: bool,
}

/// The marker [`probe_readiness`]'s script prints before the node list.
const PROBE_API_OK: &str = "@readyz ok";
/// What it prints instead when the apiserver is silent and kubeadm never ran.
const PROBE_NO_ADMIN_CONF: &str = "@no admin.conf";

/// One short look from INSIDE the control-plane node, with the
/// `kubectl` and admin kubeconfig the node image already carries — the same
/// route `cluster health` takes, so it needs no `kubectl` on this host. Two
/// seconds per request: this runs once per cluster in `cluster ls`, and an
/// apiserver that does not answer in that time is not ready.
fn probe_readiness(cp: &Container) -> ReadinessProbe {
    let script = format!(
        "K='kubectl --kubeconfig=/etc/kubernetes/admin.conf --request-timeout=2s'; \
         if $K get --raw=/readyz >/dev/null 2>&1; then echo '{PROBE_API_OK}'; \
         $K get nodes --no-headers 2>/dev/null; \
         elif [ ! -e /etc/kubernetes/admin.conf ]; then echo '{PROBE_NO_ADMIN_CONF}'; fi"
    );
    let tag = format!(".probe-{}", std::process::id());
    let out = node_exec_capture_as(cp, &script, &tag)
        .map(|(_, out)| out)
        .unwrap_or_default();
    parse_readiness_probe(&out)
}

fn parse_readiness_probe(out: &str) -> ReadinessProbe {
    let mut lines = out.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next();
    let api = first == Some(PROBE_API_OK);
    let node_lines = if api {
        lines.map(str::to_string).collect()
    } else {
        Vec::new()
    };
    ReadinessProbe {
        api,
        node_lines,
        no_admin_conf: first == Some(PROBE_NO_ADMIN_CONF),
    }
}

/// The state from what was counted and what the probe saw. Pure: the whole
/// feature is in this table, and it is tested without a cluster.
///
/// `total` is the node CONTAINERS this host holds for the cluster. A node
/// that kubectl does not list yet counts as not Ready: `1/1 Ready` from a
/// cluster that has two nodes is the lie this replaces.
///
/// `host_api` is whether the kubeconfig address answered from this host:
/// `None` when it was not tried (no kubeconfig, or not every node Ready yet).
///
/// `creating` is whether a `cluster create` of this cluster is still running:
/// while it is, a node without `admin.conf` is on its way, not abandoned.
fn classify(
    total: usize,
    running: usize,
    probe: Option<&ReadinessProbe>,
    host_api: Option<bool>,
    creating: bool,
) -> ClusterState {
    if running == 0 {
        return ClusterState::Stopped;
    }
    if running < total {
        return ClusterState::Partial { running, total };
    }
    let Some(p) = probe.filter(|p| p.api) else {
        if !creating && probe.is_some_and(|p| p.no_admin_conf) {
            return ClusterState::Incomplete;
        }
        return ClusterState::Starting;
    };
    let ready = p
        .node_lines
        .iter()
        .filter(|l| super::net_profiles_install::node_line_is_ready(l))
        .count();
    let total = total.max(p.node_lines.len());
    if ready < total {
        ClusterState::NotReady { ready, total }
    } else if host_api == Some(false) {
        ClusterState::Unreachable
    } else {
        ClusterState::Ready
    }
}

/// Does the apiserver answer `/readyz` at the `server:` of the cluster's
/// cached kubeconfig, trusting only the CA in that same file? `None` when
/// there is no kubeconfig to read (nothing to say about this host's view).
///
/// The probe inside the node cannot see this: it talks to the apiserver over
/// the node's own loopback. What a `kubectl` on THIS host reaches is the
/// published port, through the rootless network's port forwarder, and that
/// hop can fail on its own. Measured 2026-12-07: a fresh two-node cluster,
/// every node `Ready` from inside, and `127.0.0.1:<port>` accepting the TCP
/// connection and never finishing the TLS handshake — `kubectl` timed out
/// while the old column said `up`. A TCP connect would have said yes; only a
/// real request says no. `/readyz` is readable without credentials (the
/// `system:public-info-viewer` default), so none are sent.
fn host_api_answers(cluster: &str) -> Option<bool> {
    use base64::Engine;
    let txt = std::fs::read_to_string(kubeconfig_path(cluster)).ok()?;
    let cfg: serde_yaml::Value = serde_yaml::from_str(&txt).ok()?;
    let entry = cfg
        .get("clusters")?
        .as_sequence()?
        .first()?
        .get("cluster")?;
    let server = entry.get("server")?.as_str()?.trim_end_matches('/');
    let ca = entry.get("certificate-authority-data")?.as_str()?;
    let pem = base64::engine::general_purpose::STANDARD
        .decode(ca.trim())
        .ok()?;
    let cert = reqwest::Certificate::from_pem(&pem).ok()?;
    let client = reqwest::blocking::Client::builder()
        .tls_built_in_root_certs(false)
        .add_root_certificate(cert)
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?;
    Some(
        client
            .get(format!("{server}/readyz"))
            .send()
            .map(|r| r.status().is_success())
            .unwrap_or(false),
    )
}

/// The state of a cluster from its node containers: counts first, and the
/// probe only when every node is running (a partial cluster is already
/// answered, and a stopped one has nothing to exec into).
///
/// `cluster` names the kubeconfig whose address is tried from this host once
/// every node is Ready inside — the last thing between `Ready` and a
/// `kubectl` that works here.
pub(crate) fn observe(cluster: &str, nodes: &[Container]) -> ClusterState {
    let running = nodes
        .iter()
        .filter(|c| matches!(c.status, delonix_model::records::Status::Running))
        .count();
    if running < nodes.len() {
        return classify(nodes.len(), running, None, None, false);
    }
    // From here on every container runs, and what is compared with the
    // apiserver's list is the nodes: the load balancer never joins (#1784).
    let total = kube_nodes(nodes);
    let probe = nodes
        .iter()
        .find(|c| is_control_plane(c))
        .map(probe_readiness);
    // Only asked when it can change the answer: a node without `admin.conf`.
    let creating = probe.as_ref().is_some_and(|p| p.no_admin_conf) && create_in_progress(cluster);
    let inside = classify(total, total, probe.as_ref(), None, creating);
    if inside != ClusterState::Ready {
        return inside;
    }
    classify(
        total,
        total,
        probe.as_ref(),
        host_api_answers(cluster),
        creating,
    )
}

/// `cluster start`'s wait: one line per state change, success at `ready`,
/// an error naming the last state once `timeout` is gone.
fn wait_ready(store: &Store, name: &str, timeout: Duration) -> Result<()> {
    let t0 = Instant::now();
    let mut last: Option<ClusterState> = None;
    loop {
        let (_, nodes) = cluster_nodes(store, Some(name))?;
        let state = observe(name, &nodes);
        if last.as_ref() != Some(&state) {
            super::output::info(&format!(
                "  {:<14} {} ({}s)",
                state.label(),
                state.narration(),
                t0.elapsed().as_secs()
            ));
        }
        if state == ClusterState::Incomplete {
            return Err(Error::Invalid(super::po::tf(
                "cluster '{name}' was never bootstrapped: its create stopped before kubeadm \
                 ran, and starting its nodes again does not run it. Remove it with \
                 `delonix cluster destroy {name}` and create it again",
                &[("name", name)],
            )));
        }
        if state == ClusterState::Ready {
            super::output::info(&super::po::tf(
                "cluster \"{name}\": ready in {secs}s",
                &[
                    ("name", name),
                    ("secs", &t0.elapsed().as_secs().to_string()),
                ],
            ));
            return Ok(());
        }
        if t0.elapsed() >= timeout {
            return Err(Error::Timeout(super::po::tf(
                "cluster '{name}' is not ready after {secs}s (last state: {state}) — \
                 see `delonix cluster health {name}`, or wait longer with `--timeout`",
                &[
                    ("name", name),
                    ("secs", &timeout.as_secs().to_string()),
                    ("state", &state.label()),
                ],
            )));
        }
        last = Some(state);
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// What `start` reports once its loop is done: an optional note about the nodes
/// it SKIPPED, and an optional failure naming the nodes that should have
/// started and did not.
///
/// Pure, and separate from the loop, because the whole of #807 is in which of
/// these two a given outcome is. Already-running nodes produce a note and
/// success; only a real failure fails, and it names every one of them, since
/// stopping at the first hides how many are really broken.
fn start_outcome(skipped: &[&str], failed: &[String]) -> (Option<String>, Option<Error>) {
    let note = (!skipped.is_empty()).then(|| {
        super::po::tf(
            "{n} node(s) were already running and were left as they are: {list}",
            &[
                ("n", &skipped.len().to_string()),
                ("list", &skipped.join(", ")),
            ],
        )
    });
    let failure = (!failed.is_empty()).then(|| {
        Error::Invalid(super::po::tf(
            "{n} node(s) failed to start:\n  {list}",
            &[
                ("n", &failed.len().to_string()),
                ("list", &failed.join("\n  ")),
            ],
        ))
    });
    (note, failure)
}

/// Whether `c` is a control-plane node, by the same label `list()` already
/// reads (`io.x-k8s.kind.role`) — the single source of truth for node role,
/// not a second guess from the name.
fn is_control_plane(c: &Container) -> bool {
    c.labels
        .get("io.x-k8s.kind.role")
        .map(|r| r == "control-plane")
        .unwrap_or(false)
}

/// A node created before its limits were applied (#1770) has the defaults of an
/// ordinary workload in its record: a quarter of the memory and one CPU, where a
/// control-plane does not fit. It gets the ones a new node has; a value the operator
/// chose stays.
pub(crate) fn lift_unapplied_node_limits(c: &mut Container) {
    if !c.privileged || !c.labels.contains_key("io.x-k8s.kind.role") {
        return;
    }
    if c.memory_max == delonix_linux::default_memory_max() {
        c.memory_max = delonix_linux::node_memory_max();
    }
    if c.cpus == delonix_linux::default_cpus() {
        c.cpus = delonix_linux::elastic_cpus();
    }
    c.pids_max.get_or_insert_with(|| "max".to_string());
}

fn is_load_balancer(c: &Container) -> bool {
    c.labels.get("io.x-k8s.kind.role").map(String::as_str) == Some(LB_ROLE)
}

/// How many of a cluster's containers are Kubernetes nodes.
fn kube_nodes(containers: &[Container]) -> usize {
    containers.iter().filter(|c| !is_load_balancer(c)).count()
}

/// The host port the apiserver answers on: the load balancer's in an HA cluster,
/// the control-plane's own otherwise.
fn published_api_port(containers: &[Container]) -> Option<String> {
    containers
        .iter()
        .find(|c| is_load_balancer(c))
        .or_else(|| containers.iter().find(|c| is_control_plane(c)))
        .and_then(|c| c.ports.first())
        .and_then(|p| delonix_sdn::parse_publish(p).ok())
        .map(|(hp, _, _)| hp)
}

/// How long the node process has been up (seconds). Comes from
/// `/proc/<pid>/stat` (field 22: start in ticks since boot) crossed with
/// `/proc/uptime` — and NOT from the registry's `created_unix`, which is the creation time
/// and does not change on a restart (it would give "uptime" growing forever).
fn node_uptime_secs(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The comm may have spaces/parentheses; the fields are counted AFTER the ')'.
    let after = stat.rsplit_once(')')?.1;
    let start_ticks: u64 = after.split_whitespace().nth(19)?.parse().ok()?;
    let hz = 100u64; // USER_HZ is 100 on Linux/x86-64
    let up: f64 = std::fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some((up as u64).saturating_sub(start_ticks / hz))
}

fn fmt_dur(mut s: u64) -> String {
    let d = s / 86400;
    s %= 86400;
    let h = s / 3600;
    s %= 3600;
    let m = s / 60;
    if d > 0 {
        format!("{d}d{h}h")
    } else if h > 0 {
        format!("{h}h{m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{s}s")
    }
}

/// `cluster ls` — the kind-mode clusters, grouped by the nodes'
/// `io.x-k8s.kind.cluster` label (it is the source of truth: there is no separate
/// "cluster" registry, and inventing one would create state that desyncs).
/// The Kubernetes version a cluster's control-plane actually runs, parsed
/// from the node image tag (`kindest/node:v1.34.0@sha256:...`). This is what
/// really pins the binaries; `KindCluster.k8s_version` only affects what
/// `kubeadm init` is TOLD to expect, is `None` on the `create` path today,
/// and is never persisted per-node — the tag is the one source that also
/// answers this for a cluster already running.
fn k8s_version_from_image(image: &str) -> Option<String> {
    let tag = image.split('@').next().unwrap_or(image);
    let (_repo, version) = tag.rsplit_once(':')?;
    version.starts_with('v').then(|| version.to_string())
}

/// The `KubeletConfiguration` document both kind-mode paths write, in one place.
///
/// It used to be typed out twice — once in the HA `create` and once in the
/// single-node one — with the SAME fields and DIFFERENT comments. Two copies of
/// a generator is the shape this repository keeps paying for: they drift on
/// whatever detail the day one of them is fixed, and the eviction settings
/// below were added to neither.
///
/// # Why the disk thresholds are zero
///
/// A kind node is a CONTAINER, and its kubelet sees the HOST's filesystem
/// through the inner runtime. Left to its defaults the kubelet reads the host
/// disk, concludes the node is under disk pressure, and starts evicting pods
/// and garbage-collecting images that the host's own free space has nothing to
/// do with. Upstream kind disables disk resource management for exactly that
/// reason, and these are its values verbatim
/// (`pkg/cluster/internal/kubeadm/config.go`, identical in its beta v2, v3 and
/// v4 templates):
///
/// ```yaml
/// imageGCHighThresholdPercent: 100
/// evictionHard:
///   nodefs.available: "0%"
///   nodefs.inodesFree: "0%"
///   imagefs.available: "0%"
/// ```
///
/// # What setting them costs, stated rather than discovered
///
/// Setting ONE `evictionHard` threshold zeroes the others — «the values of
/// other parameters will not be inherited as the default values and will be set
/// to zero». These three are disk signals, so `memory.available` and
/// `pid.available` go to zero with them: a kind-mode node does not evict under
/// memory pressure either, it lets the OOM killer act. That is upstream kind's
/// accepted trade for a development cluster and this follows it, rather than
/// inventing a fourth and fifth number nobody measured.
///
/// `MergeDefaultEvictionSettings: true` would override only the disk signals
/// and keep the rest — and is deliberately NOT used: it does not exist before
/// Kubernetes 1.32, kind mode takes whatever version the node image names (the
/// tests here cover `v1.31`), and a kubelet that does not know a field refuses
/// the config outright. Parity with kind is worth more here than a nicety that
/// breaks an older node image.
///
/// These values need the kubelet to READ the disk to mean anything, and with the
/// `fuse-overlayfs` snapshotter it could not: see
/// [`link_fuse_overlayfs_root_script`] (#1334).
///
/// `vm/ssh` is NOT this path, and its `KubeletConfiguration`
/// ([`super::kubeadm_config`]) omits `evictionHard` on purpose, with a test
/// pinning the absence: there the kubelet sees a real node's own filesystem, so
/// the kubelet's own defaults are the right answer and writing numbers would be
/// a guess. The two paths differ because the disk underneath them differs.
fn kubelet_config_yaml() -> &'static str {
    "apiVersion: kubelet.config.k8s.io/v1beta1\n\
     kind: KubeletConfiguration\n\
     # `systemd` because a kind node's runtime is containerd, which reports it.\n\
     # The vm/ssh path's runtime is `delonix-cri`, which answers `cgroupfs` — the\n\
     # two paths say opposite things here, each true for its own runtime (ADR 0038).\n\
     cgroupDriver: systemd\n\
     # A container inherits the HOST's /proc/swaps — without this the kubelet refuses to start.\n\
     failSwapOn: false\n\
     # Disk resource management OFF, upstream kind's values: the kubelet would\n\
     # otherwise see the host disk the inner runtime is backed by and try to\n\
     # reclaim space. Three disk signals zero the memory and pid ones too — see\n\
     # this function's doc-comment, which states that cost.\n\
     imageGCHighThresholdPercent: 100\n\
     evictionHard:\n\
     \x20 nodefs.available: \"0%\"\n\
     \x20 nodefs.inodesFree: \"0%\"\n\
     \x20 imagefs.available: \"0%\"\n\
     featureGates:\n  # The decisive step in rootless: without it the kubelet dies on `open /dev/kmsg`.\n  KubeletInUserNamespace: true\n"
}

/// The `kubernetesVersion:` line of the kubeadm config, or nothing.
///
/// Without that line `kubeadm init` does not use the binaries the node image
/// ships: it resolves `stable-1` from `dl.k8s.io`, so creating a cluster
/// needed the Internet and, on a slow link, took over 25 minutes pulling a
/// version the image did not even carry. The `create` path never set
/// `k8s_version`, so every `cluster create` hit it. An explicit version wins;
/// otherwise the node image's tag pins it (the same source `cluster ls`
/// reads); an image with no `v` tag keeps the old behaviour rather than
/// inventing a version.
fn kubeadm_version_line(cfg: &KindCluster) -> String {
    cfg.k8s_version
        .as_deref()
        .map(str::to_string)
        .or_else(|| {
            k8s_version_from_image(&cfg.image).map(|v| v.trim_start_matches('v').to_string())
        })
        .map(|v| format!("kubernetesVersion: v{v}\n"))
        .unwrap_or_default()
}

/// `all` = show clusters with every node stopped as well.
///
/// The default hides them, the same split `docker ps` / `ps -a` makes. The
/// reason is the same too: a host that has provisioned clusters over months
/// answers "what is running now" badly when the answer sits buried among a
/// dozen stopped ones. Nothing is lost -- the count of what was hidden is
/// printed, so the listing never pretends the others do not exist.
pub(crate) fn list(store: &Store, all: bool, output: super::output::OutputFormat) -> Result<()> {
    use std::collections::BTreeMap;
    let mut clusters: BTreeMap<String, Vec<Container>> = BTreeMap::new();
    for mut c in store.list()? {
        let Some(name) = c.labels.get("io.x-k8s.kind.cluster").cloned() else {
            continue;
        };
        super::container::reconcile_and_persist(store, &mut c);
        clusters.entry(name).or_default().push(c);
    }
    // ------------------------------------------------------------------
    //  VM-based clusters, which this listing did not see at all
    // ------------------------------------------------------------------
    // MEASURED 2026-09-10: `get clusters` printed "(no clusters)" on a machine
    // where `vm ls` showed nine VMs forming four clusters. Everything above
    // derives membership from the `io.x-k8s.kind.cluster` LABEL, which only
    // kind-mode nodes (containers) carry -- and `cluster kubeadm` provisions
    // VMs.
    //
    // So the listing was right about what it looked at and wrong about what it
    // said. "No clusters" and "no clusters OF THE KIND I know" are different
    // claims, and only the second one was true.
    //
    // Membership comes from the naming convention `cluster kubeadm` already
    // commits to and that `vm ls` already reads for its ROLE column:
    // `<cluster>-cp<N>` and `<cluster>-w<N>`. Deriving it, rather than keeping a
    // registry, is the same reasoning `cluster prune` states: a registry drifts,
    // the trace cannot.
    let vm_clusters = vm_clusters(&super::util::state_root());

    let json = output == super::output::OutputFormat::Json;
    if clusters.is_empty() && vm_clusters.is_empty() && !json {
        println!(
            "{}",
            super::po::t("(no clusters — create one with `delonix cluster create`)")
        );
        return Ok(());
    }

    // The `last restart` comes from the EVENT LOG (the `Container` does not count restarts):
    // the most recent `start`/`die` of each node. It is the proof that the log serves for
    // more than `system events`.
    let evs = delonix_node::events::read(&super::util::state_root());

    // `output::Table` measures the columns by content — a long name like
    // `kitamba-benguela-81` stops pushing the other columns out of
    // alignment (which the fixed-width `println!` did). Full names,
    // not abbreviated.
    let (mut shown, mut hidden) = (0usize, 0usize);
    let mut incomplete: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut t = super::output::Table::new(&[
        "NAME",
        // Two different things share this list and they are not interchangeable:
        // a `kind` cluster is containers on this host, a `vm` cluster is virtual
        // machines. Half the columns below can only be answered for one of them,
        // and a reader who cannot tell which is which reads the dashes as
        // breakage.
        "MODE",
        "STATE",
        "CONTROL-PLANES",
        "WORKERS",
        "API PORT",
        "UPTIME",
        "LAST RESTART",
        "CRI SOCKET",
        "K8S VERSION",
    ]);
    for (name, nodes) in clusters {
        let cp: Vec<&Container> = nodes
            .iter()
            .filter(|c| {
                c.labels
                    .get("io.x-k8s.kind.role")
                    .map(|r| r == "control-plane")
                    .unwrap_or(false)
            })
            .collect();
        let workers = kube_nodes(&nodes) - cp.len();
        let running = nodes
            .iter()
            .filter(|c| matches!(c.status, delonix_model::records::Status::Running))
            .count();
        if !all && running == 0 {
            hidden += 1;
            continue;
        }
        shown += 1;
        // After the hide: a stopped cluster is never probed, and only a
        // cluster that is shown pays for the look inside its control-plane.
        let observed = observe(&name, &nodes);
        if observed == ClusterState::Incomplete {
            incomplete.push(name.clone());
        }
        let state = observed.label();

        let api = published_api_port(&nodes).unwrap_or_else(|| "-".into());

        let uptime = cp
            .first()
            .and_then(|c| c.pid)
            .and_then(node_uptime_secs)
            .map(fmt_dur)
            .unwrap_or_else(|| "-".into());

        // The most recent restart of ANY node of the cluster.
        let ids: Vec<&str> = nodes.iter().map(|c| c.id.as_str()).collect();
        let last = evs
            .iter()
            .filter(|e| ids.contains(&e.id.as_str()) && (e.action == "start" || e.action == "die"))
            .map(|e| e.ts)
            .max()
            .map(delonix_node::fmt_local_ts)
            .unwrap_or_else(|| "—".into());

        // The CRI socket is what we WROTE into the cluster's kubeadm.conf — it is read
        // from there (the shared dir), instead of guessing or paying for an `exec`.
        let cri = std::fs::read_to_string(cluster_dir(&name).join("kubeadm.conf"))
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.trim_start().starts_with("criSocket:"))
                    .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
            })
            .unwrap_or_else(|| "-".into());

        let k8s_version = cp
            .first()
            .and_then(|c| k8s_version_from_image(&c.image))
            .unwrap_or_else(|| "-".into());

        rows.push(vec![
            name.clone(),
            "kind".to_string(),
            state,
            cp.len().to_string(),
            workers.to_string(),
            api,
            uptime,
            last,
            cri,
            k8s_version,
        ]);
    }

    // The dashes below are deliberate and each one has a reason, not a gap:
    //
    //   API PORT      READ from the cluster's own kubeconfig (`vm_api_port`):
    //                 the real endpoint the cluster hands kubectl, which is why
    //                 it is a value here and not a guess. `-` only when no
    //                 kubeconfig is cached (a cluster created elsewhere).
    //   LAST RESTART  the event log records CONTAINER lifecycle. A VM restart
    //                 leaves no entry in it, and inventing one from `started_unix`
    //                 would report a boot as a restart.
    //   CRI SOCKET    lives in the node's `kubeadm.conf`, on the VM — this `ls`
    //   K8S VERSION   is a cheap LOCAL listing that does not SSH the nodes, and a
    //                 VM cluster caches neither value here (unlike a kind one,
    //                 whose node is a local container). Reading them would mean a
    //                 round-trip per node on every `ls`; left `-` instead.
    //
    // Printing `-` for something genuinely unknown is the point: guessing a
    // value would make this table look more informed than it is.
    for (name, vms) in vm_clusters {
        let total = vms.len();
        let cps = vms
            .iter()
            .filter(|(_, role, _)| *role == "control-plane")
            .count();
        let running = vms.iter().filter(|(_, _, running)| *running).count();
        let state = if running == total {
            "up".to_string()
        } else {
            format!("{running}/{total} up")
        };

        if !all && running == 0 {
            hidden += 1;
            continue;
        }
        shown += 1;
        let uptime = vms
            .iter()
            .filter(|(_, role, _)| *role == "control-plane")
            .find_map(|(started, _, _)| *started)
            // `output::now_unix` + `saturating_sub`, the same pair `fmt_vm_uptime`
            // in `vm.rs` uses. A clock that went backwards gives 0, not a
            // gigantic uptime from an underflow.
            .map(|s| fmt_dur(super::output::now_unix().saturating_sub(s)))
            .unwrap_or_else(|| "-".into());
        let cri = std::fs::read_to_string(cluster_dir(&name).join("kubeadm.conf"))
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.trim_start().starts_with("criSocket:"))
                    .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
            })
            .unwrap_or_else(|| "-".into());
        let api = vm_api_port(&name);
        rows.push(vec![
            name,
            "vm".to_string(),
            state,
            cps.to_string(),
            (total - cps).to_string(),
            api,
            uptime,
            "—".to_string(),
            cri,
            "-".to_string(),
        ]);
    }

    if json {
        let rows: Vec<_> = rows.iter().map(|r| cluster_json(r)).collect();
        return super::output::print_json(&rows);
    }
    // Everything there is was filtered out: say THAT, not "no clusters".
    // The two claims are different and only one of them is true here.
    if shown == 0 {
        println!(
            "{}",
            super::po::tf(
                "(no cluster running — {n} stopped; `delonix cluster ls -A` shows them)",
                &[("n", &hidden.to_string())],
            )
        );
        return Ok(());
    }

    rows.into_iter().for_each(|r| {
        t.row(r);
    });
    t.print();
    for name in &incomplete {
        println!(
            "{}",
            super::po::tf(
                "{name}: its create stopped before kubeadm ran — `delonix cluster destroy {name}` removes it",
                &[("name", name)],
            )
        );
    }
    Ok(())
}

/// One row of [`list`] as JSON: what the table prints as a dash is `null`.
fn cluster_json(row: &[String]) -> serde_json::Value {
    const KEYS: [&str; 10] = [
        "name",
        "mode",
        "state",
        "control_planes",
        "workers",
        "api_port",
        "uptime",
        "last_restart",
        "cri_socket",
        "k8s_version",
    ];
    let value = |v: &String| match v.parse::<u64>() {
        Ok(n) => n.into(),
        Err(_) if v == "-" || v == "—" => serde_json::Value::Null,
        Err(_) => v.clone().into(),
    };
    KEYS.iter()
        .zip(row)
        .map(|(k, v)| {
            (
                k.to_string(),
                if *k == "name" {
                    v.clone().into()
                } else {
                    value(v)
                },
            )
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// One VM cluster's nodes: `(started_unix, role, running)` each.
///
/// Named because clippy is right that the bare type is unreadable where it is
/// used, and it appears in both the signature and the local.
type VmClusterNodes = Vec<(Option<u64>, &'static str, bool)>;

/// The VM-based clusters on this host: name -> (started_unix, role, running).
///
/// Reads the naming convention `cluster kubeadm` commits to and `vm ls` already
/// reads for its ROLE column. A VM outside it -- created standalone, or by
/// something that is not this engine -- belongs to no cluster and is skipped,
/// never guessed into one.
///
/// A cluster provisioned entirely outside the engine (Ansible, for instance)
/// does not appear here and cannot: it leaves no trace the engine owns. That is
/// the boundary behind `cluster health` answering `no such cluster kind` for
/// one of those.
fn vm_clusters(base: &std::path::Path) -> std::collections::BTreeMap<String, VmClusterNodes> {
    use std::collections::BTreeMap;
    let mut out: BTreeMap<String, VmClusterNodes> = BTreeMap::new();
    let Ok(vms) = delonix_vm::list(base) else {
        // A machine with no VM backend at all is not an error for a LISTING --
        // it just has no VM clusters. Failing here would make `get clusters`
        // useless on a host that only ever runs kind mode.
        return out;
    };
    for vm in vms {
        // The convention is decoded in ONE place (`vm::vm_cluster_member`),
        // which the ROLE column of `vm ls` reads too. A VM outside it belongs
        // to no cluster and is skipped, never guessed into one.
        let Some((prefix, role)) = super::vm::vm_cluster_member(&vm.name) else {
            continue;
        };
        let running = matches!(vm.status, delonix_model::records::Status::Running);
        out.entry(prefix.to_string())
            .or_default()
            .push((vm.started_unix, role, running));
    }
    out
}

/// `delonix describe kubernetesclusters <name>` — the per-cluster detail
/// `list()` never had (only the one-row-per-cluster summary). Reuses the same
/// derivation `list()` already does (membership by the
/// `io.x-k8s.kind.cluster` label, role by `io.x-k8s.kind.role`, uptime/last
/// restart the same way) rather than inventing a second way to compute them.
pub(crate) fn describe(store: &Store, name: &str) -> Result<()> {
    // `cluster_nodes` itself errors `NotFound` for an unknown name — it can
    // only return a name it found at least one container under.
    let (_, nodes) = cluster_nodes(store, Some(name))?;
    let cp: Vec<&Container> = nodes
        .iter()
        .filter(|c| {
            c.labels
                .get("io.x-k8s.kind.role")
                .map(|r| r == "control-plane")
                .unwrap_or(false)
        })
        .collect();
    let state = observe(name, &nodes);
    let api = published_api_port(&nodes).unwrap_or_else(|| "-".into());
    let uptime = cp
        .first()
        .and_then(|c| c.pid)
        .and_then(node_uptime_secs)
        .map(fmt_dur)
        .unwrap_or_else(|| "-".into());
    let evs = delonix_node::events::read(&super::util::state_root());
    let ids: Vec<&str> = nodes.iter().map(|c| c.id.as_str()).collect();
    let last = evs
        .iter()
        .filter(|e| ids.contains(&e.id.as_str()) && (e.action == "start" || e.action == "die"))
        .map(|e| e.ts)
        .max()
        .map(delonix_node::fmt_local_ts)
        .unwrap_or_else(|| "—".into());
    let kubeconfig = kubeconfig_path(name);

    let mut d = super::output::Describe::new();
    d.field("Name", name);
    d.field(
        "State",
        format!("{} — {}", state.label(), state.narration()),
    );
    d.field("API port", api);
    d.field("Uptime", uptime);
    d.field("Last restart", last);
    d.field(
        "Kubeconfig",
        if kubeconfig.exists() {
            kubeconfig.display().to_string()
        } else {
            "-".to_string()
        },
    );
    let node_lines: Vec<String> = nodes
        .iter()
        .map(|c| {
            let role = c
                .labels
                .get("io.x-k8s.kind.role")
                .cloned()
                .unwrap_or_else(|| "worker".into());
            format!("{} ({role}, {:?})", c.name, c.status)
        })
        .collect();
    d.list("Nodes", &node_lines);
    d.print();
    Ok(())
}

/// Parses `kubectl get --raw=/readyz?verbose` — a fixed text format
/// (`[+]check ok` / `[-]check failed: reason`, one final `readyz check
/// passed`/`readyz check failed` line), pure so the two failure shapes below
/// are testable without a cluster.
fn parse_readyz(raw: &str) -> (bool, Vec<(String, bool)>) {
    let mut checks = Vec::new();
    let mut ok = false;
    for line in raw.lines() {
        if let Some(name) = line.strip_prefix("[+]") {
            checks.push((name.to_string(), true));
        } else if let Some(name) = line.strip_prefix("[-]") {
            checks.push((name.to_string(), false));
        } else if line.contains("readyz check passed") {
            ok = true;
        }
    }
    (ok, checks)
}

/// `delonix cluster health <name>` — only kind-mode clusters (same boundary
/// `describe`/`kubeconfig` already have: an SSH-provisioned `cluster apply`
/// target has no container registry to exec into). Never needs `kubectl` on
/// THIS host — it runs where the golden image already installed it, inside
/// the control-plane node, the same way the kubeadm preflight already does
/// (`node_exec_capture`, used by `wait_in_node`).
pub(crate) fn health(store: &Store, name: Option<&str>) -> Result<()> {
    let (name, nodes) = cluster_nodes(store, name)?;
    let cp = nodes
        .iter()
        .find(|c| {
            c.labels
                .get("io.x-k8s.kind.role")
                .map(|r| r == "control-plane")
                .unwrap_or(false)
        })
        .ok_or_else(|| Error::Invalid(format!("cluster '{name}' has no control-plane node")))?;

    let (rc, raw) = node_exec_capture(
        cp,
        "KUBECONFIG=/etc/kubernetes/admin.conf kubectl get --raw='/readyz?verbose'",
    )?;
    if rc != 0 {
        return Err(Error::Invalid(format!(
            "cluster '{name}': control-plane did not answer /readyz (exit {rc}): {}",
            raw.trim()
        )));
    }
    let (ready, checks) = parse_readyz(&raw);

    let (_, nodes_raw) = node_exec_capture(
        cp,
        "KUBECONFIG=/etc/kubernetes/admin.conf kubectl get nodes --no-headers -o wide",
    )?;
    let mut all_ready = true;
    let node_lines: Vec<String> = nodes_raw
        .lines()
        .map(|l| {
            let cols: Vec<&str> = l.split_whitespace().collect();
            let (node_name, status) = (
                cols.first().copied().unwrap_or("?"),
                cols.get(1).copied().unwrap_or("?"),
            );
            // The DISPLAYED status stays verbatim — `Ready,SchedulingDisabled`
            // is what an operator wants to read. Only the VERDICT uses the
            // shared predicate, so a cordoned node no longer makes a healthy
            // cluster describe itself as "NOT ready".
            if !super::net_profiles_install::node_line_is_ready(l) {
                all_ready = false;
            }
            format!("{node_name} ({status})")
        })
        .collect();

    let mut d = super::output::Describe::new();
    d.field("Cluster", name);
    d.field("Control-plane", if ready { "ready" } else { "NOT ready" });
    d.section("Checks");
    for (check, ok) in &checks {
        d.item(format!("{} {check}", if *ok { "✓" } else { "✗" }));
    }
    d.list("Nodes", &node_lines);
    d.print();

    if !ready || !all_ready {
        std::process::exit(1);
    }
    Ok(())
}

/// Removes this cluster's entries from the user's kubeconfig. Best-effort and
/// idempotent: a cluster that never got to install a context is not an error.
fn remove_kubecontext(cluster: &str) -> Result<()> {
    let Some(dest) = user_kubeconfig_path() else {
        return Ok(());
    };
    remove_kubecontext_at(&dest, &context_name(cluster))
}

/// [`remove_kubecontext`] against an explicit kubeconfig and an explicit entry
/// name. Split out so the leftover collection can be driven over a temporary
/// file instead of the operator's real `~/.kube/config`, and because the name
/// is the whole difference between the two conventions this cleanup has to
/// cover — in kind mode all three entries share one name, which is why this
/// takes the entry name and not a cluster name.
fn remove_kubecontext_at(dest: &std::path::Path, name: &str) -> Result<()> {
    use serde_yaml::Value;
    let Ok(txt) = std::fs::read_to_string(dest) else {
        return Ok(());
    };
    if txt.trim().is_empty() {
        return Ok(());
    }
    let mut cfg: Value = serde_yaml::from_str(&txt).map_err(|e| {
        Error::Invalid(format!(
            "{} {}: {e}",
            dest.display(),
            super::po::t("is not valid YAML")
        ))
    })?;
    let mut changed = false;
    for key in ["clusters", "users", "contexts"] {
        if let Some(seq) = cfg.get_mut(key).and_then(|v| v.as_sequence_mut()) {
            let before = seq.len();
            seq.retain(|e| e.get("name").and_then(|n| n.as_str()) != Some(name));
            changed |= seq.len() != before;
        }
    }
    // If the current context was ours, leaving it pointing to a context that no
    // longer exists would make kubectl fail at EVERYTHING — remove it.
    if cfg.get("current-context").and_then(|v| v.as_str()) == Some(name) {
        if let Some(m) = cfg.as_mapping_mut() {
            m.remove(Value::from("current-context"));
        }
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    let out = serde_yaml::to_string(&cfg).map_err(|e| Error::Invalid(e.to_string()))?;
    let tmp = dest.with_extension("delonix.tmp");
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {

    /// Runs the in-node CNI script against a fake `kubectl` that fails `fails`
    /// times (printing an apiserver error) before succeeding. Returns the exit
    /// code, the combined output and how many times kubectl ran.
    fn run_kindnet_script(fails: u32, attempts: u32) -> (i32, String, u32) {
        let (code, out, ran, _) = run_apply_script(
            "subnet: {{ .PodSubnet }}\n",
            |m| kindnet_apply_script(m, "10.244.0.0/16", attempts),
            fails,
        );
        (code, out, ran)
    }

    /// Runs an in-node apply script (built by `script` from the manifest's
    /// path) against a fake `kubectl` that fails `fails` times before
    /// succeeding, with `body` as the manifest. Returns the exit code, the
    /// combined output, how many times kubectl ran, and what the last
    /// `kubectl apply -f -` read on its stdin.
    fn run_apply_script(
        body: &str,
        script: impl Fn(&str) -> String,
        fails: u32,
    ) -> (i32, String, u32, String) {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("manifest.yaml");
        std::fs::write(&manifest, body).unwrap();
        let count = dir.path().join("count");
        let applied = dir.path().join("applied");
        let kubectl = dir.path().join("kubectl");
        std::fs::write(
            &kubectl,
            format!(
                "#!/bin/sh\nn=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}\n\
                 cat > {a}\n\
                 if [ \"$n\" -le {fails} ]; then echo 'The connection to the server 172.18.0.2:6443 was refused' >&2; exit 1; fi\n\
                 echo applied\n",
                c = count.display(),
                a = applied.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&kubectl, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The script sleeps 2 s between attempts; a test does not need to.
        let script = script(&manifest.display().to_string()).replace("sleep 2", "sleep 0");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{{ {script} ; }} 2>&1"))
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .output()
            .unwrap();
        let ran = std::fs::read_to_string(&count)
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0);
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            ran,
            std::fs::read_to_string(&applied).unwrap_or_default(),
        )
    }

    /// #1334: on `fuse-overlayfs` the directory containerd announces as `imageFs`
    /// has to lead to the one the snapshotter writes to. Runs the script against
    /// a fake node tree, twice, because a second run must change nothing.
    #[test]
    fn an_overlay_is_handed_over_with_the_base_it_names() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |p: &str| tmp.path().join("src").join(p);
        let put = |p: &str, text: &str| {
            std::fs::create_dir_all(at(p).parent().unwrap()).unwrap();
            std::fs::write(at(p), text).unwrap();
        };
        put("base/kustomization.yaml", "resources: [c.yaml, ../shared]");
        put("base/c.yaml", "c");
        put("base/notes.txt", "not named");
        put(
            "shared/kustomization.yml",
            "resources: [../base]\nnamespace: base",
        );
        let overlay = "resources: [../../base, https://h/x.yaml, absent.yaml]\n\
            patches: [{path: p.yaml}, {patch: '- op: add'}]\n\
            configMapGenerator: [{name: m, files: [k=m.txt]}]\n";
        put("overlays/prod/kustomization.yaml", overlay);
        put("overlays/prod/p.yaml", "p");
        put("overlays/prod/m.txt", "m");
        put("other/secret.yaml", "not named");
        let run = |n: u32, line: &[&str]| {
            let args: Vec<String> = line.iter().map(|a| a.to_string()).collect();
            let dir = tmp.path().join(format!(".kubectl-{n}"));
            super::hand_over_files(&args, &dir).map(|a| a.join(" "))
        };
        let prod = at("overlays/prod").display().to_string();
        assert_eq!(
            run(1, &["apply", "-k", &prod]).unwrap(),
            "apply -k /kind/delonix/.kubectl-1/1/overlays/prod"
        );
        let copy = tmp.path().join(".kubectl-1/1");
        for there in [
            "base/c.yaml",
            "base/kustomization.yaml",
            "shared/kustomization.yml",
            "overlays/prod/p.yaml",
            "overlays/prod/m.txt",
        ] {
            assert!(copy.join(there).is_file(), "{there}");
        }
        assert!(!copy.join("base/notes.txt").exists() && !copy.join("other").exists());
        assert_eq!(
            run(2, &["kustomize", &prod, "--enable-helm"]).unwrap(),
            "kustomize /kind/delonix/.kubectl-2/1/overlays/prod --enable-helm"
        );
        let remote = ["kustomize", "github.com/o/r?ref=v1"];
        assert_eq!(run(3, &remote).unwrap(), remote.join(" "));
        assert!(run(4, &["kustomize", &prod, "-o", "f"]).is_err());
    }

    #[test]
    fn a_kubectl_in_the_node_is_given_the_files_of_this_host() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dir) = (tmp.path().join("m"), tmp.path().join(".kubectl-1"));
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.yaml"), "a").unwrap();
        std::fs::write(src.join("sub/b.yaml"), "b").unwrap();
        let (m, a) = (src.display(), src.join("a.yaml"));
        let run = |line: String| {
            let args: Vec<String> = line.split(' ').map(String::from).collect();
            super::hand_over_files(&args, &dir).map(|a| a.join(" "))
        };
        let node = "/kind/delonix/.kubectl-1";
        assert_eq!(
            run(format!("-n x apply -f {},- --filename={m}", a.display())).unwrap(),
            format!("-n x apply -f {node}/1/a.yaml,- --filename={node}/2/m")
        );
        assert_eq!(std::fs::read(dir.join("2/m/sub/b.yaml")).unwrap(), b"b");
        assert_eq!(
            run(format!("create cm c --from-file=k={}", a.display())).unwrap(),
            format!("create cm c --from-file=k={node}/1/a.yaml")
        );
        for same in [
            "logs -f web",
            "exec p -- sh -f x",
            "apply -f https://h/x.yaml",
        ] {
            assert_eq!(run(same.into()).unwrap(), same);
        }
        let missing = run("apply -f /nosuch.yaml".into()).unwrap_err();
        assert_eq!(super::super::exitcode::for_error(&missing), 4, "{missing}");
        let verb = |l: &str| {
            let args: Vec<String> = l.split(' ').map(String::from).collect();
            super::kubectl_verb(&args).map(String::from)
        };
        assert_eq!(verb("-n proxy get pod").as_deref(), Some("get"));
    }

    #[test]
    fn the_announced_image_fs_leads_to_the_fuse_overlayfs_root() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib");
        std::fs::create_dir_all(lib.join("containerd")).unwrap();
        std::fs::create_dir_all(lib.join("containerd-fuse-overlayfs/snapshots")).unwrap();
        let config = dir.path().join("config.toml");
        let announced = lib.join("containerd/io.containerd.snapshotter.v1.fuse-overlayfs");
        let run = |snapshotter: &str| {
            std::fs::write(
                &config,
                format!(
                    "[proxy_plugins.\"fuse-overlayfs\"]\n  type = \"snapshot\"\n\
                     [plugins.\"io.containerd.grpc.v1.cri\".containerd]\n  \
                     snapshotter = \"{snapshotter}\"\n"
                ),
            )
            .unwrap();
            let script =
                link_fuse_overlayfs_root_script(config.to_str().unwrap(), lib.to_str().unwrap());
            assert!(std::process::Command::new("sh")
                .args(["-c", &script])
                .status()
                .unwrap()
                .success());
        };
        // The proxy plugin is always declared; what decides is the snapshotter.
        run("overlayfs");
        assert!(announced.symlink_metadata().is_err(), "nothing to link");
        run("fuse-overlayfs");
        assert!(announced.join("snapshots").is_dir(), "it must be followed");
        run("fuse-overlayfs");
        assert!(
            !lib.join("containerd-fuse-overlayfs/containerd-fuse-overlayfs")
                .exists(),
            "a second run linked inside the directory"
        );
    }

    /// B11: the storage manifest reaches `kubectl apply` exactly as the node
    /// image wrote it — the StorageClass and its default-class annotation
    /// included — after the same bounded retry the CNI gets.
    #[test]
    fn the_storage_manifest_is_applied_verbatim_after_a_refused_apiserver() {
        let body = "kind: StorageClass\nmetadata:\n  name: standard\n  annotations:\n    \
                    storageclass.kubernetes.io/is-default-class: \"true\"\n\
                    provisioner: rancher.io/local-path\n";
        let (code, _, ran, applied) = run_apply_script(body, |m| storage_apply_script(m, 60), 2);
        assert_eq!(
            code, 0,
            "two refused applies then one that passes must succeed"
        );
        assert_eq!(ran, 3, "kubectl must have been retried until it passed");
        assert_eq!(applied, body, "the manifest must be applied unchanged");
    }

    #[test]
    fn a_storage_apply_that_never_passes_fails_with_kubectls_own_message() {
        let (code, out, ran, _) = run_apply_script(
            "kind: StorageClass\n",
            |m| storage_apply_script(m, 3),
            u32::MAX,
        );
        assert_ne!(code, 0);
        assert_eq!(ran, 3, "bounded: exactly the attempts asked for");
        assert!(
            out.contains("connection to the server") && out.contains("was refused"),
            "the reason must reach node_must's error, got: {out:?}"
        );
    }

    /// Both create paths install it: a single control-plane and HA alike.
    /// Without the call the cluster comes up with no StorageClass at all and
    /// every unnamed PVC stays `Pending` — the defect this guards.
    #[test]
    fn both_create_paths_install_the_default_storage_class() {
        let src = include_str!("kindmode.rs");
        for f in ["fn create_single(", "fn create_ha("] {
            let start = src.find(f).unwrap_or_else(|| panic!("{f} not found"));
            let body = &src[start..];
            // The function ends where the next top-level item starts.
            let end = ["\nfn ", "\npub(crate) fn ", "\npub fn "]
                .iter()
                .filter_map(|next| body[1..].find(next))
                .min()
                .unwrap();
            let body = &body[..=end];
            assert!(
                body.contains("install_default_storage("),
                "{f} must install the default StorageClass"
            );
            let cni = body.find("kindnet_apply_script(").unwrap();
            let sc = body.find("install_default_storage(").unwrap();
            assert!(
                cni < sc,
                "{f}: the StorageClass goes in after the CNI, as kind does"
            );
        }
    }

    #[test]
    fn the_cni_apply_survives_an_apiserver_that_is_not_answering_yet() {
        let (code, _, ran) = run_kindnet_script(2, 60);
        assert_eq!(
            code, 0,
            "two refused applies then one that passes must succeed"
        );
        assert_eq!(ran, 3, "kubectl must have been retried until it passed");
    }

    #[test]
    fn a_cni_apply_that_never_passes_fails_with_kubectls_own_message() {
        let (code, out, ran) = run_kindnet_script(u32::MAX, 3);
        assert_ne!(code, 0);
        assert_eq!(ran, 3, "bounded: exactly the attempts asked for");
        assert!(
            out.contains("connection to the server") && out.contains("was refused"),
            "the reason must reach node_must's error, got: {out:?}"
        );
    }

    #[test]
    fn the_cni_script_substitutes_the_pod_subnet() {
        let s = kindnet_apply_script(KINDNET_MANIFEST, "10.244.0.0/16", CNI_APPLY_ATTEMPTS);
        assert!(s.contains("s|{{ .PodSubnet }}|10.244.0.0/16|g"), "{s}");
        assert!(
            !s.contains(">/dev/null"),
            "kubectl's output must not be thrown away: {s}"
        );
    }
    use super::*;

    /// The certificate key is the last 64-hex token of `kubeadm init phase
    /// upload-certs`'s output — the preceding prose ("Using certificate key:")
    /// must not be mistaken for it, and a run that printed none yields `None`.
    #[test]
    fn extract_cert_key_takes_the_64_hex_token() {
        let out = "[upload-certs] Storing the certificates in Secret \"kubeadm-certs\"\n\
                   [upload-certs] Using certificate key:\n\
                   abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789\n";
        assert_eq!(
            extract_cert_key(out).as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
        assert_eq!(extract_cert_key("no key here\n"), None);
        // A 63-char (too short) or non-hex token is not a key.
        assert_eq!(extract_cert_key("zzzz... not hex"), None);
    }

    /// A control-plane join carries the worker's discovery PLUS the `controlPlane`
    /// block (its own apiserver endpoint + the certificate key) — that is what
    /// makes the join a control-plane and not a worker.
    #[test]
    fn cp_join_config_carries_the_control_plane_block() {
        let j = JoinInfo {
            endpoint: "10.0.0.9:6443".to_string(),
            token: "ab.cd".to_string(),
            ca_hash: "sha256:ef".to_string(),
        };
        let y = cp_join_config_yaml(&j, "10.205.29.94", "deadbeef");
        // the LB endpoint, not a CP IP, is the discovery endpoint
        assert!(y.contains("apiServerEndpoint: \"10.0.0.9:6443\""), "{y}");
        assert!(y.contains("kind: JoinConfiguration"), "{y}");
        assert!(y.contains("controlPlane:"), "{y}");
        assert!(y.contains("advertiseAddress: 10.205.29.94"), "{y}");
        assert!(y.contains("certificateKey: \"deadbeef\""), "{y}");
    }

    /// The API PORT column of a VM cluster is read from its kubeconfig's
    /// `server:` URL — the real endpoint, not a guess. A kubeconfig without one
    /// (or with a non-numeric tail) yields `None`, which the caller shows as `-`.
    #[test]
    fn api_port_is_read_from_the_kubeconfig_server_url() {
        let kc = "apiVersion: v1\nclusters:\n- cluster:\n    server: https://10.253.141.83:6443\n";
        assert_eq!(api_port_from_kubeconfig(kc).as_deref(), Some("6443"));
        // No server line → nothing to report.
        assert_eq!(api_port_from_kubeconfig("apiVersion: v1\n"), None);
        // A tail that is not a port is refused rather than shown.
        assert_eq!(
            api_port_from_kubeconfig("    server: https://host/path"),
            None
        );
    }

    /// `cluster load` packs a full copy of the image next to the cluster. The
    /// guard must remove it on EVERY exit, including an early `?` — a failed
    /// pack or `ctr` call used to leave the archive behind.
    #[test]
    fn the_load_archive_is_removed_on_an_early_return() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".load-x.tar");
        let run = || -> std::io::Result<()> {
            let guard = RemoveOnDrop(path.clone());
            std::fs::write(&guard.0, b"partial")?;
            Err(std::io::Error::other("ctr import failed"))
        };
        assert!(run().is_err());
        assert!(!path.exists(), "the archive survived the failure");
    }

    /// Real shape of `kubectl get --raw=/readyz?verbose` on a healthy node —
    /// captured, not guessed, since a wrong shape here would make `cluster
    /// health` always agree with itself.
    #[test]
    fn parse_readyz_reads_a_healthy_control_plane() {
        let raw = "[+]ping ok\n[+]log ok\n[+]etcd ok\n[+]poststarthook/start-kube-apiserver-admission-initializer ok\nreadyz check passed\n";
        let (ok, checks) = parse_readyz(raw);
        assert!(ok);
        assert_eq!(checks.len(), 4);
        assert!(checks.iter().all(|(_, ok)| *ok));
    }

    /// One failed check is enough to flip the verdict, even with every other
    /// check passing — a `health` command that averages checks instead of
    /// requiring all of them would report "mostly fine" on a broken cluster.
    #[test]
    fn parse_readyz_a_single_failed_check_fails_the_whole_thing() {
        let raw = "[+]ping ok\n[-]etcd failed: reason withheld\n[+]log ok\nreadyz check failed\n";
        let (ok, checks) = parse_readyz(raw);
        assert!(!ok);
        assert_eq!(checks.len(), 3);
        assert!(!checks[1].1);
        assert_eq!(checks[1].0, "etcd failed: reason withheld");
    }

    fn fake_node(name: &str, role: &str) -> Container {
        let mut c = Container::new(
            name.to_string(),
            name.to_string(),
            "kindest/node:v1.34.0".into(),
            vec!["/usr/local/bin/entrypoint".into()],
            "max".into(),
        );
        c.labels.insert("io.x-k8s.kind.role".into(), role.into());
        c
    }

    fn probe(api: bool, lines: &[&str]) -> ReadinessProbe {
        ReadinessProbe {
            api,
            node_lines: lines.iter().map(|l| l.to_string()).collect(),
            no_admin_conf: false,
        }
    }

    /// The node of a create that died between booting it and `kubeadm init`.
    fn never_bootstrapped() -> ReadinessProbe {
        ReadinessProbe {
            no_admin_conf: true,
            ..probe(false, &[])
        }
    }

    /// Measured 2026-12-14: a `cluster create` of an HA cluster died after its
    /// first node, and `cluster ls` said `starting` for 12 hours. A node without
    /// `admin.conf` is `incomplete` — unless the create is still running, when
    /// it is the normal minute before `kubeadm init`. And only the node's own
    /// line says so: a probe that could not run (no output) stays `starting`.
    #[test]
    fn a_create_that_died_before_kubeadm_is_incomplete_not_starting() {
        assert_eq!(
            classify(1, 1, Some(&never_bootstrapped()), None, false),
            ClusterState::Incomplete
        );
        assert_eq!(
            classify(1, 1, Some(&never_bootstrapped()), None, true),
            ClusterState::Starting
        );
        assert_eq!(
            classify(1, 1, Some(&probe(false, &[])), None, false),
            ClusterState::Starting
        );
        assert_eq!(classify(1, 1, None, None, false), ClusterState::Starting);
        // A stopped or partial cluster is answered by its counts, as before.
        assert_eq!(
            classify(2, 1, Some(&never_bootstrapped()), None, false),
            ClusterState::Partial {
                running: 1,
                total: 2
            }
        );
        assert_eq!(ClusterState::Incomplete.label(), "incomplete");
        assert_eq!(
            parse_readiness_probe("@no admin.conf\n"),
            never_bootstrapped()
        );
    }

    /// Whatever a dead create left behind, it does not count as one running:
    /// no file, a pid that is not a number, and a pid that is not delonix.
    #[test]
    fn only_a_live_delonix_pid_keeps_a_create_in_progress() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("c1");
        assert!(!create_in_progress_in(&dir));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(CREATE_PID), "not-a-pid").unwrap();
        assert!(!create_in_progress_in(&dir));
        // pid 1 is alive and is never delonix.
        std::fs::write(dir.join(CREATE_PID), "1").unwrap();
        assert!(!create_in_progress_in(&dir));
        {
            let _m = CreateInProgress::mark_in(&dir).unwrap();
            // The test binary is not called `delonix`, so the check stays
            // false here: the file is there, and argv[0] is what decides.
            assert!(dir.join(CREATE_PID).exists());
            assert!(!create_in_progress_in(&dir));
        }
        assert!(
            !dir.join(CREATE_PID).exists(),
            "the marker goes when the create returns"
        );
    }

    #[test]
    fn destroy_says_node_or_nodes_never_node_s() {
        assert_eq!(removed_line("gdg", 1), "cluster 'gdg' removed (1 node)");
        assert_eq!(removed_line("gdg", 3), "cluster 'gdg' removed (3 nodes)");
        assert!(!removed_line("gdg", 0).contains("(s)"));
    }

    /// The table behind the STATE column, row by row. `up` used to be
    /// printed for every row from `Starting` down: the containers were
    /// running, so the cluster was «up», and the next `kubectl` got an EOF.
    #[test]
    fn the_state_follows_the_cluster_from_stopped_to_ready() {
        let cp_ready = "gdg-control-plane Ready control-plane 5d v1.37.0";
        let w_not = "gdg-worker NotReady <none> 5d v1.37.0";
        let w_ready = "gdg-worker Ready <none> 5d v1.37.0";
        assert_eq!(classify(2, 0, None, None, false), ClusterState::Stopped);
        assert_eq!(
            classify(2, 1, None, None, false),
            ClusterState::Partial {
                running: 1,
                total: 2
            }
        );
        // Every container running and no answer: booting, not up.
        assert_eq!(classify(2, 2, None, None, false), ClusterState::Starting);
        assert_eq!(
            classify(2, 2, Some(&probe(false, &[])), None, false),
            ClusterState::Starting
        );
        assert_eq!(
            classify(2, 2, Some(&probe(true, &[cp_ready, w_not])), None, false),
            ClusterState::NotReady { ready: 1, total: 2 }
        );
        assert_eq!(
            classify(2, 2, Some(&probe(true, &[cp_ready, w_ready])), None, false),
            ClusterState::Ready
        );
        // Ready inside, and this host's kubeconfig address does not answer:
        // the `kubectl` here would time out, so it is not `ready`.
        assert_eq!(
            classify(
                2,
                2,
                Some(&probe(true, &[cp_ready, w_ready])),
                Some(false),
                false
            ),
            ClusterState::Unreachable
        );
        assert_eq!(
            classify(
                2,
                2,
                Some(&probe(true, &[cp_ready, w_ready])),
                Some(true),
                false
            ),
            ClusterState::Ready
        );
        // A host failure never hides an inside one: not-ready stays not-ready.
        assert_eq!(
            classify(
                2,
                2,
                Some(&probe(true, &[cp_ready, w_not])),
                Some(false),
                false
            ),
            ClusterState::NotReady { ready: 1, total: 2 }
        );
    }

    /// A node that has not registered yet is not Ready: kubectl listing one
    /// Ready node out of a two-node cluster is `not-ready 1/2`, never `ready`.
    #[test]
    fn a_node_kubectl_does_not_list_yet_counts_as_not_ready() {
        let cp_ready = "gdg-control-plane Ready control-plane 1m v1.37.0";
        assert_eq!(
            classify(2, 2, Some(&probe(true, &[cp_ready])), None, false),
            ClusterState::NotReady { ready: 1, total: 2 }
        );
        // An apiserver that answers with no nodes at all is 0/N, not ready.
        assert_eq!(
            classify(1, 1, Some(&probe(true, &[])), None, false),
            ClusterState::NotReady { ready: 0, total: 1 }
        );
        // A cordoned node is Ready (the shared predicate), as in `cluster health`.
        let cordoned = "gdg-control-plane Ready,SchedulingDisabled control-plane 1m v1.37.0";
        assert_eq!(
            classify(1, 1, Some(&probe(true, &[cordoned])), None, false),
            ClusterState::Ready
        );
    }

    /// The probe's output: the marker line, then the node list. No marker —
    /// an exec that failed, an apiserver that refused, kubectl's own error on
    /// stdout — is an apiserver that did not answer.
    #[test]
    fn the_probe_output_needs_its_marker_to_say_the_apiserver_answered() {
        let ok = format!("{PROBE_API_OK}\nn1 Ready control-plane 1m v1.37.0\n");
        assert_eq!(
            parse_readiness_probe(&ok),
            probe(true, &["n1 Ready control-plane 1m v1.37.0"])
        );
        assert_eq!(parse_readiness_probe(""), probe(false, &[]));
        let refused = "The connection to the server 127.0.0.1:6443 was refused\n";
        assert_eq!(parse_readiness_probe(refused), probe(false, &[]));
    }

    /// The labels are what scripts read: one word, and a count where the
    /// count is the news.
    #[test]
    fn the_state_labels_are_stable_words() {
        assert_eq!(ClusterState::Stopped.label(), "stopped");
        assert_eq!(
            ClusterState::Partial {
                running: 1,
                total: 3
            }
            .label(),
            "partial 1/3"
        );
        assert_eq!(ClusterState::Starting.label(), "starting");
        assert_eq!(
            ClusterState::NotReady { ready: 0, total: 2 }.label(),
            "not-ready 0/2"
        );
        assert_eq!(ClusterState::Unreachable.label(), "unreachable");
        assert_eq!(ClusterState::Ready.label(), "ready");
    }

    #[test]
    fn a_cluster_the_inotify_limit_cannot_hold_is_refused_first() {
        assert!(check_inotify(128, 0, 3).is_ok());
        let e = check_inotify(128, 0, 4).unwrap_err().to_string();
        assert!(e.contains("fs.inotify.max_user_instances=8192"), "{e}");
        assert!(check_inotify(128, 100, 1).is_err());
        assert!(check_inotify(8192, 300, 9).is_ok());
    }

    /// The load balancer of an HA cluster is a container of the cluster and not a
    /// node: counted as one, the cluster read `not-ready 4/5` for ever (#1784).
    #[test]
    fn the_load_balancer_is_not_a_node_and_holds_the_api_port() {
        let mut lb = fake_node("ha-external-load-balancer", LB_ROLE);
        lb.ports = vec!["127.0.0.1:40123:6443/tcp".into()];
        let mut cluster = vec![
            fake_node("ha-control-plane", "control-plane"),
            fake_node("ha-worker", "worker"),
        ];
        assert_eq!(published_api_port(&cluster), None);
        cluster.push(lb);
        assert_eq!(kube_nodes(&cluster), 2);
        assert_eq!(published_api_port(&cluster).as_deref(), Some("40123"));

        let mut single = fake_node("one-control-plane", "control-plane");
        single.ports = vec!["127.0.0.1:40124:6443/tcp".into()];
        assert_eq!(published_api_port(&[single]).as_deref(), Some("40124"));
    }

    #[test]
    fn is_control_plane_reads_the_role_label() {
        assert!(is_control_plane(&fake_node(
            "lab-control-plane",
            "control-plane"
        )));
        assert!(!is_control_plane(&fake_node("lab-worker", "worker")));
        // No label at all (shouldn't happen for a real node, but must not panic
        // or misclassify as control-plane by default — that would make `stop`
        // shut the apiserver down FIRST, the exact ordering bug this exists to avoid).
        assert!(!is_control_plane(&Container::new(
            "x".into(),
            "x".into(),
            "img".into(),
            vec![],
            "max".into()
        )));
    }

    /// REGRESSION: `stop` shuts workers down before the control-plane, and
    /// `start` brings the control-plane up before workers — get this backwards
    /// and a worker either wastes its shutdown retrying a dead apiserver, or
    /// comes back up with nowhere to register against yet.
    #[test]
    fn stop_and_start_order_workers_and_control_plane_oppositely() {
        let mut for_stop = [
            fake_node("lab-control-plane", "control-plane"),
            fake_node("lab-worker", "worker"),
            fake_node("lab-worker2", "worker"),
        ];
        for_stop.sort_by_key(is_control_plane);
        assert_eq!(
            for_stop.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["lab-worker", "lab-worker2", "lab-control-plane"],
            "stop order: workers first, control-plane last"
        );

        let mut for_start = [
            fake_node("lab-worker", "worker"),
            fake_node("lab-worker2", "worker"),
            fake_node("lab-control-plane", "control-plane"),
        ];
        for_start.sort_by_key(|c| !is_control_plane(c));
        assert_eq!(
            for_start
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["lab-control-plane", "lab-worker", "lab-worker2"],
            "start order: control-plane first, workers after"
        );
    }

    /// #807: the control-plane sorts FIRST, so a cluster where only it is up —
    /// the shape left by a `cluster stop` that gave up on one node (DX-8101) —
    /// hit the already-running refusal on the very first iteration. With
    /// `cmd_start(...)?` that aborted the whole command and left every worker
    /// stopped. A skip is a note, never a failure.
    #[test]
    fn nodes_that_were_already_running_are_a_note_and_not_a_failure() {
        let (note, failure) = start_outcome(&["lab-control-plane"], &[]);
        assert!(failure.is_none(), "a skip must not fail the command");
        let note = note.expect("the operator is told which nodes were skipped");
        assert!(note.contains("lab-control-plane"), "{note}");
        assert!(note.contains("already running"), "{note}");
    }

    /// The success path: nothing skipped, nothing failed, and no note invented
    /// for it — a cluster that was entirely stopped starts silently.
    #[test]
    fn a_cluster_that_was_entirely_stopped_reports_nothing() {
        let (note, failure) = start_outcome(&[], &[]);
        assert!(
            note.is_none(),
            "nothing was skipped, so there is nothing to say"
        );
        assert!(failure.is_none());
    }

    /// A node that should have started and did not still fails the command —
    /// and names EVERY one, because stopping at the first hides how many are
    /// really broken. That was the other half of the old `?`.
    #[test]
    fn every_node_that_failed_to_start_is_named_in_the_failure() {
        let failed = vec![
            "lab-worker: boom".to_string(),
            "lab-worker2: also boom".to_string(),
        ];
        let (_, failure) = start_outcome(&[], &failed);
        let msg = failure
            .expect("real failures must fail the command")
            .to_string();
        assert!(msg.contains("lab-worker:"), "{msg}");
        assert!(
            msg.contains("lab-worker2:"),
            "the second failure must not be swallowed: {msg}"
        );
        assert!(msg.contains('2'), "the count is the failures: {msg}");
    }

    /// Both at once: one node was already up, another genuinely failed. The
    /// skip is still only a note, and the command still fails for the one that
    /// deserves it.
    #[test]
    fn a_skip_and_a_failure_together_keep_their_separate_meanings() {
        let (note, failure) =
            start_outcome(&["lab-control-plane"], &["lab-worker: boom".to_string()]);
        let note = note.expect("the skip is still reported");
        assert!(note.contains("lab-control-plane"), "{note}");
        let msg = failure.expect("the real failure still fails").to_string();
        assert!(msg.contains("lab-worker"), "{msg}");
        assert!(
            !msg.contains("lab-control-plane"),
            "a skipped node is not a failure: {msg}"
        );
    }

    /// No `systemd-run` on the host (or any other reason the wrapper itself
    /// can't even be spawned) must fall through cleanly to `None` — the
    /// caller's job is to fall back to the plain, pre-existing error message,
    /// never to panic or hang trying.
    #[test]
    fn reexec_under_delegated_scope_returns_none_when_the_wrapper_is_missing() {
        assert_eq!(
            reexec_under_delegated_scope("delonix-test-binary-that-does-not-exist-anywhere"),
            None
        );
    }

    /// The re-exec'd process's exit code has to become `create`'s exit code —
    /// `/bin/true`/`/bin/false` stand in for `systemd-run` here precisely
    /// because they ignore whatever args are thrown at them and always exit
    /// with a fixed, known code, so this exercises the plumbing without
    /// needing a real systemd user session (or root) to run against.
    #[test]
    fn reexec_under_delegated_scope_propagates_the_child_exit_code() {
        assert_eq!(reexec_under_delegated_scope("/bin/true"), Some(0));
        assert_eq!(reexec_under_delegated_scope("/bin/false"), Some(1));
    }

    #[test]
    fn load_by_id_registers_the_images_own_tag_never_the_id() {
        let mk = |tags: &[&str]| delonix_oci::image::Image {
            id: "sha256:6769dc3a703c00".into(),
            repo_tags: tags.iter().map(|t| t.to_string()).collect(),
            layers: vec![],
            config: delonix_oci::image::ImageConfig::default(),
            created_unix: 0,
        };
        let one = mk(&["docker.io/library/nginx:1.27.5-alpine"]);
        assert_eq!(
            load_ref_name("6769dc3a703c", &one).unwrap(),
            "docker.io/library/nginx:1.27.5-alpine"
        );
        assert_eq!(
            load_ref_name("nginx:1.27.5-alpine", &one).unwrap(),
            "docker.io/library/nginx:1.27.5-alpine"
        );
        // #1081 + #1099: a digest-pinned tag loads under the tag, by name and by id.
        let pinned = mk(&[
            "docker.io/library/python:3.12@sha256:44cf",
            "docker.io/library/python@sha256:44cf",
        ]);
        assert_eq!(
            load_ref_name("docker.io/library/python:3.12", &pinned).unwrap(),
            "docker.io/library/python:3.12"
        );
        assert_eq!(
            load_ref_name("6769dc3a703c", &pinned).unwrap(),
            "docker.io/library/python:3.12"
        );
        let none = mk(&["docker.io/library/python@sha256:44cf"]);
        assert!(load_ref_name("6769dc3a703c", &none)
            .unwrap_err()
            .to_string()
            .contains("no name:tag"));
        let two = mk(&["a:1", "b:2"]);
        assert!(load_ref_name("6769dc3a703c", &two)
            .unwrap_err()
            .to_string()
            .contains("several tags"));
    }

    #[test]
    fn containerd_ref_normalizes_like_docker_does() {
        // The bug this exists for: the short name imports fine and the kubelet
        // still says ErrImageNeverPull, because the CRI looks up the normalized
        // form. A Deployment saying `image: nginx:alpine` must MATCH.
        assert_eq!(
            containerd_ref("nginx:alpine"),
            "docker.io/library/nginx:alpine"
        );
        // No tag → `:latest`, same rule the store already applies.
        assert_eq!(
            containerd_ref("delonix-web"),
            "docker.io/library/delonix-web:latest"
        );
        // A user/org namespace is Docker Hub, but NOT `library/`.
        assert_eq!(containerd_ref("myorg/app:1"), "docker.io/myorg/app:1");
        // An explicit registry is left ALONE — rewriting it would point the node
        // somewhere else entirely.
        assert_eq!(
            containerd_ref("10.232.67.14:5000/delonix-web:v1"),
            "10.232.67.14:5000/delonix-web:v1"
        );
        assert_eq!(containerd_ref("ghcr.io/org/app:2"), "ghcr.io/org/app:2");
        assert_eq!(
            containerd_ref("localhost:5000/app:3"),
            "localhost:5000/app:3"
        );
    }

    #[test]
    fn worker_names_follow_the_kind_convention() {
        // The first does NOT carry a number — it is `-worker`, not `-worker1`.
        assert_eq!(worker_name("c", 1), "c-worker");
        assert_eq!(worker_name("c", 2), "c-worker2");
        assert_eq!(worker_name("c", 3), "c-worker3");
    }

    #[test]
    fn parse_join_extracts_endpoint_token_and_hash() {
        let line = "kubeadm join 10.217.227.44:6443 --token d9rxyc.0nlg8oq9xc53v4r1 \
                     --discovery-token-ca-cert-hash sha256:4ff6978e882b82bba8ec70ca603c13db";
        let j = parse_join_command(line).unwrap();
        assert_eq!(j.endpoint, "10.217.227.44:6443");
        assert_eq!(j.token, "d9rxyc.0nlg8oq9xc53v4r1");
        assert_eq!(j.ca_hash, "sha256:4ff6978e882b82bba8ec70ca603c13db");
    }

    #[test]
    fn parse_join_tolerates_spaces_and_line_breaks() {
        // The real `--print-join-command` comes with `\` and a newline in the middle.
        let line = "kubeadm join 10.0.0.2:6443 --token ab.cd \\\n\t--discovery-token-ca-cert-hash sha256:ef \n";
        let j = parse_join_command(line).unwrap();
        assert_eq!(j.endpoint, "10.0.0.2:6443");
        assert_eq!(j.ca_hash, "sha256:ef");
    }

    #[test]
    fn parse_join_rejects_incomplete_line() {
        assert!(parse_join_command("kubeadm join 1.2.3.4:6443 --token ab.cd").is_err());
        assert!(
            parse_join_command("kubeadm join --token ab.cd --discovery-token-ca-cert-hash x")
                .is_err()
        );
        assert!(parse_join_command("").is_err());
    }

    /// Both kind configs answer `systemd` while `delonix-cri` answers `cgroupfs`
    /// to the same question (ADR 0038). Opposite answers from one product are a
    /// bug on sight unless the reason travels with them, so the reason is pinned
    /// to the LINE: a comment somewhere else in the file would not be read by
    /// whoever is comparing the two paths.
    #[test]
    fn each_kind_cgroup_driver_says_why_it_differs_from_the_cri() {
        const SRC: &str = include_str!("kindmode.rs");
        let lines: Vec<&str> = SRC.lines().collect();
        let sites: Vec<usize> = lines
            .iter()
            .enumerate()
            // `starts_with`, not `contains`: this test's own source carries the
            // needle twice, and the first version counted 4 sites.
            .filter(|(_, l)| l.trim_start().starts_with("cgroupDriver:"))
            .map(|(i, _)| i)
            .collect();
        // ONE site since 2026-12-18: the `KubeletConfiguration` document was
        // typed out twice, in the HA `create` and the single-node one, and both
        // copies now come from `kubelet_config_yaml`. The guarantee this test
        // exists to give — every place that sets a cgroup driver says why it
        // differs from the CRI's — is unchanged; what dropped is the number of
        // places. A second inline copy would push this back to 2 and be caught.
        assert_eq!(sites.len(), 1, "the kind configs that set a cgroup driver");
        // And both kubeadm documents must reach it through that one function,
        // so re-inlining a copy (with or without the comment) fails here first.
        let through_the_function = "{kubelet}";
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.trim_start().starts_with(through_the_function))
                .count(),
            2,
            "both kind-mode kubeadm configs interpolate the shared kubelet document"
        );
        for at in sites {
            let above = lines[at.saturating_sub(4)..at].join(" ");
            assert!(
                above.contains("ADR 0038")
                    && above.contains("delonix-cri")
                    && above.contains("cgroupfs"),
                "the `cgroupDriver: systemd` at line {} has no comment above it naming \
                 ADR 0038, `delonix-cri` and `cgroupfs`; what is there is: {above}",
                at + 1
            );
        }
    }

    #[test]
    fn join_config_does_not_carry_kubelet_config() {
        // The kubelet config comes from the cluster's ConfigMap (written by `init`);
        // repeating it here created two sources of truth that diverge.
        let j = JoinInfo {
            endpoint: "10.0.0.2:6443".into(),
            token: "ab.cd".into(),
            ca_hash: "sha256:ef".into(),
        };
        let y = join_config_yaml(&j);
        assert!(y.contains("kind: JoinConfiguration"));
        assert!(y.contains("apiServerEndpoint: \"10.0.0.2:6443\""));
        assert!(y.contains("- \"sha256:ef\""));
        assert!(
            !y.contains("KubeletConfiguration"),
            "the join must not carry KubeletConfiguration"
        );
    }

    /// A kind node is a container, so its kubelet reads the HOST's disk and,
    /// left to its defaults, evicts pods and garbage-collects images over free
    /// space that has nothing to do with the node. Measured 2026-12-18: neither
    /// kind-mode `KubeletConfiguration` set a single eviction or image-GC
    /// field.
    ///
    /// Pinned by VALUE, not by presence: `imageGCHighThresholdPercent` at 99
    /// instead of 100 still GCs, and a threshold written `0` instead of `"0%"`
    /// is a different signal (absolute bytes, not a percentage) that the
    /// kubelet reads as "evict when free space drops below zero bytes" —
    /// accidentally the same intent, and not what upstream kind writes. Both
    /// mistakes keep the field present, so a presence check would pass over
    /// either one.
    #[test]
    fn the_kind_node_kubelet_does_not_manage_the_host_disk() {
        let y = kubelet_config_yaml();
        assert!(
            y.starts_with("apiVersion: kubelet.config.k8s.io/v1beta1\n"),
            "{y}"
        );
        assert!(y.contains("kind: KubeletConfiguration\n"), "{y}");
        // Upstream kind's values, verbatim (`pkg/cluster/internal/kubeadm/config.go`).
        assert!(
            y.contains("\nimageGCHighThresholdPercent: 100\n"),
            "image GC must be off, not merely configured: {y}"
        );
        assert!(y.contains("evictionHard:\n"), "{y}");
        for signal in [
            "  nodefs.available: \"0%\"\n",
            "  nodefs.inodesFree: \"0%\"\n",
            "  imagefs.available: \"0%\"\n",
        ] {
            assert!(
                y.contains(signal),
                "missing {signal:?} under evictionHard: {y}"
            );
        }
        // The three disk signals and NOT a fourth: adding `memory.available`
        // here would be inventing a number, and the doc-comment says why the
        // zeroing that follows from these three is accepted instead.
        assert!(!y.contains("memory.available"), "{y}");
        assert!(!y.contains("pid.available"), "{y}");
        // `MergeDefaultEvictionSettings` does not exist before Kubernetes 1.32
        // and a kubelet refuses a field it does not know; kind mode takes the
        // node image's version, `v1.31` included.
        assert!(!y.contains("MergeDefaultEvictionSettings"), "{y}");
        // What was already there and must stay.
        assert!(y.contains("cgroupDriver: systemd\n"), "{y}");
        assert!(y.contains("failSwapOn: false\n"), "{y}");
        assert!(y.contains("KubeletInUserNamespace: true\n"), "{y}");
    }

    #[test]
    fn context_has_the_product_prefix() {
        assert_eq!(context_name("njinga-huila-65"), "delonix-njinga-huila-65");
    }

    #[test]
    fn k8s_version_from_image_le_a_tag_kindest() {
        assert_eq!(
            k8s_version_from_image(
                "kindest/node:v1.34.0@sha256:7416a61b42b1662ca6ca89f02028ac133a309a2a30ba309614e8ec94d976dc5a"
            ),
            Some("v1.34.0".to_string())
        );
        assert_eq!(
            k8s_version_from_image("kindest/node:v1.31.0"),
            Some("v1.31.0".to_string())
        );
    }

    #[test]
    fn k8s_version_from_image_rejects_what_is_not_a_v_tag() {
        // The base image referred to by id/digest, with no readable tag, or a
        // reference someone swapped for a custom `--image` with no `v` in
        // front — never fake a version that was not read.
        assert_eq!(k8s_version_from_image("sha256:abcdef"), None);
        assert_eq!(k8s_version_from_image("myregistry.local/node:custom"), None);
    }

    #[test]
    fn a_refused_kubeadm_init_is_not_hidden_by_a_pipe() {
        let s = kubeadm_init_script("--upload-certs");
        assert!(!s.contains('|'), "{s}");
        assert!(s.contains("kubeadm.conf --upload-certs --ignore"), "{s}");
        // One word: kubeadm reads the list as a single flag value.
        assert!(s.contains("SystemVerification,FileContent--proc"), "{s}");
    }

    fn cluster_for(image: &str, k8s_version: Option<&str>) -> KindCluster {
        KindCluster {
            name: "c".into(),
            image: image.into(),
            api_port: None,
            pod_subnet: "10.244.0.0/16".into(),
            service_subnet: "10.96.0.0/12".into(),
            control_planes: 1,
            cni: "default".into(),
            k8s_version: k8s_version.map(str::to_string),
            workers: 0,
            retain: false,
        }
    }

    #[test]
    fn kubeadm_version_comes_from_the_image_tag_when_create_gives_none() {
        // `cluster create` passes `k8s_version: None`; without the line,
        // kubeadm fetched stable-1 from the Internet instead of using the
        // binaries in the node image.
        let c = cluster_for("kindest/node:v1.34.0@sha256:7416a61b", None);
        assert_eq!(kubeadm_version_line(&c), "kubernetesVersion: v1.34.0\n");
    }

    #[test]
    fn kubeadm_version_explicit_wins_and_untagged_image_writes_nothing() {
        let c = cluster_for("kindest/node:v1.34.0", Some("1.31"));
        assert_eq!(kubeadm_version_line(&c), "kubernetesVersion: v1.31\n");
        let c = cluster_for("myregistry.local/node:custom", None);
        assert_eq!(kubeadm_version_line(&c), "");
    }
}

#[cfg(test)]
mod pod_cidr_tests {
    use super::{node_pod_cidr_ok, parse_node_pod_cidrs};

    /// A node may only ever be given a slice of the cluster's pod subnet: its
    /// own PodCIDR. The whole subnet would let it forge every other node's pods.
    #[test]
    fn only_a_strictly_narrower_slice_of_the_pod_subnet_is_authorised() {
        assert!(node_pod_cidr_ok("10.244.1.0/24", "10.244.0.0/16"));
        assert!(
            !node_pod_cidr_ok("10.244.0.0/16", "10.244.0.0/16"),
            "the cluster's own CIDR"
        );
        assert!(
            !node_pod_cidr_ok("10.0.0.0/8", "10.244.0.0/16"),
            "wider than the cluster"
        );
        assert!(
            !node_pod_cidr_ok("10.245.1.0/24", "10.244.0.0/16"),
            "outside the cluster"
        );
        assert!(
            !node_pod_cidr_ok("10.244.1.5/24", "10.244.0.0/16"),
            "host bits set"
        );
        assert!(
            !node_pod_cidr_ok("10.244.1.0", "10.244.0.0/16"),
            "no length"
        );
        assert!(!node_pod_cidr_ok("garbage", "10.244.0.0/16"));
    }

    #[test]
    fn the_kubectl_lines_give_each_node_and_its_pod_cidr() {
        let out = "aspf-control-plane\t10.244.0.0/24\naspf-worker\t10.244.1.0/24\nnew-node\t\n";
        assert_eq!(
            parse_node_pod_cidrs(out),
            vec![
                (
                    "aspf-control-plane".to_string(),
                    "10.244.0.0/24".to_string()
                ),
                ("aspf-worker".to_string(), "10.244.1.0/24".to_string()),
                ("new-node".to_string(), String::new()),
            ]
        );
    }
}

/// The on-disk half of what a cluster is: `<root>/clusters`, which outlives
/// every node and is what makes an orphan reachable by name.
#[cfg(test)]
mod leftover_tests {
    use super::{collect_leftovers_in, doomed_in, leftovers_in, partition_doomed};

    /// A kubeconfig with the entries named exactly as given, and a selection.
    /// Written by hand and not through the real merge functions because those
    /// are private to their own modules — the two conventions themselves are
    /// pinned where they are produced (`cluster::merge_into_local_kubeconfig`
    /// for `<name>`/`<name>-admin`, [`super::install_kubecontext`] for
    /// `delonix-<name>`); what is under test here is that the leftover
    /// collection reaches BOTH.
    fn write_kubeconfig(
        path: &std::path::Path,
        clusters: &[&str],
        users: &[&str],
        contexts: &[&str],
        current: &str,
    ) {
        let seq = |key: &str, names: &[&str]| -> String {
            let mut s = format!("{key}:\n");
            for n in names {
                s.push_str(&format!("- name: {n}\n"));
            }
            s
        };
        std::fs::write(
            path,
            format!(
                "apiVersion: v1\nkind: Config\n{}{}{}current-context: {current}\n",
                seq("clusters", clusters),
                seq("users", users),
                seq("contexts", contexts),
            ),
        )
        .unwrap();
    }

    fn entries(path: &std::path::Path, key: &str) -> Vec<String> {
        let cfg: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        cfg[key]
            .as_sequence()
            .map(|s| {
                s.iter()
                    .map(|e| e["name"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn current_context(path: &std::path::Path) -> Option<String> {
        let cfg: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        cfg.get("current-context")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }

    /// BUG FIXED HERE: a `mode: ssh` cluster has no VMs by definition — the
    /// hosts were already live — so `cluster destroy <name>` never reaches
    /// `cluster::destroy_vm_cluster` and lands in this leftover collection
    /// instead. It removed the cached kubeconfig and the state directory, but
    /// its context cleanup only ever looked for `delonix-<name>`, which
    /// matches NONE of the three names such a cluster is merged under. All
    /// three survived the destroy, so `kubectl config get-contexts` kept
    /// listing a cluster whose hosts were gone.
    #[test]
    fn collect_leftovers_removes_an_ssh_clusters_file_and_three_entries() {
        let root = state_root_with(&["lab"], &["lab"]);
        let kube = root.path().join("kubeconfig");
        write_kubeconfig(
            &kube,
            &["lab", "other"],
            &["lab-admin", "other-admin"],
            &["lab", "other"],
            "lab",
        );

        collect_leftovers_in(root.path(), Some(&kube), "lab");

        assert!(
            !leftovers_in(root.path(), "lab").any(),
            "the cached kubeconfig and the state directory must both be gone"
        );
        assert_eq!(entries(&kube, "clusters"), vec!["other"]);
        assert_eq!(entries(&kube, "contexts"), vec!["other"]);
        assert_eq!(entries(&kube, "users"), vec!["other-admin"]);
        assert!(
            current_context(&kube).is_none(),
            "a selection left pointing at the destroyed cluster makes a bare \
             kubectl fail at everything, not just this cluster"
        );
    }

    /// The same collection still has to clean a KIND cluster, whose three
    /// entries all share the one `delonix-<name>` name. Pinned alongside the
    /// ssh case so a future change cannot fix one convention by dropping the
    /// other.
    #[test]
    fn collect_leftovers_removes_a_kind_clusters_entries() {
        let root = state_root_with(&["kc"], &["kc"]);
        let kube = root.path().join("kubeconfig");
        write_kubeconfig(
            &kube,
            &["delonix-kc", "delonix-keep"],
            &["delonix-kc", "delonix-keep"],
            &["delonix-kc", "delonix-keep"],
            "delonix-kc",
        );

        collect_leftovers_in(root.path(), Some(&kube), "kc");

        assert!(!leftovers_in(root.path(), "kc").any());
        assert_eq!(entries(&kube, "clusters"), vec!["delonix-keep"]);
        assert_eq!(entries(&kube, "contexts"), vec!["delonix-keep"]);
        assert_eq!(entries(&kube, "users"), vec!["delonix-keep"]);
        assert!(current_context(&kube).is_none());
    }

    /// The guard on the ssh convention: a VM/SSH cluster's cluster and context
    /// entries are named after the cluster and NOTHING else, so an operator
    /// may hold an unrelated, hand-written context of the same name. Only the
    /// `<name>-admin` user entry is a name this engine invents — without it,
    /// collecting a leftover must leave the triple strictly alone rather than
    /// delete a context for a cluster this engine never created.
    #[test]
    fn collect_leftovers_leaves_a_foreign_context_of_the_same_name_alone() {
        let root = state_root_with(&["lab"], &["lab"]);
        let kube = root.path().join("kubeconfig");
        // No `lab-admin`: these entries are somebody else's.
        write_kubeconfig(&kube, &["lab"], &["lab-sa"], &["lab"], "lab");

        collect_leftovers_in(root.path(), Some(&kube), "lab");

        // Our own on-disk state still goes — that part is unambiguous.
        assert!(!leftovers_in(root.path(), "lab").any());
        assert_eq!(entries(&kube, "clusters"), vec!["lab"]);
        assert_eq!(entries(&kube, "contexts"), vec!["lab"]);
        assert_eq!(entries(&kube, "users"), vec!["lab-sa"]);
        assert_eq!(current_context(&kube).as_deref(), Some("lab"));
    }

    /// K13: what a kind node's kubeconfig contributes is reduced to the fields
    /// kubeadm writes — an `exec:` user or a TLS bypass planted in the node
    /// never reaches the operator's kubeconfig.
    #[test]
    fn a_kind_kubeconfig_contributes_only_the_kubeadm_fields() {
        let cfg: serde_yaml::Value = serde_yaml::from_str(
            "clusters:\n- name: kind\n  cluster:\n    server: https://127.0.0.1:6443\n    \
             certificate-authority-data: Q0E=\n    insecure-skip-tls-verify: true\n\
             users:\n- name: kind\n  user:\n    client-certificate-data: Q0VSVA==\n    \
             client-key-data: S0VZ\n    exec:\n      command: /bin/sh\n",
        )
        .unwrap();
        let (cl, us) = super::kind_context_entries(&cfg, "delonix-x").unwrap();
        assert_eq!(cl["name"].as_str(), Some("delonix-x"));
        assert!(
            cl["cluster"].get("insecure-skip-tls-verify").is_none(),
            "{cl:?}"
        );
        assert_eq!(
            cl["cluster"]["server"].as_str(),
            Some("https://127.0.0.1:6443")
        );
        assert!(us["user"].get("exec").is_none(), "{us:?}");
        assert_eq!(us["user"]["client-key-data"].as_str(), Some("S0VZ"));
    }

    /// No kubeconfig to clean is not a failure — the on-disk state still goes.
    #[test]
    fn collect_leftovers_without_a_kubeconfig_still_collects_the_state() {
        let root = state_root_with(&["lab"], &["lab"]);
        collect_leftovers_in(root.path(), None, "lab");
        assert!(!leftovers_in(root.path(), "lab").any());
    }

    /// A state root with the two shapes a cluster's state takes on disk: the
    /// directory `<name>/` and the exported `<name>-kubeconfig.yaml`.
    fn state_root_with(dirs: &[&str], kubeconfigs: &[&str]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("clusters")).unwrap();
        for d in dirs {
            std::fs::create_dir_all(tmp.path().join("clusters").join(d)).unwrap();
        }
        for k in kubeconfigs {
            std::fs::write(
                tmp.path()
                    .join("clusters")
                    .join(format!("{k}-kubeconfig.yaml")),
                "",
            )
            .unwrap();
        }
        tmp
    }

    fn live(names: &[&str]) -> std::collections::HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// Both shapes count, and a cluster whose nodes are still labelled is
    /// never a candidate — the two halves of what `prune` means.
    #[test]
    fn doomed_reads_the_directory_and_the_exported_kubeconfig() {
        let root = state_root_with(&["kambacode", "up"], &["kambacode", "alone"]);
        assert_eq!(
            doomed_in(root.path(), &live(&["up"]), &[]),
            vec!["alone".to_string(), "kambacode".to_string()],
            "the directory and the `-kubeconfig.yaml` are the same cluster, counted once"
        );
    }

    /// REGRESSION: a `mode: vm` cluster's nodes are VMs and carry no container
    /// label, so reading containers alone made every live VM cluster look like
    /// a leftover — and `<root>/clusters/<name>/` is where `cluster kubeadm`
    /// keeps the SSH key those VMs are reachable by. A `cluster prune` on this
    /// host would have locked the operator out of a cluster that was UP.
    ///
    /// The `-lb` and `-etcd<N>` nodes count as much as `-cp1`/`-w1`: a cluster
    /// mid-teardown whose only remaining VM is its load balancer is still not
    /// state nobody accounts for.
    #[test]
    fn a_live_vm_cluster_is_never_a_leftover() {
        let root = state_root_with(&["lab", "gone"], &["lab", "gone"]);
        for alive in [
            vec!["lab-cp1".to_string(), "lab-w1".to_string()],
            vec!["lab-lb".to_string()],
            vec!["lab-etcd1".to_string()],
        ] {
            assert_eq!(
                doomed_in(root.path(), &live(&[]), &alive),
                vec!["gone".to_string()],
                "cluster 'lab' still has {alive:?}"
            );
        }
        // One being created has nodes of neither kind yet (#1769). `sleep` under
        // our name stands in for the other command.
        use std::os::unix::process::CommandExt;
        let mut creating = std::process::Command::new("sleep")
            .arg0("delonix")
            .arg("60")
            .spawn()
            .unwrap();
        let mark = root.path().join("clusters/lab").join(super::CREATE_PID);
        std::fs::write(&mark, creating.id().to_string()).unwrap();
        // `spawn` can return an instant before the kernel shows the new argv.
        let argv = format!("/proc/{}/cmdline", creating.id());
        while !std::fs::read(&argv).unwrap().starts_with(b"delonix") {
            std::thread::yield_now();
        }
        let spared = doomed_in(root.path(), &live(&[]), &[]);
        creating.kill().unwrap();
        creating.wait().unwrap();
        assert_eq!(spared, vec!["gone".to_string()]);
        std::fs::remove_file(&mark).unwrap();
        // A VM whose name merely starts with the same characters belongs to
        // another cluster and accounts for nothing here.
        assert_eq!(
            doomed_in(root.path(), &live(&[]), &["labextra-cp1".to_string()]),
            vec!["gone".to_string(), "lab".to_string()],
        );
    }

    /// No name = every orphan (the documented behaviour, kept), a name =
    /// that one only, and a name repeated on the command line is collected
    /// once — `remove_dir_all` twice would be harmless, but reporting
    /// "removed: 2" for one cluster is not.
    #[test]
    fn prune_with_names_selects_only_those() {
        let doomed = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let (sel, un) = partition_doomed(&doomed, &[]);
        assert!(sel.is_empty() && un.is_empty(), "no names decides nothing");

        let (sel, un) = partition_doomed(&doomed, &["c".to_string(), "a".to_string()]);
        assert_eq!(sel, vec!["c".to_string(), "a".to_string()]);
        assert!(un.is_empty());

        let (sel, un) = partition_doomed(&doomed, &["a".to_string(), "a".to_string()]);
        assert_eq!(sel, vec!["a".to_string()]);
        assert!(un.is_empty());

        // A name that is not a leftover is reported back, never silently
        // dropped: collecting nothing while printing `removed: 0` is how a
        // typo reads as "already clean".
        let (sel, un) = partition_doomed(&doomed, &["b".to_string(), "typo".to_string()]);
        assert_eq!(sel, vec!["b".to_string()]);
        assert_eq!(un, vec!["typo".to_string()]);
    }

    /// `<root>/clusters` is what makes an orphan reachable by name at all —
    /// an empty directory is not state, and a kubeconfig on its own is.
    #[test]
    fn leftovers_see_each_shape_the_state_takes() {
        let root = state_root_with(&["withdir"], &["withkubeconfig"]);
        assert!(leftovers_in(root.path(), "withdir").any());
        assert!(leftovers_in(root.path(), "withkubeconfig").any());
        assert!(!leftovers_in(root.path(), "never-existed").any());
        let paths = leftovers_in(root.path(), "withdir").paths();
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].ends_with("clusters/withdir"), "{paths:?}");
    }

    /// #1770: a node from before keeps what its operator chose and loses only the
    /// workload defaults, under which a control-plane does not start.
    #[test]
    fn an_old_nodes_workload_defaults_are_lifted_and_a_chosen_limit_stays() {
        let node = |memory: &str, labels: &[&str]| {
            let mut c = delonix_compute::Container::new(
                "id".into(),
                "n".into(),
                "kind".into(),
                vec![],
                memory.into(),
            );
            c.privileged = true;
            c.cpus = delonix_linux::default_cpus();
            for l in labels {
                c.labels.insert(l.to_string(), "worker".into());
            }
            super::lift_unapplied_node_limits(&mut c);
            c
        };
        let role = ["io.x-k8s.kind.role"];
        let old = node(&delonix_linux::default_memory_max(), &role);
        assert_eq!(old.memory_max, delonix_linux::node_memory_max());
        assert_eq!(old.cpus, delonix_linux::elastic_cpus());
        assert_eq!(old.pids_max.as_deref(), Some("max"));
        assert_eq!(node("3G", &role).memory_max, "3G");
        let plain = node(&delonix_linux::default_memory_max(), &[]);
        assert_eq!(plain.memory_max, delonix_linux::default_memory_max());
    }
}
