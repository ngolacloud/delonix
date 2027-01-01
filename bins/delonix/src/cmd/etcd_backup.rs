//! `cluster backup`/`cluster restore` — `etcdctl snapshot save` and
//! `etcdutl snapshot restore` for a VM-provisioned, STACKED etcd control-plane (KaaS capability audit,
//! gap #10: `cluster destroy` got a teardown half earlier; this is the
//! other half — the engine had no `etcdctl snapshot` wiring at all, so an
//! operator's only recourse for a disaster-recovery backup was logging
//! into a node by hand).
//!
//! Scope, stated up front because it is the honest boundary, not an
//! afterthought: only `etcd.mode: stacked` (the kubeadm default,
//! co-located on the control-plane) — `etcd.mode: external` has its own PKI
//! layout (`/etc/etcd/pki/...`, see `etcd.rs`) and is refused by name on
//! both verbs, never silently attempted. [`backup`] connects to whichever
//! `<name>-cp1` it finds regardless of how many OTHER control-planes
//! exist — any single member's snapshot reflects the same keyspace.
//! [`restore`] refuses outright above one `-cpN` node: restoring one member
//! of a multi-member stacked cluster correctly needs a working
//! `--initial-cluster` for every OTHER member too, which this does not
//! attempt.
//!
//! `restore` follows Kubernetes' documented etcd disaster-recovery procedure,
//! in an order that never leaves the node without an etcd to go back to: the
//! snapshot is restored into a NEW directory while etcd still runs, and only
//! then is the static pod stopped and the directories swapped. Any failure
//! after the stop puts the previous data and the manifest back (#1786).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use delonix_model::{Error, Result};

use super::kubeadm_config::{
    KUBEADM_ETCD_CA_PATH, KUBEADM_ETCD_CLIENT_CERT_PATH, KUBEADM_ETCD_CLIENT_KEY_PATH,
};
use super::remote::{self, SshTarget};
use super::util::state_root;

/// What a stacked kubeadm etcd member's own static pod manifest says about
/// itself, read back from the LIVE node and parsed LOCALLY — never
/// reconstructed from a naming convention — so a restore brings the member
/// back with EXACTLY the identity the rest of the cluster already expects.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EtcdMemberIdentity {
    name: String,
    initial_cluster: String,
    peer_urls: String,
    data_dir: String,
    version: String,
}

/// Pulls `--name=`/`--initial-cluster=`/`--initial-advertise-peer-urls=`/
/// `--data-dir=` out of a kubeadm-rendered etcd static pod manifest's
/// `command:` block, plus the etcd version from its `image:` tag.
///
/// PURE and unit-tested with a real fixture on purpose, instead of a
/// remote `grep -oP` round trip: PCRE support in the node's `grep` is not
/// guaranteed, and a wrong value here does not fail loudly — it silently
/// restores a member under a different name/cluster than the one actually
/// running, which `etcdctl` accepts without complaint.
fn parse_etcd_member_identity(manifest_yaml: &str) -> Result<EtcdMemberIdentity> {
    fn flag_value(text: &str, flag: &str) -> Option<String> {
        let needle = format!("{flag}=");
        text.split_whitespace()
            .map(|tok| tok.trim_start_matches('-'))
            .find_map(|tok| tok.strip_prefix(&needle).map(str::to_string))
    }
    fn required(text: &str, flag: &str) -> Result<String> {
        flag_value(text, flag).ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "could not find --{flag}= in the etcd static pod manifest — refusing to \
                 restore blind",
                &[("flag", flag)],
            ))
        })
    }

    let name = required(manifest_yaml, "name")?;
    let initial_cluster = required(manifest_yaml, "initial-cluster")?;
    let peer_urls = required(manifest_yaml, "initial-advertise-peer-urls")?;
    let data_dir = required(manifest_yaml, "data-dir")?;
    let version = manifest_yaml
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("image:") && l.contains("etcd"))
        .and_then(|l| l.trim_start_matches("image:").trim().rsplit_once(':'))
        .map(|(_, tag)| super::etcd::etcd_version_of_image_tag(tag).to_string())
        .ok_or_else(|| {
            Error::Invalid(
                super::po::t("could not find the etcd image tag in the static pod manifest")
                    .to_string(),
            )
        })?;

    Ok(EtcdMemberIdentity {
        name,
        initial_cluster,
        peer_urls,
        data_dir,
        version,
    })
}

