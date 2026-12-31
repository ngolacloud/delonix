//! Bootstraps a dedicated etcd cluster (`etcd.mode: external`) — delonix's
//! own CA + one leaf per member (reused for both peer and client/server TLS)
//! plus one `apiserver-etcd-client` leaf for kube-apiserver, installs+starts
//! `etcd` on every member in parallel, waits for quorum. Mirrors `cmd::lb`'s
//! shape (a small module owning one piece of per-cluster dynamic state,
//! delivered to remote hosts via the established local-tmpfile, `scp_to`,
//! privileged `ssh_run` idiom — see `prepare_host`/`lb::ensure_haproxy`).
//!
//! v1 scope (see AGENTS.md): fresh-cluster bootstrap only — no member
//! add/remove after this runs, no cert rotation. `bootstrap_etcd_cluster` is
//! only ever called once per `cluster apply`/`cluster kubeadm` run.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use delonix_model::{Error, Result};

use super::cluster::valid_endpoint;
use super::pki::{self, LeafMaterial};
use super::remote::{self, SshTarget};
use super::util::state_root;
use super::vmimage::{hex_sha256_file, http_get_text, stream_download};

/// Pinned etcd release — kubeadm's own recommended etcd line for the k8s
/// versions this project's golden images target (1.34/1.35) is 3.5.x.
/// **Flagged, not assumed**: confirmed live against `etcd-io/etcd`'s GitHub
/// releases that this exact tag/asset exists (2026-07-26); a future k8s
/// version needing a different etcd version is a manual follow-up — this is
/// now the LAST hardcoded version default of its kind: `k8s_recipes`' own
/// `stable:/v1.31` fallback was removed once it was caught shipping goldens
/// four minor versions behind `DEFAULT_K8S_VERSION`.
const DEFAULT_ETCD_VERSION: &str = "3.5.17";

pub(crate) struct EtcdBootstrapResult {
    pub endpoints: Vec<String>,
    pub pki_dir: PathBuf,
}

/// `<root>/clusters/<name>/etcd/` — extends the existing per-cluster
/// subdirectory convention (`<root>/clusters/<name>/id_ed25519`).
fn pki_dir(cluster_name: &str) -> PathBuf {
    state_root()
        .join("clusters")
        .join(cluster_name)
        .join("etcd")
}

