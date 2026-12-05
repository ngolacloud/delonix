//! `delonix node-api` — the CLI as a **client** of `delonix.node.v1` (ADR-0116), the
//! contract this same tree already serves over TCP with mutual TLS (ADR-0096).
//!
//! # Why this exists
//!
//! Phase A (A1–A6) made the node contract remotely consumable: a TLS transport, an
//! enrolled short-lived identity with a CRL (ADR-0097), authorization by the caller's
//! certificate identity with an audit record per call (ADR-0098), readable convergence
//! (ADR-0099), an event stream (ADR-0100) and a placement surface (ADR-0101). Nothing in
//! this repository was a client of it: `node-ca` + `node-enroll` issued client
//! certificates **no client in the tree used**, and the only delonix↔delonix links were
//! `ssh` (`cluster apply`) and the WireGuard dataplane. This module is that client.
//!
//! # Shape
//!
//! * **Reads only** (ADR-0116 D4). A mutating verb is refused BY NAME with the reason and
//!   the path that does work today — not quietly absent, because an absent verb reads as
//!   "not thought about" and a refused one reads as "decided". A remote mutation needs the
//!   `Operation` ledger, `WatchOperation` and the `Idempotency-Key`/`If-Match` rules of
//!   ADR-0042 D2 threaded through a CLI's retries; that is a second ADR, not a flag.
//! * **`--server` is required, never discovered.** There is no fleet registry (ADR-0114
//!   §2) and this module does not invent one: the address is an argument, like
//!   `cluster apply`'s SSH target or a provider's `base_url`.
//! * **gRPC only** (ADR-0116 D3). It is the surface `buf breaking` guards and the one the
//!   stability tiers of ADR-0107 are written against. The REST encoding exists for
//!   callers that are not this binary.
//! * **No fallback to an unverified connection.** A client that quietly skips
//!   verification teaches people to run without it; the handshake's own reason is
//!   reported instead.
//!
//! The spelling is `node-api`, not `node`: `delonix node` is a hidden Docker/Podman
//! compatibility stub, and this joins the `node-ca`/`node-enroll` family that talks to
//! `serve node-api`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Subcommand;
use delonix_model::{Error, Result};

use delonix_node_api::proto::v1::node_service_client::NodeServiceClient;
use delonix_node_api::proto::v1::{
    Capacity, GetCapacityRequest, GetHealthRequest, GetNodeInfoRequest, Health,
    ListProvidersRequest, NodeInfo,
};

use super::output::{self, OutputFormat};

/// Where to reach the node, and with what identity. Flattened into every verb, so the
/// flags read the same everywhere (`-o json` behaves identically too — ADR-0005).
#[derive(Debug, Clone, clap::Args)]
pub struct Target {
    /// `host:port` of the node's `serve node-api` TCP listener. Required: there is no
    /// registry to discover it from.
    #[arg(long, value_name = "HOST:PORT")]
    server: String,
    /// PEM of the node CA whose signature the SERVER's certificate must carry — the
    /// trust anchor `node-ca init` produced.
    #[arg(long, value_name = "PATH")]
    ca: PathBuf,
    /// PEM of this caller's client certificate (`node-enroll` wrote it).
    #[arg(long, value_name = "PATH")]
    client_cert: PathBuf,
    /// PEM of this caller's private key. Never transmitted.
    #[arg(long, value_name = "PATH")]
    client_key: PathBuf,
    /// The name to verify the server's certificate against, when it differs from the
    /// host in `--server` (a node reached by IP whose certificate names its hostname).
    #[arg(long, value_name = "NAME")]
    server_name: Option<String>,
    /// Seconds to wait for the connection before giving up.
    #[arg(long, value_name = "SECS", default_value_t = 10)]
    connect_timeout: u64,
}