/// Resolves cluster `name`'s `<name>-cp1` as an [`SshTarget`], plus how
/// many `-cpN` control-planes it actually has (so [`restore`] can refuse
/// above one). Confirms the node is reachable and runs STACKED etcd
/// (`/etc/kubernetes/manifests/etcd.yaml` exists) before returning — the
/// same two checks either caller would otherwise have to repeat.
fn resolve_cp1(name: &str) -> Result<(SshTarget, usize)> {
    let vms = super::cluster::cluster_vm_names(name)?;
    let (_, store) = super::util::open_stores()?;
    if vms.is_empty() && super::kindmode::nodes_of(&store, name)?.is_empty() {
        return Err(Error::NotFound(super::po::tf(
            "cluster '{name}'",
            &[("name", name)],
        )));
    }
    if vms.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "cluster '{name}' has no VM-provisioned nodes known to this engine — `cluster \
             backup`/`cluster restore` only support clusters created by `cluster kubeadm`",
            &[("name", name)],
        )));
    }
    let cp_count = vms
        .iter()
        .filter(|v| {
            v.strip_prefix(&format!("{name}-cp"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .count();
    let cp1_name = format!("{name}-cp1");
    if !vms.iter().any(|v| v == &cp1_name) {
        return Err(Error::Invalid(super::po::tf(
            "cluster '{name}' has no control-plane node '{cp1}' — nothing to connect to",
            &[("name", name), ("cp1", &cp1_name)],
        )));
    }

    let base = state_root();
    let vm = delonix_vm::status(&base, &cp1_name)?;
    let ip = vm.ip.ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "'{cp1}' has no IP assigned — is it running? (`delonix vm ls`)",
            &[("cp1", &cp1_name)],
        ))
    })?;
    let (key_path, _public) = super::cluster::generate_or_load_ssh_key(name, None)?;
    let target = SshTarget {
        host: ip,
        user: "delonix".to_string(),
        key: Some(key_path),
        port: None,
    };

    if !remote::ssh_check(&target, "true") {
        return Err(Error::Invalid(super::po::tf(
            "could not reach '{cp1}' over SSH ({host}) — is the VM up?",
            &[("cp1", &cp1_name), ("host", &target.host)],
        )));
    }
    if !remote::ssh_check(&target, "test -f /etc/kubernetes/manifests/etcd.yaml") {
        return Err(Error::Invalid(
            super::po::t(
                "this control-plane has no stacked etcd static pod manifest — `etcd.mode: \
                 external` clusters are not supported by `cluster backup`/`cluster restore` \
                 yet",
            )
            .to_string(),
        ));
    }

    Ok((target, cp_count))
}

/// `cluster backup <name> [--to <path>]` — `etcdctl snapshot save`,
/// streamed back over SSH and written locally without ever loosening the
/// remote file's permissions: the whole sequence (save, base64-encode,
/// delete the remote temp file) runs as ONE privileged command
/// ([`remote::ssh_run`]'s own `sudo -n bash -c`), so the snapshot — which
/// is the cluster's entire keyspace, Secrets included — exists on the
/// node's disk for exactly the lifetime of that one command, never read
/// back by a second, separate connection the way an earlier bug in
/// `fetch_kubeconfig` once did for `admin.conf` (see that function's own
/// doc comment).
///
/// Read-only against etcd: `snapshot save` never mutates the keyspace.
pub(crate) fn backup(name: &str, to: Option<PathBuf>) -> Result<()> {
    let (target, _cp_count) = resolve_cp1(name)?;

    let manifest = remote::ssh_run_stdout(&target, "cat /etc/kubernetes/manifests/etcd.yaml")?;
    let identity = parse_etcd_member_identity(&manifest)?;

    let bins = super::etcd::download_and_cache_etcd(
        &identity.version,
        super::etcd::node_etcd_arch(&target)?,
    )?;
    let id = delonix_node::generate_id();
    let remote_etcdctl = format!("/tmp/delonix-etcdctl-{id}");
    let remote_snap = format!("/tmp/delonix-etcd-snapshot-{id}.db");
    remote::scp_to(&target, &bins.etcdctl, &remote_etcdctl)?;

    let save_and_encode = format!(
        "chmod +x {remote_etcdctl} && \
         ETCDCTL_API=3 {remote_etcdctl} \
           --endpoints=https://127.0.0.1:2379 \
           --cacert={KUBEADM_ETCD_CA_PATH} \
           --cert={KUBEADM_ETCD_CLIENT_CERT_PATH} \
           --key={KUBEADM_ETCD_CLIENT_KEY_PATH} \
           snapshot save {remote_snap} >/dev/null && \
         base64 -w0 {remote_snap}"
    );
    // stdout only: a `sudo` warning on stderr would land inside the base64.
    let result = remote::ssh_run_stdout(&target, &save_and_encode);
    let _ = remote::ssh_run(&target, &format!("rm -f {remote_snap} {remote_etcdctl}"));
    let b64 = result?;

    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = STANDARD.decode(&cleaned).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::t("decoding the etcd snapshot")
        ))
    })?;

    let dest = to.unwrap_or_else(|| {
        state_root()
            .join("clusters")
            .join(name)
            .join(format!("etcd-snapshot-{}.db", delonix_node::now_unix()))
    });
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    delonix_state::write_atomic_mode(&dest, &bytes, Some(0o600))?;

    println!(
        "{}",
        super::po::tf(
            "etcd snapshot of '{name}' written to {path} ({bytes} bytes)",
            &[
                ("name", name),
                ("path", &dest.display().to_string()),
                ("bytes", &bytes.len().to_string()),
            ],
        )
    );
    Ok(())
}