/// Writes `contents` to `<dir>/<name>`, `0600`. `dir` must already exist
/// (`0700`, set by the caller once per bootstrap).
fn write_pki_file(dir: &Path, name: &str, contents: &str) -> Result<()> {
    let path = dir.join(name);
    std::fs::write(&path, contents).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf("writing {name}", &[("name", name)])
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Writes `contents` to a private local tmpfile (cleaned up by the caller).
///
/// One name PER CALL, `O_EXCL`, mode 0600 — `delonix_state::write_private_temp`.
/// It used to be `delonix-etcd-{pid}-{pid}-{tag}`: the member never entered the
/// name, and `ensure_etcd_running` runs one thread per member in the SAME
/// process, so the members overwrote each other's `server.crt`/`server.key`/
/// `etcd.service` (whose `--name` and listen IP differ per member) and deleted
/// them in their own cleanup — quorum could not form. And `fs::write` created
/// the etcd server KEY at the umask, readable by any local user, at a
/// predictable path (2026-12-02 production review, H30).
fn write_local_tmp(tag: &str, contents: &str) -> Result<PathBuf> {
    delonix_state::write_private_temp(&format!("delonix-etcd-{tag}"), contents.as_bytes()).map_err(
        |e| {
            Error::Invalid(format!(
                "{}: {e}",
                super::po::tf("writing local temporary {tag}", &[("tag", tag)])
            ))
        },
    )
}

/// Renders the systemd unit for one etcd member. Pure (testable). `ExecStart=`
/// is a direct argv list (systemd's own line-continuation syntax, no `sh -c`)
/// — shell metacharacters have no special meaning here at all, sidestepping
/// that class of injection entirely. Every value still comes pre-checked by
/// `valid_endpoint` (defense in depth, matching `lb::ensure_haproxy`'s own
/// treatment of `backend_ips`).
pub(crate) fn build_etcd_unit(
    member_name: &str,
    listen_ip: &str,
    initial_cluster: &str,
    token: &str,
) -> String {
    format!(
        "[Unit]\n\
         Description=etcd (delonix-managed external cluster)\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=notify\n\
         ExecStart=/usr/local/bin/etcd \\\n\
         \x20 --name={member_name} \\\n\
         \x20 --data-dir=/var/lib/etcd \\\n\
         \x20 --listen-peer-urls=https://{listen_ip}:2380 \\\n\
         \x20 --listen-client-urls=https://{listen_ip}:2379,https://127.0.0.1:2379 \\\n\
         \x20 --advertise-client-urls=https://{listen_ip}:2379 \\\n\
         \x20 --initial-advertise-peer-urls=https://{listen_ip}:2380 \\\n\
         \x20 --initial-cluster={initial_cluster} \\\n\
         \x20 --initial-cluster-token={token} \\\n\
         \x20 --initial-cluster-state=new \\\n\
         \x20 --cert-file=/etc/etcd/pki/server.crt \\\n\
         \x20 --key-file=/etc/etcd/pki/server.key \\\n\
         \x20 --peer-cert-file=/etc/etcd/pki/server.crt \\\n\
         \x20 --peer-key-file=/etc/etcd/pki/server.key \\\n\
         \x20 --trusted-ca-file=/etc/etcd/pki/ca.crt \\\n\
         \x20 --peer-trusted-ca-file=/etc/etcd/pki/ca.crt \\\n\
         \x20 --client-cert-auth=true \\\n\
         \x20 --peer-client-cert-auth=true\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         LimitNOFILE=65536\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

/// Pure: the tarball + `SHA256SUMS` URLs for a given etcd version and
/// architecture. Confirmed live against real `etcd-io/etcd` GitHub releases
/// before writing this — same "confirmed live, not assumed" discipline the
/// Debian/Rocky golden-image work already used (their checksum formats turned
/// out to differ).
fn etcd_release_asset_url(version: &str, arch: &str) -> (String, String) {
    let base = format!("https://github.com/etcd-io/etcd/releases/download/v{version}");
    (
        format!("{base}/{}", etcd_asset_name(version, arch)),
        format!("{base}/SHA256SUMS"),
    )
}

fn etcd_asset_name(version: &str, arch: &str) -> String {
    format!("etcd-v{version}-linux-{arch}.tar.gz")
}

/// The architecture is part of the name: a cache filled for one kind of node
/// must never be handed to another.
fn etcd_cache_dir(version: &str, arch: &str) -> PathBuf {
    state_root()
        .join("bin")
        .join(format!("etcd-{version}-{arch}"))
}

/// The etcd version in a kubeadm image tag. `registry.k8s.io/etcd:3.6.8-0`
/// carries the image's own build number after the `-`; the etcd release is
/// `3.6.8`, and asking GitHub for `v3.6.8-0` is a 404 (#1785).
pub(crate) fn etcd_version_of_image_tag(tag: &str) -> &str {
    match tag.rsplit_once('-') {
        Some((version, build))
            if !build.is_empty() && build.bytes().all(|b| b.is_ascii_digit()) =>
        {
            version
        }
        _ => tag,
    }
}

/// `uname -m` in the spelling etcd's release assets use, for the two
/// architectures this engine supports. PURE.
fn etcd_arch(machine: &str) -> Option<&'static str> {
    match machine.trim() {
        "x86_64" | "amd64" => Some("amd64"),
        "aarch64" | "arm64" => Some("arm64"),
        _ => None,
    }
}

/// The etcd asset architecture of the NODE: the binaries run there, and this
/// host's own architecture says nothing about it.
pub(crate) fn node_etcd_arch(target: &SshTarget) -> Result<&'static str> {
    let machine = remote::ssh_run_stdout(target, "uname -m")?;
    etcd_arch(&machine).ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "[{host}] no etcd release for the architecture '{arch}'",
            &[("host", &target.host), ("arch", machine.trim())],
        ))
    })
}