#[derive(Subcommand)]
pub enum NodeApiCmd {
    /// What a remote node is: engine, kernel, arch, and its placement labels.
    ///
    /// Includes the taints a scheduler honours and the cordon flag the node enforces.
    Info {
        #[command(flatten)]
        target: Target,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Table)]
        output: OutputFormat,
    },
    /// Whether a remote node can run workloads, and the conditions behind the verdict.
    Health {
        #[command(flatten)]
        target: Target,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Table)]
        output: OutputFormat,
    },
    /// What room a remote node has.
    ///
    /// A value that could not be measured is NAMED, never reported as zero.
    Capacity {
        #[command(flatten)]
        target: Target,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Table)]
        output: OutputFormat,
    },
    /// The providers a remote node has, as that node reports them.
    Providers {
        #[command(flatten)]
        target: Target,
        #[arg(short, long, value_enum, default_value_t = OutputFormat::Table)]
        output: OutputFormat,
    },
    /// Not built: changing a remote node's labels is a mutation (ADR-0116 D4).
    #[command(hide = true)]
    Label,
    /// Not built: changing a remote node's taints is a mutation (ADR-0116 D4).
    #[command(hide = true)]
    Taint,
    /// Not built: cordoning a remote node is a mutation (ADR-0116 D4).
    #[command(hide = true)]
    Cordon,
    /// Not built: uncordoning a remote node is a mutation (ADR-0116 D4).
    #[command(hide = true)]
    Uncordon,
    /// Not built: applying a stack on a remote node is a mutation (ADR-0116 D4).
    #[command(hide = true)]
    Apply,
}

/// The sentence every mutating verb answers with. One message, because the reason is the
/// same for all five and five different wordings would read as five different states.
fn refuse_mutation(verb: &str) -> Error {
    Error::Invalid(super::po::tf(
        "node-api {verb}: a remote MUTATION is not built (ADR-0116 D4) — this client reads. \
         A write needs the operation ledger, WatchOperation and the idempotency/ETag rules \
         threaded through a CLI's retries, which is its own decision. Today: run the \
         command on that node (over ssh), or apply a `kind: Node` manifest there.",
        &[("verb", verb)],
    ))
}

