//! `delonix app deploy` — one command from a generated project to a public URL.
//!
//! The gap it closes. `delonix init -t django` writes a project that already
//! carries everything a deploy needs: a distroless `Dockerfile.prod`, a Helm
//! chart under `deploy/helm/<name>/` with a Deployment, a Service, an Ingress
//! and a database, and `delonix net tunnel` can publish a local port. What was
//! missing was the SEQUENCE — find a cluster that actually answers, build the
//! production image, get it into the nodes without a registry, install the
//! chart with the right host name, and point a tunnel at the result. Done by
//! hand that is eight commands, four of which have to be run in an order
//! nothing writes down, and the host name has to be known BEFORE the chart is
//! installed or the framework answers 400 to every request.
//!
//! Three decisions worth stating, because each one was the second attempt:
//!
//! 1. **The cluster is chosen by `cluster health`, never by `cluster ls`.**
//!    `cluster ls` computes STATE as "every node container is running", so a
//!    cluster whose control-plane died — a failed `kubeadm` bootstrap, or a
//!    host reboot — is listed as `up`. Measured on this host: two clusters
//!    reported `up` by `ls` while `health` said "control-plane did not answer
//!    /readyz" for both. Deploying into one of those fails several minutes
//!    later inside `helm`, with an error about the apiserver instead of about
//!    the cluster.
//!
//! 2. **The tunnel is opened BEFORE the chart is installed.** The public host
//!    has to be in the chart's values, because a framework that validates the
//!    `Host` header refuses everything it was not told about (Django answers
//!    `400 DisallowedHost`) and the health probe, which runs before host
//!    validation, keeps reporting the pod alive while it happens. Opening the
//!    tunnel first costs nothing — the provider's agent connects outward and
//!    is handed a URL without anything listening on the local port yet — and
//!    it turns a deploy-then-upgrade-then-restart dance into one install.
//!
//! 3. **The image gets into the cluster with `cluster load`, never a
//!    registry.** The chart's `image.pullPolicy` is `IfNotPresent` for the
//!    same reason: a locally built image has no registry to be pulled from,
//!    and `Always` makes every pod `ImagePullBackOff`.
//!
//! What it does NOT do: it does not install an ingress controller, and on a
//! local cluster that has none the tunnel reaches the Service through a
//! `kubectl port-forward` rather than through the Ingress. The Ingress object
//! is still installed and still correct — it is what a cluster WITH a
//! controller and a public address routes on — and the command says so in its
//! output rather than implying the traffic took a path it did not take.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use delonix_model::{Error, Result};

/// How long `helm --wait` is given before it gives up, in seconds. Generous on
/// purpose: the first install pulls a PostgreSQL image, starts a StatefulSet,
/// runs the migration Job and only then can the pods pass readiness.
const DEFAULT_TIMEOUT_SECS: u64 = 600;

#[derive(clap::Subcommand, Debug)]
pub enum AppCmd {
    /// Build, deploy to a Kubernetes cluster and publish: one command, one public URL.
    ///
    /// Takes a project `delonix init` generated (one with `deploy/helm/` and a
    /// `Dockerfile.prod`), finds a cluster whose control-plane answers — or
    /// creates one — builds the production image into the nodes without a
    /// registry, installs the chart, and holds a tunnel open on the public URL
    /// it prints. Ctrl-C tears the tunnel down and leaves the deploy running.
    Deploy {
        /// Application name. Omit to read it from `deploy/helm/` in the project.
        name: Option<String>,
        /// Project directory (default: the current one).
        #[arg(short = 'd', long)]
        dir: Option<PathBuf>,
        /// Cluster to deploy into. Omit to use the first healthy one, or create one.
        #[arg(long)]
        cluster: Option<String>,
        /// Kubernetes namespace (created when it does not exist).
        #[arg(short = 'n', long, default_value = "default")]
        namespace: String,
        /// Tag of the image this builds and the chart runs.
        #[arg(long, default_value = "prod")]
        tag: String,
        /// Which engine builds the image: this one, or Docker/Podman.
        #[arg(long, default_value = "delonix", value_parser = ["delonix", "docker", "podman"])]
        engine: String,
        /// Deploy without publishing it: no tunnel, no public URL.
        #[arg(long)]
        no_tunnel: bool,
        /// Tunnel provider.
        #[arg(long, default_value = "pinggy", value_parser = ["pinggy", "ngrok", "cloudflare"])]
        provider: String,
        /// Refuse to create a cluster: fail instead when none is healthy.
        #[arg(long)]
        no_create_cluster: bool,
        /// A `--set` passed straight to Helm (repeatable).
        #[arg(long = "set", value_name = "KEY=VALUE")]
        set: Vec<String>,
        /// A values file passed straight to Helm (repeatable).
        #[arg(short = 'f', long = "values", value_name = "FILE")]
        values: Vec<PathBuf>,
        /// Seconds Helm waits for the release to become ready.
        #[arg(long, default_value_t = DEFAULT_TIMEOUT_SECS)]
        timeout: u64,
        /// Print every command this would run, and run none of them.
        #[arg(long)]
        dry_run: bool,
    },
}