/// The binaries of one etcd release, from [`download_and_cache_etcd`].
pub(crate) struct EtcdBinaries {
    pub(crate) etcd: PathBuf,
    pub(crate) etcdctl: PathBuf,
    /// Restores a snapshot. etcd 3.6 took `snapshot restore` out of `etcdctl`
    /// (#1786); 3.5 already ships it here, so there is one spelling to use.
    pub(crate) etcdutl: PathBuf,
}

/// Downloads (and caches) the official etcd binaries for `arch`, verified
/// against the release's own `SHA256SUMS` — same non-negotiable as every
/// other download in this codebase (never installs an unverified binary),
/// mirroring `vmimage::download_cri_bin`'s exact pattern. Cached under
/// `<root>/bin/etcd-<version>-<arch>/`, so this only downloads once per version.
///
/// `pub(crate)`: also the way `cmd::etcd_backup` gets version-matched tools
/// for a STACKED control-plane node, which never installs its own (unlike the
/// external-etcd systemd unit this function was written for).
pub(crate) fn download_and_cache_etcd(version: &str, arch: &str) -> Result<EtcdBinaries> {
    let cache_dir = etcd_cache_dir(version, arch);
    let bins = EtcdBinaries {
        etcd: cache_dir.join("etcd"),
        etcdctl: cache_dir.join("etcdctl"),
        etcdutl: cache_dir.join("etcdutl"),
    };
    let all = [&bins.etcd, &bins.etcdctl, &bins.etcdutl];
    if all.iter().all(|p| p.exists()) {
        return Ok(bins);
    }
    std::fs::create_dir_all(&cache_dir)?;
    let (tarball_url, sums_url) = etcd_release_asset_url(version, arch);
    let asset = etcd_asset_name(version, arch);
    let tmp = cache_dir.join(&asset);
    eprintln!(
        "{}",
        super::po::tf("downloading {asset}...", &[("asset", &asset)])
    );
    stream_download(&tarball_url, &tmp)?;
    let sums = http_get_text(&sums_url)?;
    let expected = sums
        .lines()
        .find(|l| l.trim_end().ends_with(&asset))
        .and_then(|l| l.split_whitespace().next())
        .ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "SHA256SUMS has no entry for {asset}",
                &[("asset", &asset)],
            ))
        })?
        .to_string();
    let got = hex_sha256_file(&tmp)?;
    if got != expected {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Invalid(super::po::tf(
            "invalid checksum for {asset}: expected {expected}, got {got} — download discarded",
            &[("asset", &asset), ("expected", &expected), ("got", &got)],
        )));
    }
    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(&tmp)
        .arg("-C")
        .arg(&cache_dir)
        .status()
        .map_err(|e| {
            Error::Invalid(format!(
                "{}: {e}",
                super::po::tf("extracting {asset}", &[("asset", &asset)])
            ))
        })?;
    if !status.success() {
        return Err(Error::Invalid(super::po::tf(
            "tar -xzf {asset} failed",
            &[("asset", &asset)],
        )));
    }
    let extracted_dir = cache_dir.join(format!("etcd-v{version}-linux-{arch}"));
    for bin in all {
        use std::os::unix::fs::PermissionsExt;
        let name = bin.file_name().unwrap_or_default();
        std::fs::rename(extracted_dir.join(name), bin)?;
        std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755))?;
    }
    let _ = std::fs::remove_dir_all(&extracted_dir);
    let _ = std::fs::remove_file(&tmp);
    Ok(bins)
}