pub(crate) fn run(cmd: NodeApiCmd) -> Result<()> {
    match cmd {
        NodeApiCmd::Label => Err(refuse_mutation("label")),
        NodeApiCmd::Taint => Err(refuse_mutation("taint")),
        NodeApiCmd::Cordon => Err(refuse_mutation("cordon")),
        NodeApiCmd::Uncordon => Err(refuse_mutation("uncordon")),
        NodeApiCmd::Apply => Err(refuse_mutation("apply")),

        NodeApiCmd::Info { target, output } => {
            let info = block_on(&target, |mut c| async move {
                c.get_node_info(GetNodeInfoRequest::default())
                    .await
                    .map(|r| r.into_inner())
            })?;
            match output {
                OutputFormat::Json => output::print_json(std::slice::from_ref(&info)),
                OutputFormat::Table => {
                    print_info(&info);
                    Ok(())
                }
            }
        }

        NodeApiCmd::Health { target, output } => {
            let health = block_on(&target, |mut c| async move {
                c.get_health(GetHealthRequest::default())
                    .await
                    .map(|r| r.into_inner())
            })?;
            match output {
                OutputFormat::Json => output::print_json(std::slice::from_ref(&health)),
                OutputFormat::Table => {
                    print_health(&health);
                    Ok(())
                }
            }
        }

        NodeApiCmd::Capacity { target, output } => {
            let cap = block_on(&target, |mut c| async move {
                c.get_capacity(GetCapacityRequest::default())
                    .await
                    .map(|r| r.into_inner())
            })?;
            match output {
                OutputFormat::Json => output::print_json(std::slice::from_ref(&cap)),
                OutputFormat::Table => {
                    print_capacity(&cap);
                    Ok(())
                }
            }
        }

        NodeApiCmd::Providers { target, output } => {
            let list = block_on(&target, |mut c| async move {
                c.list_providers(ListProvidersRequest::default())
                    .await
                    .map(|r| r.into_inner().providers)
            })?;
            match output {
                OutputFormat::Json => output::print_json(&list),
                OutputFormat::Table => {
                    for p in &list {
                        // `available` is the node's own verdict on the provider; printing the id
                        // and kind without it would read as "present and working".
                        println!("{}\t{}\tavailable={}", p.id, p.kind, p.available);
                    }
                    Ok(())
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// `host:port` split, refusing what would otherwise reach the resolver as nonsense. Pure.
pub(crate) fn split_hostport(server: &str) -> Result<(String, u16)> {
    // An IPv6 literal must be bracketed, exactly as it is in a URL authority.
    let (host, port) = if let Some(rest) = server.strip_prefix('[') {
        let (h, p) = rest.split_once("]:").ok_or_else(|| {
            Error::Invalid(format!(
                "--server '{server}': an IPv6 address needs brackets and a port, as in [::1]:9443"
            ))
        })?;
        (h.to_string(), p)
    } else {
        let (h, p) = server.rsplit_once(':').ok_or_else(|| {
            Error::Invalid(format!(
                "--server '{server}': no port — the node API has no default port, give host:port"
            ))
        })?;
        // `2001:db8::1:9443` reads as both "that address, port 9443" and "that other
        // address, no port". Refusing is the only answer that cannot dial the wrong
        // thing — the brackets exist for exactly this.
        if h.contains(':') {
            return Err(Error::Invalid(format!(
                "--server '{server}': an IPv6 address must be bracketed, as in [{h}]:{p} — \
                 unbracketed, the last colon could be part of the address or the port separator"
            )));
        }
        (h.to_string(), p)
    };
    if host.is_empty() {
        return Err(Error::Invalid(format!("--server '{server}': empty host")));
    }
    let port: u16 = port.parse().map_err(|_| {
        Error::Invalid(format!(
            "--server '{server}': '{port}' is not a port number (1-65535)"
        ))
    })?;
    if port == 0 {
        return Err(Error::Invalid(format!("--server '{server}': port 0")));
    }
    Ok((host, port))
}

fn read_pem(path: &Path, what: &str) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| {
        Error::Invalid(format!(
            "{what} {}: {e} — this is the material `node-enroll` wrote; pass its path",
            path.display()
        ))
    })
}

/// The client's rustls config: the CA that must have signed the SERVER's certificate, and
/// this caller's own certificate and key. Both halves are required — mutual TLS is the
/// transport (ADR-0096), so there is no anonymous mode to fall back to.
pub(crate) fn client_tls(
    ca_pem: &str,
    client_cert_pem: &str,
    client_key_pem: &str,
) -> Result<Arc<tokio_rustls::rustls::ClientConfig>> {
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();

    let mut roots = RootCertStore::empty();
    let mut added = 0usize;
    for ca in CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
        let ca = ca.map_err(|e| Error::Invalid(format!("--ca (PEM): {e}")))?;
        roots
            .add(ca)
            .map_err(|e| Error::Invalid(format!("--ca: {e}")))?;
        added += 1;
    }
    if added == 0 {
        return Err(Error::Invalid(
            "--ca holds no certificate — without a trust anchor the server cannot be verified, \
             and this client does not connect unverified"
                .into(),
        ));
    }

    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(client_cert_pem.as_bytes())
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| Error::Invalid(format!("--client-cert (PEM): {e}")))?;
    if certs.is_empty() {
        return Err(Error::Invalid(
            "--client-cert holds no certificate — the node API requires a client certificate \
             (ADR-0096); enroll one with `delonix node-enroll`"
                .into(),
        ));
    }
    let key = PrivateKeyDer::from_pem_slice(client_key_pem.as_bytes())
        .map_err(|e| Error::Invalid(format!("--client-key (PEM): {e}")))?;

    let mut cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key)
        .map_err(|e| Error::Invalid(format!("client identity: {e}")))?;
    // gRPC is HTTP/2, and the server negotiates it by ALPN.
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Ok(Arc::new(cfg))
}

/// Connects and runs one call. The CLI is synchronous and ephemeral, so the runtime is
/// built here, used, and dropped with the command — no resident anything (guardrail #1).
fn block_on<T, F, Fut>(target: &Target, call: F) -> Result<T>
where
    F: FnOnce(NodeServiceClient<tonic::transport::Channel>) -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, tonic::Status>>,
{
    let (host, port) = split_hostport(&target.server)?;
    let ca = read_pem(&target.ca, "--ca")?;
    let cert = read_pem(&target.client_cert, "--client-cert")?;
    let key = read_pem(&target.client_key, "--client-key")?;
    let tls = client_tls(&ca, &cert, &key)?;
    let verify_as = target.server_name.clone().unwrap_or_else(|| host.clone());
    let timeout = std::time::Duration::from_secs(target.connect_timeout);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Runtime {
            context: "tokio",
            message: e.to_string(),
        })?;

    rt.block_on(async move {
        let channel = connect(&host, port, &verify_as, tls, timeout).await?;
        call(NodeServiceClient::new(channel))
            .await
            .map_err(|s| status_error(&s))
    })
}