/// The remote paths one restore uses, all carrying the same random id.
struct RestorePaths {
    etcdctl: String,
    etcdutl: String,
    snapshot: String,
    /// Where the snapshot is restored while etcd still runs.
    new_data: String,
    /// Where the previous data directory is kept.
    old_data: String,
    /// The static pod manifest, out of the kubelet's sight.
    parked_manifest: String,
}

const ETCD_MANIFEST: &str = "/etc/kubernetes/manifests/etcd.yaml";

impl RestorePaths {
    fn new(data_dir: &str, id: &str) -> Self {
        Self {
            etcdctl: format!("/tmp/delonix-etcdctl-{id}"),
            etcdutl: format!("/tmp/delonix-etcdutl-{id}"),
            snapshot: format!("/tmp/delonix-etcd-restore-{id}.db"),
            new_data: format!("{data_dir}.new-{id}"),
            old_data: format!("{data_dir}.bak-{id}"),
            parked_manifest: format!("/etc/kubernetes/etcd.yaml.bak-{id}"),
        }
    }
}

/// Shell: stops etcd by parking its manifest, and waits until it no longer
/// listens. Fails when it still does after two minutes.
fn stop_etcd_script(p: &RestorePaths) -> String {
    format!(
        "if [ -e {ETCD_MANIFEST} ]; then mv {ETCD_MANIFEST} {parked}; fi; \
         n=0; while (exec 3<>/dev/tcp/127.0.0.1/2379) 2>/dev/null; do \
           n=$((n+1)); \
           if [ $n -ge 120 ]; then echo 'etcd did not stop within 120s' >&2; exit 1; fi; \
           sleep 1; \
         done; sleep 2; ",
        parked = p.parked_manifest,
    )
}

/// Shell: puts the previous data directory and the manifest back. Safe at any
/// point of [`swap_script`], and when there is nothing to undo: each step
/// looks at what is there.
fn undo_script(data_dir: &str, p: &RestorePaths) -> String {
    format!(
        "if [ -d {old} ]; then rm -rf -- {data_dir}; mv {old} {data_dir}; fi; \
         rm -rf -- {new}; \
         if [ -e {parked} ]; then mv {parked} {ETCD_MANIFEST}; fi; ",
        old = p.old_data,
        new = p.new_data,
        parked = p.parked_manifest,
    )
}