pub fn run(action: AppCmd) -> Result<()> {
    match action {
        AppCmd::Deploy {
            name,
            dir,
            cluster,
            namespace,
            tag,
            engine,
            no_tunnel,
            provider,
            no_create_cluster,
            set,
            values,
            timeout,
            dry_run,
        } => deploy(DeployOpts {
            name,
            dir: dir.unwrap_or_else(|| PathBuf::from(".")),
            cluster,
            namespace,
            tag,
            engine,
            no_tunnel,
            provider,
            no_create_cluster,
            set,
            values,
            timeout,
            dry_run,
        }),
    }
}

struct DeployOpts {
    name: Option<String>,
    dir: PathBuf,
    cluster: Option<String>,
    namespace: String,
    tag: String,
    engine: String,
    no_tunnel: bool,
    provider: String,
    no_create_cluster: bool,
    set: Vec<String>,
    values: Vec<PathBuf>,
    timeout: u64,
    dry_run: bool,
}

/// What the project on disk turned out to be: the chart to install, the
/// Dockerfile to build and the name both of them answer to.
#[derive(Debug)]
struct Project {
    name: String,
    dir: PathBuf,
    chart: PathBuf,
    dockerfile: PathBuf,
}

/// Reads the project's shape off the disk, and refuses early and by name when
/// it is not one this command can deploy.
///
/// The error messages matter more than the happy path here: the two ways to
/// arrive at this command with nothing to deploy are being in the wrong
/// directory and having scaffolded one of the service templates (`nginx`,
/// `haproxy`, `httpd`, `odoo`, `wordpress`), which carry no chart. Both used to
/// surface as a `helm` error
/// about a missing `Chart.yaml` in a path the user never typed.
fn resolve_project(o: &DeployOpts) -> Result<Project> {
    let dir = o.dir.canonicalize().map_err(|e| {
        Error::Invalid(format!(
            "app deploy: project directory {}: {e}",
            o.dir.display()
        ))
    })?;
    let helm = dir.join("deploy").join("helm");
    if !helm.is_dir() {
        return Err(Error::Invalid(format!(
            "app deploy: {} has no deploy/helm/ — this command deploys a project \
             `delonix init` generated from an application template (django, fastapi, \
             go, rust, node, nestjs, nextjs, laravel); the service templates (nginx, \
             haproxy, httpd, odoo, wordpress) ship no chart",
            dir.display()
        )));
    }
    // The name, in order: what was asked for, then the single chart directory
    // under deploy/helm/. Never the project directory's own name as a silent
    // third guess — a chart whose directory does not match is a `helm` error
    // three steps later, about a path the user did not type.
    let name = match &o.name {
        Some(n) => n.clone(),
        None => {
            let mut charts: Vec<String> = std::fs::read_dir(&helm)?
                .flatten()
                .filter(|e| e.path().join("Chart.yaml").is_file())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            charts.sort();
            match charts.len() {
                1 => charts.remove(0),
                0 => {
                    return Err(Error::Invalid(format!(
                        "app deploy: {} holds no chart (no <name>/Chart.yaml)",
                        helm.display()
                    )));
                }
                _ => {
                    return Err(Error::Invalid(format!(
                        "app deploy: {} holds several charts ({}) — name the one to deploy",
                        helm.display(),
                        charts.join(", ")
                    )));
                }
            }
        }
    };
    let chart = helm.join(&name);
    if !chart.join("Chart.yaml").is_file() {
        return Err(Error::Invalid(format!(
            "app deploy: no chart for '{name}': {} does not exist",
            chart.join("Chart.yaml").display()
        )));
    }
    // Dockerfile.prod and not Dockerfile: in a generated project the plain
    // `Dockerfile` is the DEVELOPMENT image (a shell, the test tools, an
    // autoreloader) and publishing that is the mistake the split exists to
    // prevent. A project that predates the split has only `Dockerfile`, and
    // that one is the production image — so fall back, rather than refuse.
    let prod = dir.join("Dockerfile.prod");
    let plain = dir.join("Dockerfile");
    let dockerfile = if prod.is_file() {
        prod
    } else if plain.is_file() {
        plain
    } else {
        return Err(Error::Invalid(format!(
            "app deploy: {} has neither Dockerfile.prod nor Dockerfile",
            dir.display()
        )));
    };
    Ok(Project {
        name,
        dir,
        chart,
        dockerfile,
    })
}