async fn connect(
    host: &str,
    port: u16,
    verify_as: &str,
    tls: Arc<tokio_rustls::rustls::ClientConfig>,
    timeout: std::time::Duration,
) -> Result<tonic::transport::Channel> {
    use tokio_rustls::rustls::pki_types::ServerName;

    let name = ServerName::try_from(verify_as.to_string()).map_err(|e| {
        Error::Invalid(format!(
            "--server-name '{verify_as}': not a name a certificate can be verified against ({e})"
        ))
    })?;
    let addr = format!("{host}:{port}");
    let connector = tokio_rustls::TlsConnector::from(tls);

    // `Endpoint` needs a URI for the HTTP/2 machinery; the connector below is what
    // actually dials, so the authority here is only what tonic puts in `:authority`.
    tonic::transport::Endpoint::try_from(format!("https://{addr}"))
        .map_err(|e| Error::Invalid(format!("--server '{addr}': {e}")))?
        .connect_timeout(timeout)
        .connect_with_connector(tower::service_fn(move |_| {
            let connector = connector.clone();
            let name = name.clone();
            let addr = addr.clone();
            async move {
                let tcp = tokio::net::TcpStream::connect(&addr).await?;
                let tls = connector.connect(name, tcp).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
            }
        }))
        .await
        .map_err(|e| {
            Error::Unavailable(format!(
                "node-api at {host}:{port}: {e} — check the node is serving \
                 `serve node-api` on that address, that --ca is the CA that signed ITS \
                 certificate, and that this client's certificate is not expired or revoked"
            ))
        })
}

/// A gRPC failure, in the engine's own error vocabulary. The status code carries the
/// remedy: a refused certificate and a missing RPC are different problems with different
/// fixes, and collapsing both into "it failed" costs an operator an afternoon.
fn status_error(s: &tonic::Status) -> Error {
    use tonic::Code;
    let msg = s.message().to_string();
    match s.code() {
        Code::Unauthenticated => Error::PermissionDenied(format!(
            "node-api: the node refused this client's identity: {msg} — the certificate must \
             chain to the node CA the server was given as --tls-client-ca, and must not be in \
             its CRL (ADR-0097/0098)"
        )),
        Code::PermissionDenied => Error::PermissionDenied(format!(
            "node-api: this identity is not authorized for that call: {msg} — the node's \
             authorization policy grants per certificate identity (ADR-0098)"
        )),
        Code::Unimplemented => Error::Invalid(format!(
            "node-api: that node does not implement this RPC: {msg} — the contract is served \
             in tiers (ADR-0107); `node-api info` reports the engine version"
        )),
        Code::NotFound => Error::NotFound(format!("node-api: {msg}")),
        Code::Unavailable => Error::Unavailable(format!("node-api: {msg}")),
        Code::DeadlineExceeded => Error::Timeout(format!("node-api: {msg}")),
        _ => Error::Runtime {
            context: "node-api",
            message: format!("{:?}: {msg}", s.code()),
        },
    }
}

// ---------------------------------------------------------------------------
// Human views
// ---------------------------------------------------------------------------

fn print_info(i: &NodeInfo) {
    println!("hostname:\t{}", i.hostname);
    println!("engine:\t{} ({})", i.engine_version, i.engine_commit);
    println!("api:\t{}", i.api_version);
    println!("kernel:\t{}\t{}", i.kernel, i.arch);
    println!("rootless:\t{}", i.rootless);
    println!(
        "cgroup:\t{} (delegated={})",
        i.cgroup_driver, i.cgroup_delegated
    );
    println!("workloads:\t{}", i.supported_workload_types.join(", "));
    println!(
        "schedulable:\t{}{}",
        !i.unschedulable,
        if i.unschedulable_reason.is_empty() {
            String::new()
        } else {
            format!(" ({})", i.unschedulable_reason)
        }
    );
    println!(
        "generation:\t{} (observed {})",
        i.generation, i.observed_generation
    );
    // The two keys a regional consumer came for (ADR-0115). Printed even when absent,
    // because "this node declares no region" is an answer and a blank line is not.
    let region = i
        .labels
        .get(delonix_model::node_meta::TOPOLOGY_REGION)
        .map(String::as_str)
        .unwrap_or("-");
    let zone = i
        .labels
        .get(delonix_model::node_meta::TOPOLOGY_ZONE)
        .map(String::as_str)
        .unwrap_or("-");
    println!("region/zone:\t{region}\t{zone}");
    if !i.labels.is_empty() {
        let mut keys: Vec<_> = i.labels.keys().collect();
        keys.sort();
        println!(
            "labels:\t{}",
            keys.iter()
                .map(|k| format!("{k}={}", i.labels[*k]))
                .collect::<Vec<_>>()
                .join(",")
        );
    }
    for t in &i.taints {
        println!("taint:\t{}={}:{}", t.key, t.value, t.effect);
    }
}