/// Installs+starts etcd on one member: binaries + PKI + systemd unit, same
/// local-tmpfile -> `scp_to` (unprivileged) -> ONE privileged `ssh_run`
/// (mv + chmod + daemon-reload + enable --now) idiom as `prepare_host`/
/// `lb::ensure_haproxy`. Local tmpfiles are always cleaned up, even on
/// failure partway through.
#[allow(clippy::too_many_arguments)]
fn ensure_etcd_running(
    target: &SshTarget,
    label: &str,
    member_name: &str,
    listen_ip: &str,
    initial_cluster: &str,
    token: &str,
    ca_cert_pem: &str,
    leaf: &LeafMaterial,
    etcd_bin: &Path,
    etcdctl_bin: &Path,
) -> Result<()> {
    let unit = build_etcd_unit(member_name, listen_ip, initial_cluster, token);
    let ca_tmp = write_local_tmp("ca.crt", ca_cert_pem)?;
    let cert_tmp = write_local_tmp("server.crt", &leaf.cert_pem)?;
    let key_tmp = write_local_tmp("server.key", &leaf.key_pem)?;
    let unit_tmp = write_local_tmp("etcd.service", &unit)?;

    // One staging directory of this operation's own (see
    // `cluster::stage_files_and_install`), never fixed `/tmp` names a local
    // user could pre-plant — these are the binary systemd runs and the key.
    let result = super::cluster::stage_files_and_install(
        target,
        &[
            (etcd_bin, "etcd"),
            (etcdctl_bin, "etcdctl"),
            (&ca_tmp, "ca.crt"),
            (&cert_tmp, "server.crt"),
            (&key_tmp, "server.key"),
            (&unit_tmp, "etcd.service"),
        ],
        |d| {
            format!(
                "mkdir -p /var/lib/etcd /etc/etcd/pki && \
                 mv {d}/etcd /usr/local/bin/etcd && chmod +x /usr/local/bin/etcd && \
                 mv {d}/etcdctl /usr/local/bin/etcdctl && chmod +x /usr/local/bin/etcdctl && \
                 mv {d}/ca.crt /etc/etcd/pki/ca.crt && \
                 mv {d}/server.crt /etc/etcd/pki/server.crt && \
                 mv {d}/server.key /etc/etcd/pki/server.key && \
                 chmod 0644 /etc/etcd/pki/ca.crt /etc/etcd/pki/server.crt && \
                 chmod 0600 /etc/etcd/pki/server.key && \
                 mv {d}/etcd.service /etc/systemd/system/etcd.service && \
                 systemctl daemon-reload && systemctl enable --now etcd"
            )
        },
    )
    .map(|_| ());

    for p in [&ca_tmp, &cert_tmp, &key_tmp, &unit_tmp] {
        let _ = std::fs::remove_file(p);
    }
    result.map_err(|e| Error::Invalid(format!("[{label}] etcd: {e}")))
}