/// This binary, so every step runs the engine the user invoked and not whatever
/// `delonix` happens to be first on `PATH` (an installed 0.2.0 next to a
/// freshly built tree is exactly the mismatch the CLI inventory gate exists for).
fn own_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("delonix"))
}

/// Runs a command, streaming its output, and fails with the command line in the
/// message. `dry` prints it and runs nothing.
fn step(label: &str, bin: &Path, args: &[&str], cwd: Option<&Path>, dry: bool) -> Result<()> {
    let line = format!("{} {}", bin.display(), args.join(" "));
    if dry {
        println!("  would run: {line}");
        return Ok(());
    }
    println!("==> {label}");
    let mut cmd = Command::new(bin);
    cmd.args(args);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    let status = cmd
        .status()
        .map_err(|e| Error::Invalid(format!("app deploy: cannot run `{line}`: {e}")))?;
    if !status.success() {
        return Err(Error::Invalid(format!(
            "app deploy: `{line}` failed ({status})"
        )));
    }
    Ok(())
}

/// Runs a command and captures its stdout, for the steps whose OUTPUT is the
/// point (the cluster list, the tunnel's URL).
fn capture(bin: &Path, args: &[&str]) -> Result<(bool, String)> {
    let out = Command::new(bin)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .map_err(|e| {
            Error::Invalid(format!(
                "app deploy: cannot run `{} {}`: {e}",
                bin.display(),
                args.join(" ")
            ))
        })?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// The cluster names `cluster ls` knows about, in the order it prints them.
pub(crate) fn cluster_names(table: &str) -> Vec<String> {
    table
        .lines()
        .skip(1) // the NAME MODE STATE … header
        .filter_map(|l| l.split_whitespace().next())
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect()
}

/// Picks the cluster to deploy into: the one that was asked for, or the first
/// one whose control-plane actually answers.
///
/// `cluster health` is the whole point (see this module's doc-comment): it
/// exits non-zero on anything short of a live control-plane with every node
/// `Ready`, which is the only question that matters before a `helm install`.
fn pick_cluster(o: &DeployOpts, exe: &Path, project_name: &str) -> Result<String> {
    if let Some(name) = &o.cluster {
        if o.dry_run {
            return Ok(name.clone());
        }
        let (ok, _) = capture(exe, &["cluster", "health", name])?;
        if !ok {
            return Err(Error::Invalid(format!(
                "app deploy: cluster '{name}' is not healthy — `delonix cluster health {name}` \
                 says why. `delonix cluster ls` reporting it as `up` only means its node \
                 containers are running, not that the control-plane answers"
            )));
        }
        return Ok(name.clone());
    }
    if o.dry_run {
        return Ok("<the first healthy cluster>".to_string());
    }
    let (_, table) = capture(exe, &["cluster", "ls"])?;
    let candidates = cluster_names(&table);
    for name in &candidates {
        println!("==> checking cluster '{name}'");
        let (ok, _) = capture(exe, &["cluster", "health", name])?;
        if ok {
            println!("    '{name}': control-plane answers, every node Ready");
            return Ok(name.clone());
        }
        println!("    '{name}': not healthy — skipping");
    }
    if o.no_create_cluster {
        return Err(Error::Invalid(format!(
            "app deploy: no healthy cluster{} and --no-create-cluster was given",
            if candidates.is_empty() {
                String::new()
            } else {
                format!(" among {}", candidates.join(", "))
            }
        )));
    }
    // A name of the project's own, so a second `app deploy` of the same project
    // finds the cluster it made last time instead of making another.
    let name = format!("{project_name}-lab");
    if candidates.iter().any(|c| c == &name) {
        return Err(Error::Invalid(format!(
            "app deploy: cluster '{name}' exists and is NOT healthy. Either fix it \
             (`delonix cluster health {name}`) or remove it (`delonix cluster destroy \
             {name}`) — this command will not destroy a cluster for you"
        )));
    }
    println!("==> no healthy cluster: creating '{name}'");
    step(
        &format!("creating cluster '{name}'"),
        exe,
        &["cluster", "create", "--name", &name],
        None,
        false,
    )?;
    Ok(name)
}

/// Builds the production image and gets it into the cluster's nodes.
///
/// Two engines, because one of them cannot always do the job. The `delonix`
/// path is one step (`build` writes into the same image store `cluster load`
/// reads), but a rootless `COPY --chown` needs a mapped user namespace, and on
/// a host without one it fails on exactly the line that gives `/data` to the
/// distroless `nonroot` user — measured. `--engine docker` bridges through an
/// archive instead, which is three commands rather than one but is made of
/// nothing but documented ones.
fn build_and_load(o: &DeployOpts, p: &Project, exe: &Path, cluster: &str) -> Result<String> {
    let image = format!("{}:{}", p.name, o.tag);
    let dockerfile = p
        .dockerfile
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Dockerfile".to_string());
    if o.engine == "delonix" {
        step(
            &format!("building {image} from {dockerfile}"),
            exe,
            &["build", "-f", &dockerfile, "-t", &image, "."],
            Some(&p.dir),
            o.dry_run,
        )?;
    } else {
        let engine = PathBuf::from(&o.engine);
        step(
            &format!("building {image} from {dockerfile} with {}", o.engine),
            &engine,
            &["build", "-f", &dockerfile, "-t", &image, "."],
            Some(&p.dir),
            o.dry_run,
        )?;
        // `cluster load` reads this engine's own image store, so an image built
        // by another engine has to be carried across. An archive in the
        // project's own directory, not /tmp: it is large, it is removed below,
        // and a /tmp that is a small tmpfs is a failure mode nobody expects
        // from a deploy.
        let archive = p.dir.join(format!(".{}-{}.oci.tar", p.name, o.tag));
        let archive_s = archive.to_string_lossy().into_owned();
        step(
            &format!("saving {image} to an archive"),
            &engine,
            &["save", "-o", &archive_s, &image],
            Some(&p.dir),
            o.dry_run,
        )?;
        step(
            &format!("importing {image} into the Delonix image store"),
            exe,
            &["image", "load", "-i", &archive_s],
            Some(&p.dir),
            o.dry_run,
        )?;
        if !o.dry_run {
            let _ = std::fs::remove_file(&archive);
        }
    }
    step(
        &format!("loading {image} into the nodes of '{cluster}' (no registry)"),
        exe,
        &["cluster", "load", &image, "--name", cluster],
        None,
        o.dry_run,
    )?;
    Ok(image)
}

/// The host name out of a tunnel URL, which is what the chart needs (`Host:`
/// headers and the Ingress rule carry a host, never a scheme or a path).
pub(crate) fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("");
    let host = host.split(':').next().unwrap_or("");
    if host.is_empty() || !host.contains('.') {
        return None;
    }
    Some(host.to_string())
}