/// The whole restore as ONE remote command, so nothing on this side (a dropped
/// connection, a Ctrl-C) can stop between two of its steps. PURE.
fn swap_script(identity: &EtcdMemberIdentity, p: &RestorePaths) -> String {
    let data_dir = &identity.data_dir;
    format!(
        "set -e; \
         trap 'rc=$?; if [ $rc -ne 0 ]; then set +e; {undo} fi; exit $rc' EXIT; \
         chmod +x {etcdctl} {etcdutl}; \
         {etcdutl} snapshot restore {snap} \
           --data-dir={new} \
           --name={member_name} \
           --initial-cluster={initial_cluster} \
           --initial-advertise-peer-urls={peer_urls}; \
         {stop} \
         if [ -d {data_dir} ]; then mv {data_dir} {old}; fi; \
         mv {new} {data_dir}; \
         mv {parked} {ETCD_MANIFEST}",
        undo = undo_script(data_dir, p),
        stop = stop_etcd_script(p),
        etcdctl = p.etcdctl,
        etcdutl = p.etcdutl,
        snap = p.snapshot,
        new = p.new_data,
        old = p.old_data,
        parked = p.parked_manifest,
        member_name = identity.name,
        initial_cluster = identity.initial_cluster,
        peer_urls = identity.peer_urls,
    )
}

/// `cluster restore <name> --from <path>` — **DESTRUCTIVE**: replaces the
/// cluster's whole keyspace. The previous data directory is kept on the node
/// (never deleted — the operator confirms health before cleaning it up by
/// hand, the same caution this codebase already applies to `volumes rm`), and
/// goes back in place if the restore, or the etcd started on it, fails. The
/// member keeps its OWN identity, read back from its manifest and never
/// guessed — see [`parse_etcd_member_identity`].
///
/// Refuses above a single `-cpN` control-plane (see the module doc comment).
pub(crate) fn restore(name: &str, from: &Path) -> Result<()> {
    let (target, cp_count) = resolve_cp1(name)?;
    if cp_count > 1 {
        return Err(Error::Invalid(super::po::tf(
            "cluster '{name}' has {n} control-plane nodes — `cluster restore` only supports a \
             single stacked control-plane today; restoring one member of a multi-member \
             cluster needs a correct --initial-cluster for every OTHER member too, which this \
             does not attempt",
            &[("name", name), ("n", &cp_count.to_string())],
        )));
    }

    let snapshot = std::fs::read(from).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf("reading {path}", &[("path", &from.display().to_string())]),
        ))
    })?;
    if snapshot.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "{path} is empty — refusing to restore from it",
            &[("path", &from.display().to_string())],
        )));
    }

    let manifest = remote::ssh_run_stdout(&target, "cat /etc/kubernetes/manifests/etcd.yaml")?;
    let identity = parse_etcd_member_identity(&manifest)?;

    let bins = super::etcd::download_and_cache_etcd(
        &identity.version,
        super::etcd::node_etcd_arch(&target)?,
    )?;
    let id = delonix_node::generate_id();
    let paths = RestorePaths::new(&identity.data_dir, &id);
    let result = restore_on_node(name, &target, &identity, &bins, &paths, from);
    // The snapshot is the whole keyspace, Secrets included: it leaves the
    // node's `/tmp` on every path out, not only the good one.
    let _ = remote::ssh_run(
        &target,
        &format!(
            "rm -f {} {} {}",
            paths.snapshot, paths.etcdctl, paths.etcdutl
        ),
    );
    result?;

    println!(
        "{}",
        super::po::tf(
            "etcd on '{name}' restored from {path} and reports healthy. The previous data \
             directory was preserved on the node at {data_dir}.bak-{id} — remove it by hand \
             once you've confirmed everything else looks right.",
            &[
                ("name", name),
                ("path", &from.display().to_string()),
                ("data_dir", &identity.data_dir),
                ("id", &id),
            ],
        )
    );
    Ok(())
}