fn print_health(h: &Health) {
    println!("overall:\t{}", condition_word(h.overall));
    for c in &h.conditions {
        println!(
            "{}\t{}\t{}\t{}",
            c.r#type,
            condition_word(c.status),
            c.reason,
            c.message
        );
    }
}

/// The condition's word. `UNKNOWN` is NOT folded into "no": "unknown" and "no" have
/// opposite remedies, and the node API says so in its own doc comment.
fn condition_word(status: i32) -> &'static str {
    use delonix_node_api::proto::v1::ConditionStatus;
    match ConditionStatus::try_from(status) {
        Ok(ConditionStatus::True) => "true",
        Ok(ConditionStatus::False) => "false",
        Ok(ConditionStatus::Unknown) => "unknown",
        _ => "unspecified",
    }
}

fn print_capacity(c: &Capacity) {
    println!(
        "cpu:\t{} m allocatable of {} m",
        c.cpu_millis_allocatable, c.cpu_millis_total
    );
    println!(
        "memory:\t{} B allocatable of {} B",
        c.memory_bytes_allocatable, c.memory_bytes_total
    );
    println!("pids:\t{}", c.pids_allocatable);
    println!(
        "running:\t{} container(s), {} vm(s)",
        c.containers_running, c.vms_running
    );
    for fs in &c.filesystems {
        println!(
            "fs {} ({}):\t{} B free of {} B",
            fs.mountpoint, fs.role, fs.bytes_available, fs.bytes_total
        );
    }
    // The whole point of the `unmeasured` list: a zero from a failed measurement is not
    // a zero, so it is named instead of printed as a number.
    if !c.unmeasured.is_empty() {
        println!("unmeasured:\t{}", c.unmeasured.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostport_accepts_names_ipv4_and_bracketed_ipv6() {
        assert_eq!(
            split_hostport("node1.example:9443").unwrap(),
            ("node1.example".to_string(), 9443)
        );
        assert_eq!(
            split_hostport("10.0.0.7:443").unwrap(),
            ("10.0.0.7".to_string(), 443)
        );
        assert_eq!(
            split_hostport("[2001:db8::1]:9443").unwrap(),
            ("2001:db8::1".to_string(), 9443)
        );
    }

    /// There is no default port, so a bare host is a refusal and not a guess: guessing
    /// would dial something nobody asked for.
    #[test]
    fn hostport_refuses_what_would_otherwise_be_guessed() {
        for bad in [
            "node1.example",
            "",
            ":9443",
            "node1:0",
            "node1:https",
            "node1:70000",
            "2001:db8::1:9443",
        ] {
            assert!(
                split_hostport(bad).is_err(),
                "must refuse {bad:?} instead of guessing"
            );
        }
    }

    /// Mutual TLS is the transport: a missing trust anchor or a missing client identity
    /// is a refusal, never a silent downgrade to an unverified connection.
    #[test]
    fn client_tls_refuses_an_empty_ca_or_an_empty_client_cert() {
        let err = client_tls("", "", "").expect_err("no CA, no connection");
        assert!(
            err.to_string().contains("--ca"),
            "the refusal must name the flag: {err}"
        );
    }

    /// Every mutating verb refuses, and the message says what DOES work. A verb that
    /// merely did nothing would read as a bug.
    #[test]
    fn every_mutating_verb_is_refused_by_name_with_the_path_that_works() {
        for cmd in [
            NodeApiCmd::Label,
            NodeApiCmd::Taint,
            NodeApiCmd::Cordon,
            NodeApiCmd::Uncordon,
            NodeApiCmd::Apply,
        ] {
            let err = run(cmd).expect_err("a remote mutation is not built");
            let text = err.to_string();
            assert!(
                text.contains("ADR-0116") && text.contains("ssh"),
                "the refusal must cite the decision and the remedy: {text}"
            );
        }
    }

    /// `UNKNOWN` must not read as `false`: the node API's own doctrine is that the two
    /// have opposite remedies.
    #[test]
    fn unknown_is_not_folded_into_false() {
        use delonix_node_api::proto::v1::ConditionStatus;
        assert_eq!(condition_word(ConditionStatus::Unknown as i32), "unknown");
        assert_eq!(condition_word(ConditionStatus::False as i32), "false");
        assert_eq!(condition_word(ConditionStatus::True as i32), "true");
    }
}