/// The PUBLIC URL column of `delonix get gateway`, for the row named `name`.
pub(crate) fn gateway_url(table: &str, name: &str) -> Option<String> {
    for line in table.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.first() != Some(&name) {
            continue;
        }
        // NAME PROVIDER "LOCAL PORT" "PUBLIC URL" STATUS UPTIME — the URL is
        // found by its shape and not by its index, because the widths are
        // padded per row and two of the headers carry a space of their own.
        return cols
            .iter()
            .find(|c| c.starts_with("http://") || c.starts_with("https://"))
            .map(|c| (*c).to_string());
    }
    None
}

/// Is there a StorageClass that a PVC with no `storageClassName` will bind to?
///
/// This is not a nicety. `delonix cluster create` installs no storage
/// provisioner and the cluster it makes has NO StorageClass at all — real
/// `kind` installs `local-path-provisioner` and marks it default, and this
/// engine does not. Measured: the chart's PostgreSQL StatefulSet sat `Pending`
/// forever on "pod has unbound immediate PersistentVolumeClaims", the
/// migration Job retried until its `backoffLimit` ran out, and `helm --wait`
/// reported a timeout about the Deployment — three symptoms, none of them
/// naming the cause.
///
/// So the cause is read here, before the install, and the deploy is told to
/// use an `emptyDir` instead — with a warning, because a database on an
/// `emptyDir` loses its data when the pod is replaced. A cluster that HAS a
/// default class is untouched.
fn has_default_storage_class(kubeconfig: &Path) -> bool {
    let out = Command::new("kubectl")
        .args(["get", "storageclass", "-o", "json"])
        .env("KUBECONFIG", kubeconfig)
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else { return false };
    if !out.status.success() {
        return false;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return false;
    };
    v.get("items")
        .and_then(|i| i.as_array())
        .map(|items| {
            items.iter().any(|sc| {
                sc.pointer("/metadata/annotations/storageclass.kubernetes.io~1is-default-class")
                    .and_then(|a| a.as_str())
                    == Some("true")
            })
        })
        .unwrap_or(false)
}