/// Polls `etcdctl endpoint health --cluster` from one member until the whole
/// cluster reports healthy (a leader has been elected — static bootstrap
/// quorum reached) or `timeout` elapses.
fn wait_for_etcd_healthy(
    target: &SshTarget,
    endpoints: &[String],
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let endpoints_csv = endpoints.join(",");
    let cmd = format!(
        "ETCDCTL_API=3 /usr/local/bin/etcdctl --endpoints={endpoints_csv} \
         --cacert=/etc/etcd/pki/ca.crt --cert=/etc/etcd/pki/server.crt --key=/etc/etcd/pki/server.key \
         endpoint health --cluster"
    );
    loop {
        if remote::ssh_check(target, &cmd) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::Invalid(
                super::po::t("etcd: the cluster did not become healthy within the timeout").into(),
            ));
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Generates the CA, issues one leaf per member (reused for both peer and
/// client/server TLS) + one `apiserver-etcd-client` leaf, installs+starts
/// etcd on every member IN PARALLEL (static bootstrap needs all initial
/// members reachable together, not just faster — same `std::thread::scope`
/// idiom `apply_ssh` already uses for host prep, and the correct choice here
/// too, not just a perf win), then waits for quorum.
pub(crate) fn bootstrap_etcd_cluster(
    cluster_name: &str,
    members: &[(String, SshTarget)],
    _k8s_version: Option<&str>,
) -> Result<EtcdBootstrapResult> {
    // Boundary check too: `pki_dir` joins this into a local path and the CA
    // material is written there.
    if !super::cluster::valid_cluster_name(cluster_name) {
        return Err(Error::Invalid(super::po::tf(
            "etcd: invalid cluster name '{name}'",
            &[("name", cluster_name)],
        )));
    }
    for (label, target) in members {
        if !valid_endpoint(label) {
            return Err(Error::Invalid(super::po::tf(
                "etcd: invalid member name '{label}'",
                &[("label", label)],
            )));
        }
        if !valid_endpoint(&target.host) {
            return Err(Error::Invalid(super::po::tf(
                "etcd: invalid member ip '{ip}'",
                &[("ip", &target.host)],
            )));
        }
    }

    let dir = pki_dir(cluster_name);
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }

    let ca = pki::generate_ca(&format!("{cluster_name}-etcd-ca"))?;
    write_pki_file(&dir, "ca.crt", &ca.cert_pem)?;
    write_pki_file(&dir, "ca.key", &ca.key_pem)?;

    let initial_cluster = members
        .iter()
        .map(|(label, target)| format!("{label}=https://{}:2380", target.host))
        .collect::<Vec<_>>()
        .join(",");
    let token = format!("delonix-{cluster_name}-etcd");
    let endpoints: Vec<String> = members
        .iter()
        .map(|(_, t)| format!("https://{}:2379", t.host))
        .collect();

    // Asked of every member and downloaded before the threads start: two
    // members of one architecture would otherwise race for the same cache.
    let mut binaries = Vec::with_capacity(members.len());
    for (_, target) in members {
        binaries.push(download_and_cache_etcd(
            DEFAULT_ETCD_VERSION,
            node_etcd_arch(target)?,
        )?);
    }

    let errors: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = members
            .iter()
            .zip(&binaries)
            .map(|((label, target), bins)| {
                let ca = &ca;
                let ca_cert_pem = ca.cert_pem.clone();
                let initial_cluster = initial_cluster.clone();
                let token = token.clone();
                let sans = vec![
                    target.host.clone(),
                    label.clone(),
                    "localhost".to_string(),
                    "127.0.0.1".to_string(),
                ];
                scope.spawn(move || -> Result<()> {
                    let leaf = pki::issue_leaf(ca, label, &sans)?;
                    ensure_etcd_running(
                        target,
                        label,
                        label,
                        &target.host,
                        &initial_cluster,
                        &token,
                        &ca_cert_pem,
                        &leaf,
                        &bins.etcd,
                        &bins.etcdctl,
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| match h.join() {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("etcd member thread panicked".to_string()),
            })
            .collect()
    });
    if !errors.is_empty() {
        return Err(Error::Invalid(errors.join("; ")));
    }

    let client_leaf = pki::issue_leaf(
        &ca,
        "apiserver-etcd-client",
        &["apiserver-etcd-client".to_string()],
    )?;
    write_pki_file(&dir, "apiserver-etcd-client.crt", &client_leaf.cert_pem)?;
    write_pki_file(&dir, "apiserver-etcd-client.key", &client_leaf.key_pem)?;

    wait_for_etcd_healthy(&members[0].1, &endpoints, Duration::from_secs(60))?;

    Ok(EtcdBootstrapResult {
        endpoints,
        pki_dir: dir,
    })
}

/// Re-delivers `ca.crt`/`apiserver-etcd-client.{crt,key}` to a control-plane
/// host — called before that host's `kubeadm init`/`kubeadm join
/// --control-plane` runs. Proactive rather than relying on kubeadm's own
/// `--upload-certs` redistribution for external etcd (unvalidated — see
/// AGENTS.md): correctness this way is independent of kubeadm's own
/// behavior, which is a pure follow-up question, not a blocker.
pub(crate) fn push_etcd_client_pki(target: &SshTarget, pki_dir: &Path) -> Result<()> {
    let ca = pki_dir.join("ca.crt");
    let cert = pki_dir.join("apiserver-etcd-client.crt");
    let key = pki_dir.join("apiserver-etcd-client.key");
    super::cluster::stage_files_and_install(
        target,
        &[
            (&ca, "ca.crt"),
            (&cert, "apiserver-etcd-client.crt"),
            (&key, "apiserver-etcd-client.key"),
        ],
        |d| {
            format!(
                "mkdir -p /etc/kubernetes/pki/etcd && \
                 mv {d}/ca.crt /etc/kubernetes/pki/etcd/ca.crt && \
                 mv {d}/apiserver-etcd-client.crt /etc/kubernetes/pki/apiserver-etcd-client.crt && \
                 mv {d}/apiserver-etcd-client.key /etc/kubernetes/pki/apiserver-etcd-client.key && \
                 chmod 0644 /etc/kubernetes/pki/etcd/ca.crt /etc/kubernetes/pki/apiserver-etcd-client.crt && \
                 chmod 0600 /etc/kubernetes/pki/apiserver-etcd-client.key"
            )
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// H30: the members of one bootstrap run in threads of one process and
    /// write the same tags at once. Each must get its own private file.
    #[test]
    fn concurrent_members_never_share_a_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let paths: Vec<(String, std::path::PathBuf)> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|i| {
                    s.spawn(move || {
                        let body = format!("member-{i}");
                        let p = super::write_local_tmp("server.key", &body).unwrap();
                        (body, p)
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let distinct: std::collections::HashSet<_> = paths.iter().map(|(_, p)| p).collect();
        assert_eq!(
            distinct.len(),
            paths.len(),
            "two members shared a temp path"
        );
        for (body, p) in &paths {
            assert_eq!(&std::fs::read_to_string(p).unwrap(), body);
            let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} is {mode:o}", p.display());
            std::fs::remove_file(p).unwrap();
        }
    }

    use super::*;

    #[test]
    fn build_etcd_unit_includes_the_essential_fields() {
        let unit = build_etcd_unit(
            "etcd-1",
            "10.0.1.1",
            "etcd-1=https://10.0.1.1:2380,etcd-2=https://10.0.1.2:2380",
            "tok123",
        );
        assert!(unit.contains("--name=etcd-1"));
        assert!(unit.contains("--listen-peer-urls=https://10.0.1.1:2380"));
        assert!(unit.contains("--listen-client-urls=https://10.0.1.1:2379,https://127.0.0.1:2379"));
        assert!(unit.contains(
            "--initial-cluster=etcd-1=https://10.0.1.1:2380,etcd-2=https://10.0.1.2:2380"
        ));
        assert!(unit.contains("--initial-cluster-token=tok123"));
        assert!(unit.contains("--initial-cluster-state=new"));
        assert!(unit.contains("--cert-file=/etc/etcd/pki/server.crt"));
        assert!(unit.contains("--peer-cert-file=/etc/etcd/pki/server.crt"));
        assert!(unit.contains("--trusted-ca-file=/etc/etcd/pki/ca.crt"));
        assert!(unit.contains("WantedBy=multi-user.target"));
    }

    #[test]
    fn etcd_release_asset_url_points_to_the_real_release() {
        let (tarball, sums) = etcd_release_asset_url("3.5.17", "amd64");
        assert_eq!(
            tarball,
            "https://github.com/etcd-io/etcd/releases/download/v3.5.17/etcd-v3.5.17-linux-amd64.tar.gz"
        );
        assert_eq!(
            sums,
            "https://github.com/etcd-io/etcd/releases/download/v3.5.17/SHA256SUMS"
        );
    }

    /// From what kubeadm writes and what the node says to the file GitHub has:
    /// each half was right alone while the URL was a 404 (#1785).
    #[test]
    fn a_kubeadm_image_tag_and_the_nodes_machine_give_a_real_asset() {
        let (tarball, _) = etcd_release_asset_url(
            etcd_version_of_image_tag("3.6.8-0"),
            etcd_arch("aarch64\n").unwrap(),
        );
        assert_eq!(
            tarball,
            "https://github.com/etcd-io/etcd/releases/download/v3.6.8/etcd-v3.6.8-linux-arm64.tar.gz"
        );
    }

    #[test]
    fn only_a_numeric_build_suffix_is_dropped_from_the_tag() {
        assert_eq!(etcd_version_of_image_tag("3.5.16-0"), "3.5.16");
        assert_eq!(etcd_version_of_image_tag("3.6.8"), "3.6.8");
        assert_eq!(etcd_version_of_image_tag("3.7.0-rc.1"), "3.7.0-rc.1");
        assert_eq!(etcd_version_of_image_tag("3.7.0-rc.1-0"), "3.7.0-rc.1");
    }

    #[test]
    fn an_unknown_machine_is_not_given_somebody_elses_binary() {
        assert_eq!(etcd_arch("x86_64"), Some("amd64"));
        assert_eq!(etcd_arch("riscv64"), None);
        assert_eq!(etcd_arch(""), None);
    }
}