/// The half of [`restore`] that runs against the node, apart so that its caller
/// can clean the node's `/tmp` whatever happens here.
fn restore_on_node(
    name: &str,
    target: &SshTarget,
    identity: &EtcdMemberIdentity,
    bins: &super::etcd::EtcdBinaries,
    paths: &RestorePaths,
    from: &Path,
) -> Result<()> {
    remote::scp_to(target, &bins.etcdctl, &paths.etcdctl)?;
    remote::scp_to(target, &bins.etcdutl, &paths.etcdutl)?;
    // Pushed as the SSH-connecting user (never root), to a file CREATED
    // with a tight mode BEFORE scp ever touches it — OpenSSH's scp opens
    // and writes an EXISTING destination rather than unlinking and
    // recreating it, so the file is never briefly world-readable the way a
    // destination scp itself creates (subject to the remote umask) would
    // be. Only root (via the sudo'd script below) and the SSH user who
    // just wrote it can ever read the cluster's entire keyspace this way —
    // same property `backup` gets for free by never writing a remote file
    // outside one root-owned command.
    remote::ssh_run_as_user(target, &format!("umask 077 && : > {}", paths.snapshot))?;
    remote::scp_to(target, from, &paths.snapshot)?;

    let script = swap_script(identity, paths);
    remote::ssh_run(target, &script).map_err(|e| {
        // The error quotes the command, and this one is a page of shell: what
        // the operator needs is what the node answered.
        let e = e.to_string().replace(&script, "etcd restore");
        Error::Invalid(super::po::tf(
            "the restore of '{name}' failed, and its etcd was left on the data it had: {e}",
            &[("name", name), ("e", &e)],
        ))
    })?;

    let health_cmd = format!(
        "ETCDCTL_API=3 {} \
           --endpoints=https://127.0.0.1:2379 \
           --cacert={KUBEADM_ETCD_CA_PATH} \
           --cert={KUBEADM_ETCD_CLIENT_CERT_PATH} \
           --key={KUBEADM_ETCD_CLIENT_KEY_PATH} \
           endpoint health",
        paths.etcdctl
    );
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if remote::ssh_check(target, &health_cmd) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_secs(3));
    }

    // It restored and does not run: back to the data that did.
    let undone = remote::ssh_run(
        target,
        &format!(
            "set -e; {}{}",
            stop_etcd_script(paths),
            undo_script(&identity.data_dir, paths)
        ),
    );
    Err(Error::Invalid(match undone {
        Ok(_) => super::po::tf(
            "etcd on '{name}' did not report healthy within 180s of the restore, so its \
             previous data was put back",
            &[("name", name)],
        ),
        Err(e) => super::po::tf(
            "etcd on '{name}' did not report healthy within 180s of the restore, and putting its \
             previous data back failed: {e} — on the node, the data is in {old} and the manifest \
             in {manifest}",
            &[
                ("name", name),
                ("e", &e.to_string()),
                ("old", &paths.old_data),
                ("manifest", &paths.parked_manifest),
            ],
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"
apiVersion: v1
kind: Pod
metadata:
  name: etcd-cp1
  namespace: kube-system
spec:
  containers:
  - command:
    - etcd
    - --advertise-client-urls=https://10.0.1.5:2379
    - --cert-file=/etc/kubernetes/pki/etcd/server.crt
    - --client-cert-auth=true
    - --data-dir=/var/lib/etcd
    - --initial-advertise-peer-urls=https://10.0.1.5:2380
    - --initial-cluster=cp1=https://10.0.1.5:2380
    - --key-file=/etc/kubernetes/pki/etcd/server.key
    - --listen-client-urls=https://127.0.0.1:2379,https://10.0.1.5:2379
    - --name=cp1
    - --peer-cert-file=/etc/kubernetes/pki/etcd/peer.crt
    - --peer-trusted-ca-file=/etc/kubernetes/pki/etcd/ca.crt
    - --trusted-ca-file=/etc/kubernetes/pki/etcd/ca.crt
    image: registry.k8s.io/etcd:3.5.16-0
    name: etcd
"#;

    #[test]
    fn parses_a_real_kubeadm_etcd_manifest() {
        let id = parse_etcd_member_identity(FIXTURE).expect("should parse");
        assert_eq!(id.name, "cp1");
        assert_eq!(id.initial_cluster, "cp1=https://10.0.1.5:2380");
        assert_eq!(id.peer_urls, "https://10.0.1.5:2380");
        assert_eq!(id.data_dir, "/var/lib/etcd");
        assert_eq!(id.version, "3.5.16");
    }

    /// `--peer-trusted-ca-file=`/`--trusted-ca-file=` share no prefix with
    /// `--data-dir=`/`--name=`/etc — guards against `flag_value`'s
    /// `strip_prefix` matching a longer flag's tail by accident.
    #[test]
    fn does_not_confuse_similarly_named_flags() {
        let id = parse_etcd_member_identity(FIXTURE).expect("should parse");
        assert_eq!(id.data_dir, "/var/lib/etcd");
    }

    #[test]
    fn refuses_a_manifest_missing_a_required_flag() {
        let broken = FIXTURE.replace("- --name=cp1\n", "");
        let err = parse_etcd_member_identity(&broken).expect_err("should refuse");
        assert!(err.to_string().contains("--name="), "{err}");
    }

    #[test]
    fn refuses_blind_rather_than_guessing_an_empty_manifest() {
        assert!(parse_etcd_member_identity("").is_err());
    }

    #[test]
    fn refuses_a_manifest_without_an_etcd_image_tag() {
        let broken = FIXTURE.replace("image: registry.k8s.io/etcd:3.5.16-0\n", "");
        let err = parse_etcd_member_identity(&broken).expect_err("should refuse");
        assert!(err.to_string().contains("image tag"), "{err}");
    }

    /// Runs a restore script in a real `bash`, with every path moved under a
    /// temporary directory and stand-ins for the binaries: `etcdutl` runs
    /// `restore`, and nothing listens on the etcd port of the test host.
    fn run_swap(restore: &str) -> (std::process::Output, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let at = |p: &str| root.join(p.trim_start_matches('/'));
        for d in ["tmp", "var/lib/etcd", "etc/kubernetes/manifests"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(at("/var/lib/etcd/old"), "").unwrap();
        std::fs::write(at(ETCD_MANIFEST), "manifest").unwrap();
        let identity = parse_etcd_member_identity(FIXTURE).unwrap();
        let paths = RestorePaths::new(&identity.data_dir, "id");
        std::fs::write(at(&paths.etcdctl), "").unwrap();
        std::fs::write(at(&paths.etcdutl), format!("#!/bin/bash\n{restore}\n")).unwrap();
        let mut script = swap_script(&identity, &paths);
        for abs in ["/tmp/", "/var/lib/", "/etc/kubernetes/"] {
            script = script.replace(abs, &format!("{}{abs}", root.display()));
        }
        // A port nothing listens on, whatever this host runs.
        let script = script.replace("127.0.0.1/2379", "127.0.0.1/1");
        let out = std::process::Command::new("bash")
            .args(["-c", &script])
            .env("NEW", at(&paths.new_data))
            .output()
            .unwrap();
        (out, tmp)
    }

    #[test]
    fn a_restore_swaps_the_data_and_keeps_the_old() {
        let (out, tmp) = run_swap("mkdir -p \"$NEW\" && touch \"$NEW/new\"");
        assert!(out.status.success(), "{out:?}");
        let lib = tmp.path().join("var/lib");
        assert!(lib.join("etcd/new").exists());
        assert!(lib.join("etcd.bak-id/old").exists());
        assert!(tmp.path().join(&ETCD_MANIFEST[1..]).exists());
    }

    /// **A restore that fails leaves the cluster as it was** (#1786): the
    /// manifest and the data used to stay moved away, with etcd stopped.
    #[test]
    fn a_failed_restore_leaves_the_running_etcd_alone() {
        let (out, tmp) = run_swap("mkdir -p \"$NEW\"; exit 1");
        assert!(!out.status.success(), "{out:?}");
        assert!(tmp.path().join("var/lib/etcd/old").exists());
        assert!(tmp.path().join(&ETCD_MANIFEST[1..]).exists());
        let left = std::fs::read_dir(tmp.path().join("var/lib"))
            .unwrap()
            .count();
        assert_eq!(left, 1, "nothing of the attempt stays beside the data");
    }

    /// The restore said yes and left no directory: etcd is already stopped by
    /// then, so this one goes through the undo.
    #[test]
    fn a_swap_that_breaks_halfway_puts_everything_back() {
        let (out, tmp) = run_swap("exit 0");
        assert!(!out.status.success(), "{out:?}");
        assert!(tmp.path().join("var/lib/etcd/old").exists());
        assert!(tmp.path().join(&ETCD_MANIFEST[1..]).exists());
        assert!(!tmp.path().join("etc/kubernetes/etcd.yaml.bak-id").exists());
    }

    /// The order is the safety: the snapshot is restored before etcd stops.
    #[test]
    fn the_snapshot_is_restored_while_etcd_still_runs() {
        let identity = parse_etcd_member_identity(FIXTURE).unwrap();
        let s = swap_script(&identity, &RestorePaths::new(&identity.data_dir, "id"));
        let main = &s[s.find("EXIT;").unwrap()..];
        let at = |needle: &str| main.find(needle).unwrap_or_else(|| panic!("no {needle}"));
        assert!(at("etcdutl-id snapshot restore") < at("/dev/tcp/"));
        assert!(!s.contains("etcdctl-id snapshot restore"));
    }
}