/// A free TCP port on the host, found by binding to 0 and reading it back —
/// the same way `cmd::compose` finds one for a replica.
fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| Error::Invalid(format!("app deploy: cannot find a free port: {e}")))?;
    let port = l
        .local_addr()
        .map_err(|e| Error::Invalid(format!("app deploy: cannot read the bound port: {e}")))?
        .port();
    Ok(port)
}

fn deploy(o: DeployOpts) -> Result<()> {
    let exe = own_exe();
    let p = resolve_project(&o)?;
    println!("app '{}' — {}", p.name, p.dir.display());
    println!("  chart:      {}", p.chart.display());
    println!("  dockerfile: {}", p.dockerfile.display());

    let cluster = pick_cluster(&o, &exe, &p.name)?;
    let image = build_and_load(&o, &p, &exe, &cluster)?;

    // The tunnel FIRST, so its host is in the values of the one and only
    // install (see decision 2 in this module's doc-comment).
    let local_port = free_port()?;
    let tunnel_name = format!("{}-deploy", p.name);
    let mut public_url: Option<String> = None;
    if !o.no_tunnel {
        let port_s = local_port.to_string();
        step(
            &format!("opening a {} tunnel on :{local_port}", o.provider),
            &exe,
            &[
                "net",
                "tunnel",
                "expose",
                &port_s,
                "--name",
                &tunnel_name,
                "--provider",
                &o.provider,
            ],
            None,
            o.dry_run,
        )?;
        if !o.dry_run {
            let (_, table) = capture(&exe, &["get", "gateway"])?;
            public_url = gateway_url(&table, &tunnel_name);
            if public_url.is_none() {
                return Err(Error::Invalid(format!(
                    "app deploy: the tunnel '{tunnel_name}' came up with no public URL — \
                     `delonix get gateway` shows its state. Deploy without publishing with \
                     --no-tunnel"
                )));
            }
        }
    }
    let public_host = public_url.as_deref().and_then(host_of);

    // --- the install -------------------------------------------------------
    let helm = PathBuf::from("helm");
    let chart_s = p.chart.to_string_lossy().into_owned();
    let timeout_s = format!("{}s", o.timeout);
    let repo_set = format!("image.repository={}", p.name);
    let tag_set = format!("image.tag={}", o.tag);
    let mut args: Vec<String> = vec![
        "upgrade".into(),
        "--install".into(),
        p.name.clone(),
        chart_s,
        "--namespace".into(),
        o.namespace.clone(),
        "--create-namespace".into(),
        "--set".into(),
        repo_set,
        "--set".into(),
        tag_set,
        "--wait".into(),
        "--timeout".into(),
        timeout_s,
    ];
    if let Some(host) = &public_host {
        args.push("--set".into());
        args.push(format!("ingress.host={host}"));
    }
    // The kubeconfig of the cluster this picked, not whatever `~/.kube/config`
    // currently points at: `app deploy --cluster b` must not install into `a`
    // because `a` is the current context.
    let kubeconfig = super::kindmode::kubeconfig_path(&cluster);
    let mut ephemeral_db = false;
    if !o.dry_run && !has_default_storage_class(&kubeconfig) {
        ephemeral_db = true;
        // Two keys, because the generated charts claim storage in two shapes:
        // `postgresql.persistence.enabled` (django's own PostgreSQL
        // StatefulSet) and `persistence.enabled` (laravel's SQLite claim).
        // Setting a key a chart does not declare is inert in Helm — none of
        // these charts ships a values schema — and the alternative is reading
        // and understanding someone's values.yaml from here.
        args.push("--set".into());
        args.push("postgresql.persistence.enabled=false".into());
        args.push("--set".into());
        args.push("persistence.enabled=false".into());
    }
    for f in &o.values {
        args.push("--values".into());
        args.push(f.to_string_lossy().into_owned());
    }
    // Last, so a `--set` of the user's own overrides anything above it.
    for s in &o.set {
        args.push("--set".into());
        args.push(s.clone());
    }
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    if o.dry_run {
        println!(
            "  would run: KUBECONFIG={} helm {}",
            kubeconfig.display(),
            args.join(" ")
        );
    } else {
        println!(
            "==> installing the chart into '{cluster}' (namespace {})",
            o.namespace
        );
        let status = Command::new(&helm)
            .args(&argv)
            .env("KUBECONFIG", &kubeconfig)
            .status()
            .map_err(|e| {
                Error::Invalid(format!(
                    "app deploy: cannot run `helm`: {e} — install it \
                     (https://helm.sh/docs/intro/install/)"
                ))
            })?;
        if !status.success() {
            return Err(Error::Invalid(format!(
                "app deploy: `helm upgrade --install {}` failed ({status}). The release is \
                 still there: `helm --namespace {} status {}` and `kubectl get pods` say why",
                p.name, o.namespace, p.name
            )));
        }
    }

    if o.dry_run {
        println!(
            "  would run: kubectl port-forward svc/{} {local_port}:80",
            p.name
        );
        println!("dry run: nothing was built, created or installed.");
        return Ok(());
    }

    // --- the public URL, and the port-forward that carries it --------------
    println!();
    println!("deployed: {image} → {}/{}", cluster, o.namespace);
    if ephemeral_db {
        println!(
            "warning: cluster '{cluster}' has no default StorageClass, so this was installed \
             with persistence OFF — the database runs on an emptyDir and its data is GONE when \
             the pod is replaced. Install a provisioner (`kubectl apply -f \
             https://raw.githubusercontent.com/rancher/local-path-provisioner/master/deploy/local-path-storage.yaml` \
             and mark it default), or point externalDatabase.url at a real one."
        );
    }
    match (&public_url, &public_host) {
        (Some(url), Some(host)) => {
            println!("public URL: {url}");
            println!(
                "  the chart was installed with ingress.host={host}, so the application \
                 accepts that Host header"
            );
            println!(
                "  the tunnel reaches the Service through a port-forward on :{local_port}; \
                 the Ingress is installed for a cluster that has a controller and an address \
                 of its own"
            );
        }
        _ => println!("not published (--no-tunnel)."),
    }
    println!();
    // One literal with `\n`, not four `println!`s: the trailing `#` comments are
    // column-aligned, and a run of spaces inside a single-line literal is what
    // `no_message_carries_the_indentation_of_its_source_line` refuses — it cannot
    // tell alignment from source indentation. The same shape as `scaffold`'s
    // next-steps block, for the same reason.
    println!(
        "  helm --namespace {ns} status {name}\n  \
         kubectl get pods -l app.kubernetes.io/instance={name}\n  \
         delonix delete gateway {tunnel_name}        # stop publishing\n  \
         helm --namespace {ns} uninstall {name}            # remove the release",
        ns = o.namespace,
        name = p.name,
    );
    println!();

    if o.no_tunnel {
        return Ok(());
    }
    println!("holding the port-forward open — Ctrl-C stops it and the tunnel.");
    let fwd = format!("svc/{}", p.name);
    let map = format!("{local_port}:80");
    catch_stop_signals();
    let spawned = Command::new("kubectl")
        .args([
            "port-forward",
            &fwd,
            &map,
            "--namespace",
            &o.namespace,
            "--address",
            "127.0.0.1",
        ])
        .env("KUBECONFIG", &kubeconfig)
        .spawn();
    // Waited for in a loop rather than with `status()`, so that the stop
    // signal gets a say. Ctrl-C in a terminal reaches `kubectl` too — it
    // shares this process group — but `kill -INT` on this PID alone does not,
    // and then the child has to be ended here or it outlives the teardown.
    let status = match spawned {
        Err(e) => Err(e),
        Ok(mut child) => loop {
            match child.try_wait() {
                Ok(Some(s)) => break Ok(s),
                Err(e) => break Err(e),
                Ok(None) => {
                    if STOPPING.load(Ordering::SeqCst) {
                        let _ = child.kill();
                        break child.wait();
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        },
    };
    // Whatever ended it — Ctrl-C, a lost apiserver, kubectl missing — the
    // tunnel must not be left publishing a port nothing answers on any more.
    // That orphan is the one failure of this command a user cannot see: the
    // URL keeps resolving and starts returning the provider's own 502.
    println!();
    println!("==> stopping the tunnel '{tunnel_name}'");
    let _ = Command::new(&exe)
        .args(["delete", "gateway", &tunnel_name])
        .status();
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Ok(()), // Ctrl-C on a port-forward is a non-zero exit, not a failure
        Err(e) => Err(Error::Invalid(format!(
            "app deploy: cannot run `kubectl port-forward`: {e}"
        ))),
    }
}

/// Set by the stop-signal handler, read by the port-forward wait loop below.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// The stop-signal handler. Async-signal-safe on purpose: one relaxed store to
/// an `AtomicBool` and nothing else — no allocation, no `println!`, no child
/// process. The work it asks for happens in `hold_the_port_forward`.
extern "C" fn on_stop_signal(_sig: libc::c_int) {
    STOPPING.store(true, Ordering::SeqCst);
}

/// Catches the signals that mean "stop" for the duration of the port-forward.
///
/// Without this, Ctrl-C is the one way to end this command and SIGINT's default
/// action kills the process outright: the teardown below never runs, and the
/// tunnel agent is left orphaned and still publishing a local port that
/// nothing answers on any more. `SA_RESETHAND` keeps the escape hatch: the
/// handler runs once, then the disposition is back to the default, so a second
/// Ctrl-C kills the process even if the teardown itself were to hang.
fn catch_stop_signals() {
    // SAFETY: a zeroed `sigaction` is valid, `sigemptyset` initialises the
    // mask it is handed, and the handler is an `extern "C"` function that only
    // stores to a `static AtomicBool`.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_stop_signal as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_names_reads_the_first_column_and_skips_the_header() {
        let table = "NAME   MODE   STATE   CONTROL-PLANES\n\
                     dv01   kind   up      1\n\
                     dv02   kind   2/3 up  1\n";
        assert_eq!(cluster_names(table), vec!["dv01", "dv02"]);
    }

    #[test]
    fn cluster_names_of_an_empty_table_is_empty() {
        // The header alone is what `cluster ls` prints with no clusters, and an
        // empty list has to reach `pick_cluster`'s create branch rather than
        // panicking on a missing row.
        assert!(cluster_names("NAME   MODE   STATE\n").is_empty());
        assert!(cluster_names("").is_empty());
    }

    #[test]
    fn the_public_host_is_read_from_a_url_and_nothing_else() {
        assert_eq!(
            host_of("https://abc-1-2-3-4.a.free.pinggy.link"),
            Some("abc-1-2-3-4.a.free.pinggy.link".to_string())
        );
        // A port and a path are not part of a Host the chart can use.
        assert_eq!(
            host_of("https://x.trycloudflare.com:443/some/path"),
            Some("x.trycloudflare.com".to_string())
        );
        // Not URLs: the provider's status line, a bare word, nothing.
        assert_eq!(host_of("starting"), None);
        assert_eq!(host_of(""), None);
        assert_eq!(host_of("https://localhost"), None);
    }

    #[test]
    fn the_gateway_url_is_found_by_shape_not_by_column_index() {
        // Two headers carry a space ("LOCAL PORT", "PUBLIC URL"), so splitting
        // on whitespace gives more columns than headers and a fixed index
        // reads the wrong one — the bug this test pins.
        let table = "NAME          PROVIDER   LOCAL PORT   PUBLIC URL                      STATUS    UPTIME\n\
                     myshop-deploy pinggy     43187        https://abc.a.free.pinggy.link  running   3s\n";
        assert_eq!(
            gateway_url(table, "myshop-deploy"),
            Some("https://abc.a.free.pinggy.link".to_string())
        );
        // A row for another tunnel is not this one's URL.
        assert_eq!(gateway_url(table, "other"), None);
    }

    #[test]
    fn a_tunnel_that_has_no_url_yet_reports_none_rather_than_a_status_word() {
        let table = "NAME          PROVIDER   LOCAL PORT   PUBLIC URL   STATUS    UPTIME\n\
                     myshop-deploy pinggy     43187        -            starting  0s\n";
        assert_eq!(gateway_url(table, "myshop-deploy"), None);
    }

    /// The orphan this guards against is the one failure of `app deploy` a user
    /// cannot see: Ctrl-C with SIGINT left at its default kills the process
    /// before the teardown, and the tunnel agent keeps publishing a local port
    /// that nothing answers on. Measured on a real deploy before the fix: the
    /// `delonix net tunnel expose` child and its `ssh` survived, and
    /// `delonix get gateway` still read `Running`.
    #[test]
    fn the_stop_signals_are_caught_so_the_teardown_can_run() {
        // SAFETY: `sigaction(2)` with a null action only reads the current
        // disposition; the three it then installs are restored below.
        let saved: Vec<(libc::c_int, libc::sigaction)> =
            [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
                .iter()
                .map(|&sig| unsafe {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(sig, std::ptr::null(), &mut old);
                    (sig, old)
                })
                .collect();

        catch_stop_signals();

        for &(sig, _) in &saved {
            // SAFETY: as above — a null action reads and changes nothing.
            let now = unsafe {
                let mut cur: libc::sigaction = std::mem::zeroed();
                libc::sigaction(sig, std::ptr::null(), &mut cur);
                cur
            };
            assert_ne!(
                now.sa_sigaction,
                libc::SIG_DFL,
                "signal {sig} is still at its default: Ctrl-C would kill this \
                 process before the tunnel is torn down"
            );
            assert_ne!(now.sa_sigaction, libc::SIG_IGN, "signal {sig} is ignored");
        }

        // And the handler does the one thing the wait loop reads.
        STOPPING.store(false, Ordering::SeqCst);
        on_stop_signal(libc::SIGINT);
        assert!(STOPPING.load(Ordering::SeqCst), "the handler set no flag");
        STOPPING.store(false, Ordering::SeqCst);

        for (sig, old) in saved {
            // SAFETY: `old` was read from this process by `sigaction` above.
            unsafe {
                libc::sigaction(sig, &old, std::ptr::null_mut());
            }
        }
    }

    #[test]
    fn a_project_without_a_chart_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let o = DeployOpts {
            name: None,
            dir: dir.path().to_path_buf(),
            cluster: None,
            namespace: "default".into(),
            tag: "prod".into(),
            engine: "delonix".into(),
            no_tunnel: true,
            provider: "pinggy".into(),
            no_create_cluster: true,
            set: vec![],
            values: vec![],
            timeout: 60,
            dry_run: true,
        };
        let err = resolve_project(&o).unwrap_err().to_string();
        assert!(
            err.contains("deploy/helm/"),
            "the error has to name what is missing, not fail inside helm later: {err}"
        );
    }

    #[test]
    fn the_name_comes_from_the_single_chart_directory() {
        let dir = tempfile::tempdir().unwrap();
        let chart = dir.path().join("deploy/helm/myshop");
        std::fs::create_dir_all(&chart).unwrap();
        std::fs::write(chart.join("Chart.yaml"), "name: myshop\n").unwrap();
        std::fs::write(dir.path().join("Dockerfile.prod"), "FROM scratch\n").unwrap();
        let o = DeployOpts {
            name: None,
            dir: dir.path().to_path_buf(),
            cluster: None,
            namespace: "default".into(),
            tag: "prod".into(),
            engine: "delonix".into(),
            no_tunnel: true,
            provider: "pinggy".into(),
            no_create_cluster: true,
            set: vec![],
            values: vec![],
            timeout: 60,
            dry_run: true,
        };
        let p = resolve_project(&o).unwrap();
        assert_eq!(p.name, "myshop");
        assert!(p.dockerfile.ends_with("Dockerfile.prod"));
    }

    #[test]
    fn the_production_dockerfile_is_preferred_and_the_plain_one_is_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let chart = dir.path().join("deploy/helm/app");
        std::fs::create_dir_all(&chart).unwrap();
        std::fs::write(chart.join("Chart.yaml"), "name: app\n").unwrap();
        // Only the plain one: a project that predates the dev/prod split.
        std::fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let mut o = DeployOpts {
            name: None,
            dir: dir.path().to_path_buf(),
            cluster: None,
            namespace: "default".into(),
            tag: "prod".into(),
            engine: "delonix".into(),
            no_tunnel: true,
            provider: "pinggy".into(),
            no_create_cluster: true,
            set: vec![],
            values: vec![],
            timeout: 60,
            dry_run: true,
        };
        assert!(resolve_project(&o)
            .unwrap()
            .dockerfile
            .ends_with("Dockerfile"));
        // Both: the production one wins, so a dev image is never published.
        std::fs::write(dir.path().join("Dockerfile.prod"), "FROM scratch\n").unwrap();
        o.name = None;
        assert!(resolve_project(&o)
            .unwrap()
            .dockerfile
            .ends_with("Dockerfile.prod"));
    }

    #[test]
    fn several_charts_refuse_to_guess() {
        let dir = tempfile::tempdir().unwrap();
        for n in ["a", "b"] {
            let c = dir.path().join("deploy/helm").join(n);
            std::fs::create_dir_all(&c).unwrap();
            std::fs::write(c.join("Chart.yaml"), "x\n").unwrap();
        }
        std::fs::write(dir.path().join("Dockerfile.prod"), "FROM scratch\n").unwrap();
        let o = DeployOpts {
            name: None,
            dir: dir.path().to_path_buf(),
            cluster: None,
            namespace: "default".into(),
            tag: "prod".into(),
            engine: "delonix".into(),
            no_tunnel: true,
            provider: "pinggy".into(),
            no_create_cluster: true,
            set: vec![],
            values: vec![],
            timeout: 60,
            dry_run: true,
        };
        let err = resolve_project(&o).unwrap_err().to_string();
        assert!(err.contains("several charts"), "{err}");
    }
}
