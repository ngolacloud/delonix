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

use delonix_model::{Error, Result};

use super::environment::{Environment, KubeconfigFile};
use super::manifest::{self, ManifestDoc};

/// How long `helm --wait` is given before it gives up, in seconds. Generous on
/// purpose: the first install pulls a PostgreSQL image, starts a StatefulSet,
/// runs the migration Job and only then can the pods pass readiness.
const DEFAULT_TIMEOUT_SECS: u64 = 600;

#[derive(clap::Subcommand, Debug)]
pub enum AppCmd {
    /// Deploy the project and publish it: on this node, or into a Kubernetes cluster.
    ///
    /// With no `-e`, applies the project's `stack.yaml` on this node and opens
    /// a tunnel to the port its service publishes. With `-e <environment>`
    /// from `cluster.yaml` (or `--cluster`), builds the production image into
    /// a cluster whose control-plane answers, installs the project's chart and
    /// holds a tunnel open on the public URL it prints. `--no-tunnel` deploys
    /// without publishing.
    Deploy {
        /// Application name. Omit to read it from the project: its `stack.yaml`, or `deploy/helm/` for a cluster.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        // The removed spelling, `app deploy <name>`: parsed, out of the help,
        // only to be refused with the `--name` one (as `cluster start` since #1264).
        #[arg(value_name = "NAME", hide = true)]
        positional: Option<String>,
        /// Project directory. Default: the directory `--name` is registered at
        /// (`app new`), else the current one.
        #[arg(short = 'd', long)]
        dir: Option<PathBuf>,
        /// A cluster to deploy into, instead of this node.
        #[arg(long)]
        cluster: Option<String>,
        /// Environment to deploy into: a `kind: Environment` document, by name.
        ///
        /// Its `target` says where: `compose` (this node), `cluster` (the
        /// default — with the cluster or kubeconfig, the namespace and the
        /// Helm values, so `-e staging` and `-e production` differ by the
        /// manifest rather than by eight remembered flags) or `vm`.
        #[arg(short = 'e', long = "env", value_name = "NAME")]
        env: Option<String>,
        /// Manifest the `-e` environment is read from (default: the project's
        /// `cluster.yaml`, else its `delonix-manifest.yaml`).
        #[arg(long = "env-file", value_name = "FILE")]
        env_file: Option<PathBuf>,
        /// Kubeconfig to use instead of the `-e` environment's own. Needs `-e`.
        ///
        /// The imperative half of the rule `kind: Environment` enforces: a
        /// manifest never names a path on the node (the path means something
        /// else on every machine, and the file is a credential), but a flag
        /// typed on the machine you are on is not committed anywhere.
        #[arg(long, value_name = "FILE")]
        kubeconfig: Option<PathBuf>,
        /// Kubernetes namespace (created when it does not exist). Default: the
        /// `-e` environment's, or `default`.
        #[arg(short = 'n', long)]
        namespace: Option<String>,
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
        /// With an Environment that says `target: cluster` alone: fail instead of creating a cluster when none is healthy.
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
    /// Generate a project from a template and register it on this node.
    ///
    /// Writes what `-t` generates — `compose.yaml`, its `stack.yaml`, the
    /// Dockerfiles — into `--dir` (default `./<name>`), and records the
    /// application under its name so `app deploy --name`, `app ls` and
    /// `app get` find it from anywhere. `delonix init -t` does the same in the
    /// current directory.
    New {
        /// The template (`delonix stack init --template list` lists them).
        #[arg(short = 't', long = "template", value_name = "TEMPLATE")]
        template: String,
        /// The application's name: lowercase letters, digits and inner hyphens.
        #[arg(long, value_name = "NAME")]
        name: String,
        /// Where to write the project. Default: `./<name>`.
        #[arg(short = 'd', long, value_name = "DIR")]
        dir: Option<PathBuf>,
        /// Overwrite files the template writes that already exist.
        #[arg(long)]
        force: bool,
        /// The framework version the template pins (`-v`).
        #[arg(short = 'v', long = "template-version", value_name = "VERSION")]
        template_version: Option<String>,
        /// Bring the services up right after (`compose up`).
        #[arg(long)]
        up: bool,
        #[command(flatten)]
        edge: super::scaffold::EdgeArgs,
    },
    /// The applications registered on this node.
    #[command(visible_alias = "list")]
    Ls,
    /// One registered application: its directory, template and stack.
    Get {
        #[arg(long, value_name = "NAME")]
        name: String,
    },
    /// Forget an application. The directory is never touched.
    #[command(visible_alias = "remove")]
    Rm {
        #[arg(long, value_name = "NAME")]
        name: String,
    },
}

pub fn run(action: AppCmd) -> Result<()> {
    match action {
        AppCmd::New {
            template,
            name,
            dir,
            force,
            template_version,
            up,
            edge,
        } => super::apps::new(template, name, dir, force, template_version, up, edge),
        AppCmd::Ls => super::apps::ls(),
        AppCmd::Get { name } => super::apps::get(&name),
        AppCmd::Rm { name } => super::apps::rm(&name),
        AppCmd::Deploy {
            name,
            positional,
            dir,
            cluster,
            env,
            env_file,
            kubeconfig,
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
        } => {
            if let Some(p) = positional {
                return Err(refuse_positional_name(&p));
            }
            let dir = match (dir, &name) {
                (Some(d), _) => d,
                // ADR-0127 D4: a registered application is deployed from its
                // own directory, wherever the command is run.
                (None, Some(n)) => match super::apps::load(&super::util::state_root(), n)? {
                    Some(rec) => {
                        super::output::info(&super::po::tf(
                            "application '{name}' is registered at {dir} — deploying it from there",
                            &[("name", n), ("dir", &rec.dir.display().to_string())],
                        ));
                        rec.dir
                    }
                    None => PathBuf::from("."),
                },
                (None, None) => PathBuf::from("."),
            };
            deploy(DeployOpts {
                name,
                dir,
                cluster,
                env,
                env_file,
                kubeconfig,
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
            })
        }
    }
}

/// `app deploy <name>`: the spelling `--name` replaced, refused with the one
/// to type instead.
fn refuse_positional_name(name: &str) -> Error {
    Error::Invalid(super::po::tf(
        "`delonix app deploy {name}` is no longer accepted — the application is named with \
         `--name`: `delonix app deploy --name {name}`",
        &[("name", name)],
    ))
}

struct DeployOpts {
    name: Option<String>,
    dir: PathBuf,
    cluster: Option<String>,
    env: Option<String>,
    env_file: Option<PathBuf>,
    kubeconfig: Option<PathBuf>,
    namespace: Option<String>,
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
    delonix_node::own_exe().unwrap_or_else(|_| PathBuf::from("delonix"))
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
/// `wanted` is the cluster the caller already knows it must be — `--cluster`,
/// or the `cluster:` of the `-e` environment. Passed in rather than read off
/// `o.cluster` so that an environment naming a cluster gets the SAME health
/// check a `--cluster` does: an Environment that points at a dead local
/// cluster has to fail here, with `cluster health` naming the reason, and not
/// inside `helm` several minutes later.
fn pick_cluster(
    o: &DeployOpts,
    exe: &Path,
    project_name: &str,
    wanted: Option<&String>,
) -> Result<String> {
    if let Some(name) = wanted {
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
fn build_and_load(
    o: &DeployOpts,
    p: &Project,
    exe: &Path,
    cluster: &str,
    registry: Option<&str>,
) -> Result<String> {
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
    // A cluster somewhere else cannot be loaded into — `cluster load` writes
    // into node containers this engine owns. It can only PULL, so the image is
    // tagged into the environment's repository and pushed there instead. The
    // chart's `image.pullPolicy` stays `IfNotPresent`, which pulls when the
    // image is absent: `Always` is for a mutable tag, and this one is not.
    if let Some(registry) = registry {
        let remote = format!("{}/{}", registry.trim_end_matches('/'), image);
        step(
            &format!("tagging {image} as {remote}"),
            exe,
            &["tag", &image, &remote],
            None,
            o.dry_run,
        )?;
        step(
            &format!("pushing {remote}"),
            exe,
            &["push", &remote],
            None,
            o.dry_run,
        )?;
        return Ok(remote);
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

/// Which namespace the chart is installed into: `-n` first, then the `-e`
/// environment's, then `default`.
///
/// A function of its own because the precedence is the whole point and it is
/// the kind of three-way default that reads as obviously right in either
/// order. `-n` wins because it is typed now, against a document that was
/// written once — the same rule `--values` and `--set` follow below.
fn namespace_for(o: &DeployOpts, env: Option<&Environment>) -> String {
    o.namespace
        .clone()
        .or_else(|| env.map(|e| e.namespace.clone()))
        .unwrap_or_else(|| super::environment::DEFAULT_NAMESPACE.to_string())
}

/// The `-e` environment, with every way of contradicting it refused.
///
/// `--kubeconfig` and `--env-file` are refused WITHOUT `-e` rather than
/// ignored: both read as "deploy somewhere else", and a flag that silently
/// changes nothing is how a deploy lands in the wrong cluster.
fn resolve_environment(o: &DeployOpts, p: &Project) -> Result<Option<Environment>> {
    let Some(name) = &o.env else {
        if o.kubeconfig.is_some() {
            return Err(Error::Invalid(
                "app deploy: --kubeconfig overrides the kubeconfig of an ENVIRONMENT, and none \
                 was named. Add `-e <name>`, or pick the cluster with --cluster and let the \
                 engine use the kubeconfig it wrote for it"
                    .to_string(),
            ));
        }
        if o.env_file.is_some() {
            return Err(Error::Invalid(
                "app deploy: --env-file says WHERE to read an environment from, and none was \
                 named. Add `-e <name>`"
                    .to_string(),
            ));
        }
        return Ok(None);
    };
    if let Some(c) = &o.cluster {
        return Err(Error::Invalid(format!(
            "app deploy: -e {name} and --cluster {c} both say where to deploy. The \
             environment carries its own target — drop --cluster, or drop -e and deploy \
             into '{c}' directly"
        )));
    }
    // The project's own manifest, not the current directory's: `app deploy -d
    // <dir>` already reads the chart and the Dockerfile from there, and an
    // environment that lives beside them is the one the project declares.
    let path = match &o.env_file {
        Some(f) => f.clone(),
        None => default_env_file(&p.dir, name)?,
    };
    Ok(Some(super::environment::from_manifest(&path, name)?))
}

/// The files `-e` reads its environment from when `--env-file` is not given,
/// in order; the first one that exists is the one read.
///
/// `delonix-manifest.yaml` was the only name until the templates stopped
/// shipping it (#1116): from then on a generated project had no file for `-e`
/// to find, and the error named a file the project was never meant to carry.
/// `cluster.yaml` is where a project declares its clusters and the
/// environments that point at them; the old name is still read, second.
const ENV_FILES: [&str; 2] = ["cluster.yaml", "delonix-manifest.yaml"];

/// The default `--env-file`, or a refusal that names every file looked for.
fn default_env_file(dir: &Path, env: &str) -> Result<PathBuf> {
    ENV_FILES
        .iter()
        .map(|f| dir.join(f))
        .find(|p| p.is_file())
        .ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "`-e {env}` reads its environment from the project's `cluster.yaml` (or \
                 `delonix-manifest.yaml`), and {dir} has neither — declare the `kind: \
                 Environment` in `cluster.yaml`, or name the file with `--env-file`",
                &[("env", env), ("dir", &dir.display().to_string())],
            ))
        })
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

/// Whether `delonix get gateway` already lists a gateway called `name` (the
/// first column, matched whole: `web-deploy2` is not `web-deploy`).
pub(crate) fn gateway_listed(table: &str, name: &str) -> bool {
    table
        .lines()
        .skip(1)
        .any(|l| l.split_whitespace().next() == Some(name))
}

/// The tunnel a deploy opened, removed again if the deploy fails before the
/// chart is installed.
///
/// The tunnel goes up FIRST (its host is in the chart's values), so a failure
/// after it — no public URL, `helm` missing, the install failing — used to
/// return with the tunnel still published, pointing at a Service that was
/// never installed. Ctrl-C already cleaned up; an error did not. Only a tunnel
/// this run CREATED is armed: one listed before it belongs to an earlier
/// deploy that worked, and a failed redeploy must not take its URL down.
struct TunnelGuard {
    exe: PathBuf,
    name: Option<String>,
}

impl TunnelGuard {
    /// The chart is installed: from here the tunnel is the published URL.
    fn keep(&mut self) {
        self.name = None;
    }
}

impl Drop for TunnelGuard {
    fn drop(&mut self) {
        let Some(name) = self.name.take() else {
            return;
        };
        let removed = Command::new(&self.exe)
            .args(["delete", "gateway", &name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if removed {
            eprintln!("app deploy failed: removed the tunnel '{name}' it had opened");
        } else {
            eprintln!(
                "app deploy failed and could not remove the tunnel '{name}' it had opened: \
                 `delonix delete gateway {name}`"
            );
        }
    }
}

/// Is there a StorageClass that a PVC with no `storageClassName` will bind to?
///
/// This is not a nicety. `delonix cluster create` now installs the node
/// image's `local-path-provisioner` and marks it default, as real `kind` does
/// (`kindmode::install_default_storage`), but a cluster made before that, one
/// from a node image that ships no storage manifest, or any cluster someone
/// else made can still have NO default class. Measured, on such a cluster:
/// the chart's PostgreSQL StatefulSet sat `Pending` forever on "pod has unbound immediate PersistentVolumeClaims", the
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

/// Where this deploy goes (ADR-0127 D5).
#[derive(Debug, PartialEq, Eq)]
enum DeployTarget {
    /// This node: the project's Stack, and a tunnel to it.
    Local,
    /// A Kubernetes cluster: the chart.
    Cluster,
    /// A VM from `vm.yaml`, named by the Environment that asked for it.
    Vm(String),
}

/// `-e` decides when it is given (its Environment's `target`). Without it, a
/// `--cluster` names a cluster; otherwise the deploy is local — the default
/// since ADR-0127, which used to create a cluster when none was healthy.
fn deploy_target(o: &DeployOpts) -> Result<DeployTarget> {
    use super::environment::Target;
    let Some(env) = &o.env else {
        return Ok(if o.cluster.is_some() {
            DeployTarget::Cluster
        } else {
            DeployTarget::Local
        });
    };
    let path = match &o.env_file {
        Some(f) => f.clone(),
        None => default_env_file(&o.dir, env)?,
    };
    Ok(match super::environment::target_in(&path, env)? {
        Target::Compose => DeployTarget::Local,
        Target::Cluster => DeployTarget::Cluster,
        Target::Vm => DeployTarget::Vm(env.clone()),
    })
}

/// The flags only a cluster deploy reads, as the user would have typed them.
fn cluster_only_flags(o: &DeployOpts) -> Vec<&'static str> {
    let mut out = Vec::new();
    for (given, flag) in [
        (o.namespace.is_some(), "--namespace"),
        (o.kubeconfig.is_some(), "--kubeconfig"),
        (o.tag != "prod", "--tag"),
        (o.engine != "delonix", "--engine"),
        (o.no_create_cluster, "--no-create-cluster"),
        (!o.set.is_empty(), "--set"),
        (!o.values.is_empty(), "--values"),
        (o.timeout != DEFAULT_TIMEOUT_SECS, "--timeout"),
        (o.env.is_none() && o.env_file.is_some(), "--env-file"),
    ] {
        if given {
            out.push(flag);
        }
    }
    out
}

/// The host port the project's own service publishes: the one a tunnel can
/// reach. The Pod named after the application first (a template's
/// `container_name: __NAME__`), else the first Pod that publishes one.
fn published_port(docs: &[ManifestDoc], name: &str) -> Option<u16> {
    let port_of = |d: &ManifestDoc| -> Option<u16> {
        d.spec["containers"]
            .as_sequence()?
            .iter()
            .flat_map(|c| c["ports"].as_sequence().into_iter().flatten())
            .find_map(|p| p["hostPort"].as_u64())
            .and_then(|p| u16::try_from(p).ok())
    };
    let pods: Vec<&ManifestDoc> = docs
        .iter()
        .filter(|d| d.kind == super::kinds::POD)
        .collect();
    pods.iter()
        .find(|d| d.metadata.name == name)
        .and_then(|d| port_of(d))
        .or_else(|| pods.iter().find_map(|d| port_of(d)))
}

/// The local deploy: `stack apply` of the project's `stack.yaml`, then a
/// tunnel to the port its service publishes. The Stack itself never publishes
/// (owner decision of 2026-12-13): a `stack apply` runs the application, and
/// only a deploy puts it on the internet.
fn deploy_local(o: &DeployOpts) -> Result<()> {
    let flags = cluster_only_flags(o);
    if !flags.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "app deploy: only a cluster deploy reads {flags}, and this one is local (no `-e`, or an Environment with `target: compose`) — deploy into a cluster with `-e <environment>` from cluster.yaml, or `--cluster <name>`",
            &[("flags", &flags.join(", "))],
        )));
    }
    let dir = o
        .dir
        .canonicalize()
        .map_err(|e| Error::Invalid(format!("app deploy: {}: {e}", o.dir.display())))?;
    let stack = dir.join("stack.yaml");
    if !stack.is_file() {
        return Err(Error::Invalid(super::po::tf(
            "app deploy: {dir} has no stack.yaml — the local deploy applies the project's Stack (ADR-0127). `delonix app new` writes one; to deploy into a cluster instead, `-e <environment>` or `--cluster <name>`",
            &[("dir", &dir.display().to_string())],
        )));
    }
    let docs = manifest::load(&stack)?;
    let name = super::stack::stack_name(&stack, o.name.as_deref());
    let exe = own_exe();
    println!("app '{name}' — {}", dir.display());
    println!("{}", super::po::t("  target: this node (stack.yaml)"));
    let stack_s = stack.to_string_lossy().into_owned();
    step(
        super::po::t("applying the stack"),
        &exe,
        &["stack", "apply", "-f", &stack_s],
        Some(&dir),
        o.dry_run,
    )?;
    if o.no_tunnel {
        println!("{}", super::po::t("not published (--no-tunnel)."));
        return Ok(());
    }
    let Some(port) = published_port(&docs, &name) else {
        println!(
            "{}",
            super::po::tf(
                "not published: no service of '{name}' publishes a host port for a tunnel to reach",
                &[("name", &name)],
            )
        );
        return Ok(());
    };
    open_tunnel(o, &exe, &name, port)
}

/// The tunnel of a deploy on this node — the local target and the VM one — to
/// `localhost:<port>`, and the public URL it came up with.
fn open_tunnel(o: &DeployOpts, exe: &Path, name: &str, port: u16) -> Result<()> {
    let tunnel_name = format!("{name}-deploy");
    let port_s = port.to_string();
    step(
        &format!("opening a {} tunnel to :{port}", o.provider),
        exe,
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
    if o.dry_run {
        return Ok(());
    }
    let (_, table) = capture(exe, &["get", "gateway"])?;
    let Some(url) = gateway_url(&table, &tunnel_name) else {
        return Err(Error::Invalid(format!(
            "app deploy: the tunnel '{tunnel_name}' came up with no public URL — `delonix get \
             gateway` shows its state. Deploy without publishing with --no-tunnel"
        )));
    };
    println!("published: {url}");
    println!("  delonix delete gateway {tunnel_name}   # stop publishing");
    Ok(())
}

/// The image a `target: vm` deploy boots: the project's `vm.yaml`, the tag of
/// the image it declares, and the paths that image copies in from the project.
#[derive(Debug)]
struct VmImageSpec {
    file: PathBuf,
    tag: String,
    sources: Vec<PathBuf>,
}

/// Reads the project's `vm.yaml` (ADR-0130 D4, step 1).
///
/// One image is the image. Several are narrowed to the one keyed by the
/// application's name, and refused by name otherwise: guessing which of two
/// images is "the application" is how a deploy boots the wrong one.
fn vm_image_of(dir: &Path, name: &str) -> Result<VmImageSpec> {
    let file = dir.join("vm.yaml");
    if !file.is_file() {
        return Err(Error::Invalid(super::po::tf(
            "app deploy: {dir} has no vm.yaml — the `target: vm` deploy boots the image the project's vm.yaml builds (ADR-0130 D4); the service templates (nginx, haproxy, httpd, odoo, wordpress) ship none",
            &[("dir", &dir.display().to_string())],
        )));
    }
    let spec = super::vmspec::parse(&std::fs::read_to_string(&file)?, None)?;
    let (key, img) = match spec.images.len() {
        1 => spec.images.iter().next().expect("one image"),
        _ => spec.images.get_key_value(name).ok_or_else(|| {
            let known: Vec<&str> = spec.images.keys().map(String::as_str).collect();
            Error::Invalid(super::po::tf(
                "app deploy: vm.yaml declares several images ({known}) and none is named '{name}' — the `target: vm` deploy boots the application's own image",
                &[("known", &known.join(", ")), ("name", name)],
            ))
        })?,
    };
    let tag = img.tag.clone().ok_or_else(|| {
        Error::Invalid(super::po::tf(
            "app deploy: image '{name}' of vm.yaml has no `tag:` — the VM is created from the image by its tag",
            &[("name", key)],
        ))
    })?;
    let sources = img
        .files
        .iter()
        .map(|f| f.src.as_str())
        .chain(img.cloud_init.as_deref())
        .map(|s| dir.join(s))
        .collect();
    Ok(VmImageSpec { file, tag, sources })
}

/// The port the application LISTENS on: the `containerPort` of its own Pod, the
/// same port the native service binds inside the VM (ADR-0130 D4, step 2). The
/// Pod named after the application first, else the first Pod that declares one.
fn container_port(docs: &[ManifestDoc], name: &str) -> Option<u16> {
    let port_of = |d: &ManifestDoc| -> Option<u16> {
        d.spec["containers"]
            .as_sequence()?
            .iter()
            .flat_map(|c| c["ports"].as_sequence().into_iter().flatten())
            .find_map(|p| p["containerPort"].as_u64())
            .and_then(|p| u16::try_from(p).ok())
    };
    let pods: Vec<&ManifestDoc> = docs
        .iter()
        .filter(|d| d.kind == super::kinds::POD)
        .collect();
    pods.iter()
        .find(|d| d.metadata.name == name)
        .and_then(|d| port_of(d))
        .or_else(|| pods.iter().find_map(|d| port_of(d)))
}

/// Whether a VM's canonical published ports (`addr:hostPort:guestPort/proto`)
/// carry `port` on the host to `port` in the guest, over TCP — whatever the
/// bind address, since `0.0.0.0` reaches `localhost` too.
fn publishes(ports: &[String], port: u16) -> bool {
    ports.iter().any(|spec| {
        let (map, proto) = spec.split_once('/').unwrap_or((spec, "tcp"));
        let mut parts = map.rsplitn(3, ':');
        let guest = parts.next().and_then(|p| p.parse::<u16>().ok());
        let host = parts.next().and_then(|p| p.parse::<u16>().ok());
        proto == "tcp" && guest == Some(port) && host == Some(port)
    })
}

/// What this node already holds of the VM `<name>`: read once, then planned on.
#[derive(Debug)]
struct VmFacts {
    live: bool,
    disk: String,
    /// What the running boot publishes.
    boot_ports: Vec<String>,
    /// What the next boot publishes, a pending change included.
    next_ports: Vec<String>,
}

/// The steps of a `target: vm` deploy, as `delonix` argument lists (ADR-0130
/// D4): build the image unless it is built, then create the VM — or start it,
/// or leave a running one be. Pure, so every branch is a test.
///
/// A VM that exists and does not publish the port, or boots another disk, is
/// refused by name rather than replaced: it is the operator's, and a deploy
/// that destroys a disk to make its plan fit is the failure ADR-0120 exists for.
fn vm_steps(
    name: &str,
    img: &VmImageSpec,
    image_disk: Option<&str>,
    port: Option<u16>,
    vm: Option<&VmFacts>,
) -> Result<Vec<(String, Vec<String>)>> {
    let mut steps = Vec::new();
    if image_disk.is_none() {
        let missing: Vec<String> = img
            .sources
            .iter()
            .filter(|p| !p.exists())
            .map(|p| p.display().to_string())
            .collect();
        if !missing.is_empty() {
            return Err(Error::Invalid(super::po::tf(
                "app deploy: vm.yaml copies {paths} into the image, and nothing has written it yet — the comment at the top of {file} names the step that does (`make dist`, `pnpm vmdist`, …)",
                &[("paths", &missing.join(", ")), ("file", &img.file.display().to_string())],
            )));
        }
        let dir = img.file.parent().unwrap_or(Path::new("."));
        steps.push((
            super::po::tf("building the VM image {tag}", &[("tag", &img.tag)]),
            vec![
                "vm".into(),
                "image".into(),
                "build".into(),
                "-f".into(),
                img.file.display().to_string(),
                "-t".into(),
                img.tag.clone(),
                dir.display().to_string(),
            ],
        ));
    }
    let publish = port.map(|p| format!("127.0.0.1:{p}:{p}"));
    let Some(vm) = vm else {
        let mut args: Vec<String> = vec![
            "vm".into(),
            "create".into(),
            name.into(),
            "--disk".into(),
            img.tag.clone(),
        ];
        if let Some(spec) = &publish {
            args.extend(["--publish".into(), spec.clone()]);
        }
        steps.push((
            super::po::tf("creating the VM {name}", &[("name", name)]),
            args,
        ));
        return Ok(steps);
    };
    if let Some(disk) = image_disk {
        if vm.disk != disk {
            return Err(Error::Invalid(super::po::tf(
                "app deploy: the VM '{name}' exists and boots {disk}, not the image {tag} — `delonix vm destroy {name}` lets the deploy create it from the image",
                &[("name", name), ("disk", &vm.disk), ("tag", &img.tag)],
            )));
        }
    }
    if let (Some(p), Some(spec)) = (port, &publish) {
        let now = if vm.live {
            &vm.boot_ports
        } else {
            &vm.next_ports
        };
        if !publishes(now, p) {
            let pending = vm.live && publishes(&vm.next_ports, p);
            let port_s = p.to_string();
            return Err(Error::Invalid(if pending {
                super::po::tf(
                    "app deploy: the VM '{name}' publishes port {port} from its next boot, and it is running without it — `delonix vm restart {name}`",
                    &[("name", name), ("port", &port_s)],
                )
            } else {
                super::po::tf(
                    "app deploy: the VM '{name}' exists and does not publish port {port}, the one the application listens on — `delonix vm update {name} --publish-add {spec}` records it for the VM's next boot",
                    &[("name", name), ("port", &port_s), ("spec", spec)],
                )
            }));
        }
    }
    if !vm.live {
        steps.push((
            super::po::tf("starting the VM {name}", &[("name", name)]),
            vec!["vm".into(), "start".into(), name.into()],
        ));
    }
    Ok(steps)
}

/// The VM deploy (ADR-0127 D5, ADR-0130 D4): the image the project's `vm.yaml`
/// builds, a VM `<name>` booted from it that publishes the port the application
/// listens on, and the tunnel to that port — the native image, not the engine
/// inside the VM (owner decision of 2026-12-13).
fn deploy_vm(o: &DeployOpts, env: &str) -> Result<()> {
    let flags = cluster_only_flags(o);
    if !flags.is_empty() {
        return Err(Error::Invalid(super::po::tf(
            "app deploy: only a cluster deploy reads {flags}, and Environment '{env}' is `target: vm` — drop them, or deploy into a cluster with an Environment that says `target: cluster`",
            &[("flags", &flags.join(", ")), ("env", env)],
        )));
    }
    let dir = o
        .dir
        .canonicalize()
        .map_err(|e| Error::Invalid(format!("app deploy: {}: {e}", o.dir.display())))?;
    let stack = dir.join("stack.yaml");
    if !stack.is_file() {
        return Err(Error::Invalid(super::po::tf(
            "app deploy: {dir} has no stack.yaml — the `target: vm` deploy reads the port the application listens on from its Pod there (ADR-0130 D4)",
            &[("dir", &dir.display().to_string())],
        )));
    }
    let docs = manifest::load(&stack)?;
    let name = super::stack::stack_name(&stack, o.name.as_deref());
    let img = vm_image_of(&dir, &name)?;
    let port = container_port(&docs, &name);
    let root = super::util::state_root();
    let store = super::vmimage::VmImageStore::open(&root)?;
    let image_disk = store
        .get(&img.tag)
        .is_ok()
        .then(|| super::vm::resolve_image_ref(&store, &img.tag).0);
    let vm = delonix_vm::list(&root)?
        .into_iter()
        .find(|v| v.name == name)
        .map(|v| VmFacts {
            live: v.is_live(),
            boot_ports: v.boot.published_ports.clone(),
            next_ports: v.next_published_ports().to_vec(),
            disk: v.disk,
        });
    let steps = vm_steps(&name, &img, image_disk.as_deref(), port, vm.as_ref())?;
    let exe = own_exe();
    println!("app '{name}' — {}", dir.display());
    println!(
        "{}",
        super::po::tf(
            "  target: the VM '{name}' (Environment '{env}'), from the image {tag} of vm.yaml",
            &[("name", &name), ("env", env), ("tag", &img.tag)],
        )
    );
    if image_disk.is_some() {
        println!(
            "{}",
            super::po::tf(
                "  image {tag} is already built — `delonix vm image rm {tag}` to rebuild it",
                &[("tag", &img.tag)],
            )
        );
    }
    if vm.as_ref().is_some_and(|v| v.live) {
        println!(
            "{}",
            super::po::tf("  the VM {name} is already running", &[("name", &name)])
        );
    }
    for (label, args) in &steps {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        step(label, &exe, &args, Some(&dir), o.dry_run)?;
    }
    if o.no_tunnel {
        println!("{}", super::po::t("not published (--no-tunnel)."));
        return Ok(());
    }
    let Some(port) = port else {
        println!(
            "{}",
            super::po::tf(
                "not published: no Pod of '{name}' declares the port the application listens on",
                &[("name", &name)],
            )
        );
        return Ok(());
    };
    open_tunnel(o, &exe, &name, port)
}

fn deploy(o: DeployOpts) -> Result<()> {
    match deploy_target(&o)? {
        DeployTarget::Cluster => {}
        DeployTarget::Local => return deploy_local(&o),
        DeployTarget::Vm(env) => return deploy_vm(&o, &env),
    }
    let exe = own_exe();
    let p = resolve_project(&o)?;
    println!("app '{}' — {}", p.name, p.dir.display());
    println!("  chart:      {}", p.chart.display());
    println!("  dockerfile: {}", p.dockerfile.display());

    let env = resolve_environment(&o, &p)?;
    // Resolved here, in the header, and NOT the document's own namespace: with
    // `-n` the two differ, and a line reporting the one that lost is how you
    // read a deploy as having gone somewhere it did not.
    let namespace = namespace_for(&o, env.as_ref());
    if let Some(e) = &env {
        println!("  environment: {} (namespace {namespace})", e.name);
    }
    // An environment that names a cluster of this engine's own is picked and
    // health-checked like any other; one that carries a kubeconfig is somewhere
    // else, and there is no engine cluster in play at all — the empty string is
    // what every step that would name one already tests for.
    let env_cluster = env.as_ref().and_then(|e| e.engine_cluster());
    let cluster = match (&env, env_cluster) {
        (Some(e), None) if !e.is_auto() => String::new(),
        _ => pick_cluster(&o, &exe, &p.name, o.cluster.as_ref().or(env_cluster))?,
    };
    // Where the deploy went, for the lines that report it: the cluster when
    // there is one, the environment's name when the cluster is somewhere else.
    let target = if cluster.is_empty() {
        env.as_ref().map(|e| e.name.clone()).unwrap_or_default()
    } else {
        cluster.clone()
    };
    let registry = env.as_ref().and_then(|e| e.registry.as_deref());
    let image = build_and_load(&o, &p, &exe, &cluster, registry)?;

    // The tunnel FIRST, so its host is in the values of the one and only
    // install (see decision 2 in this module's doc-comment).
    let local_port = free_port()?;
    let tunnel_name = format!("{}-deploy", p.name);
    let mut public_url: Option<String> = None;
    // The tunnel carries the Service through a `kubectl port-forward` that THIS
    // node's supervisor holds against a cluster it owns (`net tunnel expose
    // --cluster`). An environment somewhere else has no such handle, and a
    // staging or production cluster has an ingress controller and an address of
    // its own — which is the point of deploying there. So it is skipped, and
    // said out loud: a feature that quietly does nothing is worse than one that
    // explains why it did not run.
    let remote = env.as_ref().is_some_and(|e| !e.is_engine_cluster());
    let mut tunnel_guard = TunnelGuard {
        exe: exe.clone(),
        name: None,
    };
    if !o.no_tunnel && remote {
        println!(
            "not publishing: environment '{target}' is a cluster this engine does not own, and \
             the tunnel's port-forward is held here against one it does. The Ingress is \
             installed — the cluster's own controller is what routes to it."
        );
    }
    if !o.no_tunnel && !remote {
        // The Service is DECLARED here, not forwarded here: the engine's own
        // supervisor owns the `kubectl port-forward` from now on, so the public
        // URL outlives this command instead of dying with the terminal that ran
        // it. The Service does not exist yet — `helm install` is still to come,
        // because its values need the public host this very step produces — and
        // the supervisor retries the forward until it does.
        let svc_target = format!("{namespace}/{}:80", p.name);
        let port_s = local_port.to_string();
        let mut args = vec![
            "net",
            "tunnel",
            "expose",
            &port_s,
            "--service",
            &svc_target,
            "--name",
            &tunnel_name,
            "--provider",
            &o.provider,
        ];
        if !cluster.is_empty() {
            args.push("--cluster");
            args.push(&cluster);
        }
        if !o.dry_run {
            let (_, before) = capture(&exe, &["get", "gateway"])?;
            if !gateway_listed(&before, &tunnel_name) {
                tunnel_guard.name = Some(tunnel_name.clone());
            }
        }
        step(
            &format!(
                "opening a {} tunnel to {}/{} on :{local_port}",
                o.provider, namespace, p.name
            ),
            &exe,
            &args,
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
    // With a registry the repository is the one the cluster PULLS from, not the
    // bare name the local image store knows: the chart's `image.repository`
    // has to carry the prefix or every pod is `ErrImagePull`.
    let repo_set = match registry {
        Some(r) => format!("image.repository={}/{}", r.trim_end_matches('/'), p.name),
        None => format!("image.repository={}", p.name),
    };
    let tag_set = format!("image.tag={}", o.tag);
    let mut args: Vec<String> = vec![
        "upgrade".into(),
        "--install".into(),
        p.name.clone(),
        chart_s,
        "--namespace".into(),
        namespace.clone(),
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
    //
    // The guard is held until the end of the function on purpose: when the
    // kubeconfig came out of the secret vault it is a 0600 temp file that
    // `KubeconfigFile` unlinks on drop, and a deploy that fails is exactly when
    // nobody goes back to delete a production credential from `/tmp`.
    let kube = match (&o.kubeconfig, &env) {
        (Some(path), _) => KubeconfigFile::borrowed(path.clone()),
        // A dry run must not need the secret to exist — it runs nothing, and
        // refusing to PRINT a plan because a credential is missing is the one
        // thing --dry-run is for.
        (None, Some(e)) if o.dry_run && !e.is_engine_cluster() => {
            KubeconfigFile::borrowed(PathBuf::from("<the environment's kubeconfig>"))
        }
        (None, Some(e)) if e.is_auto() => {
            KubeconfigFile::borrowed(super::kindmode::kubeconfig_path(&cluster))
        }
        (None, Some(e)) => super::environment::materialize(e)?,
        (None, None) => KubeconfigFile::borrowed(super::kindmode::kubeconfig_path(&cluster)),
    };
    let kubeconfig = kube.path().to_path_buf();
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
    // The environment's values and `--set`s come FIRST, so that a `--values`
    // or `--set` typed on the command line overrides what the document says —
    // the same precedence `-n` has over the environment's namespace.
    for f in env.as_ref().map(|e| e.values.as_slice()).unwrap_or(&[]) {
        args.push("--values".into());
        args.push(f.to_string_lossy().into_owned());
    }
    for s in env.as_ref().map(|e| e.set.as_slice()).unwrap_or(&[]) {
        args.push("--set".into());
        args.push(s.clone());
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
        println!("==> installing the chart into '{target}' (namespace {namespace})");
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
                p.name, namespace, p.name
            )));
        }
    }
    tunnel_guard.keep();

    if o.dry_run {
        // Only when there IS a forward to run: with --no-tunnel, or against a
        // cluster this engine does not own, the plan was printing a command
        // the real run would never issue — the one thing a dry run must not do.
        if !o.no_tunnel && !remote {
            println!(
                "  would run: kubectl port-forward svc/{} {local_port}:80",
                p.name
            );
        }
        println!("dry run: nothing was built, created or installed.");
        return Ok(());
    }

    // --- the public URL, and the port-forward that carries it --------------
    println!();
    println!("deployed: {image} → {target}/{namespace}");
    if ephemeral_db {
        println!(
            "warning: cluster '{target}' has no default StorageClass, so this was installed \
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
                "  the tunnel reaches the Service through a port-forward on :{local_port} that \
                 the engine's own supervisor owns — it survives this terminal, and comes back \
                 if the pod is replaced; the Ingress is installed for a cluster that has a \
                 controller and an address of its own"
            );
        }
        // The remote case already printed its own reason, above the install.
        _ if remote => {}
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
        ns = namespace,
        name = p.name,
    );
    println!();

    if o.no_tunnel || remote {
        return Ok(());
    }
    // Nothing to hold open any more. The tunnel's own supervisor owns BOTH the
    // provider agent and the `kubectl port-forward` that carries the Service to
    // it (see `cmd::tunnel`), so this command is done: the public URL outlives
    // the terminal, which is what it did not do while this function blocked on
    // a `kubectl` of its own. The line below is the whole difference the change
    // makes to a developer's day.
    println!(
        "the URL stays up without this terminal. `delonix delete gateway {tunnel_name}` \
         stops publishing."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_listed_matches_the_whole_name_in_the_first_column() {
        let table = "NAME  PROVIDER  LOCAL PORT  PUBLIC URL  STATUS\n\
                     web-deploy2  cloudflared  4100  https://b.example  up\n";
        assert!(!gateway_listed(table, "web-deploy"));
        let table = format!("{table}web-deploy  cloudflared  4000  https://a.example  up\n");
        assert!(gateway_listed(&table, "web-deploy"));
        // The header is never a gateway.
        assert!(!gateway_listed("NAME PROVIDER\n", "NAME"));
    }

    /// A stand-in `delonix` that records its arguments, to see what the guard runs.
    fn recording_exe(dir: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let log = dir.join("calls");
        let exe = dir.join("delonix");
        std::fs::write(
            &exe,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        (exe, log)
    }

    #[test]
    fn a_failed_deploy_removes_the_tunnel_it_opened() {
        let dir = tempfile::tempdir().unwrap();
        let (exe, log) = recording_exe(dir.path());
        drop(TunnelGuard {
            exe,
            name: Some("web-deploy".into()),
        });
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "delete gateway web-deploy\n"
        );
    }

    #[test]
    fn an_installed_or_pre_existing_tunnel_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (exe, log) = recording_exe(dir.path());
        let mut kept = TunnelGuard {
            exe: exe.clone(),
            name: Some("web-deploy".into()),
        };
        kept.keep();
        drop(kept);
        // Never armed: the tunnel was listed before this run.
        drop(TunnelGuard { exe, name: None });
        assert!(!log.exists());
    }

    /// `DeployOpts` with nothing asked for: every test below changes exactly
    /// the fields it is about.
    fn opts() -> DeployOpts {
        DeployOpts {
            name: None,
            dir: PathBuf::from("."),
            cluster: None,
            env: None,
            env_file: None,
            kubeconfig: None,
            namespace: None,
            tag: "prod".into(),
            engine: "delonix".into(),
            no_tunnel: true,
            provider: "pinggy".into(),
            no_create_cluster: true,
            set: vec![],
            values: vec![],
            timeout: 60,
            dry_run: true,
        }
    }

    fn project(dir: &Path) -> Project {
        Project {
            name: "shop".into(),
            dir: dir.to_path_buf(),
            chart: dir.join("deploy/helm/shop"),
            dockerfile: dir.join("Dockerfile.prod"),
        }
    }

    #[test]
    fn the_namespace_of_the_environment_is_used_and_minus_n_still_wins() {
        let env = Environment {
            name: "production".into(),
            kubeconfig: super::super::environment::Kubeconfig::EngineCluster("prod".into()),
            namespace: "web".into(),
            registry: None,
            values: vec![],
            set: vec![],
        };
        let o = opts();
        assert_eq!(namespace_for(&o, Some(&env)), "web");
        assert_eq!(namespace_for(&o, None), "default");
        let typed = DeployOpts {
            namespace: Some("hotfix".into()),
            ..opts()
        };
        // Typed now beats written once.
        assert_eq!(namespace_for(&typed, Some(&env)), "hotfix");
    }

    #[test]
    fn kubeconfig_and_env_file_are_refused_without_an_environment_to_override() {
        let dir = tempfile::tempdir().unwrap();
        let p = project(dir.path());
        let with_kube = DeployOpts {
            kubeconfig: Some(PathBuf::from("/home/me/.kube/prod")),
            ..opts()
        };
        match resolve_environment(&with_kube, &p) {
            Err(e) => {
                let m = e.to_string();
                // Names the flag AND the two ways forward, because a flag that
                // silently changes nothing is how a deploy lands elsewhere.
                assert!(m.contains("--kubeconfig"), "{m}");
                assert!(m.contains("-e <name>"), "{m}");
                assert!(m.contains("--cluster"), "{m}");
            }
            Ok(_) => panic!("--kubeconfig without -e was accepted"),
        }
        let with_file = DeployOpts {
            env_file: Some(PathBuf::from("envs.yaml")),
            ..opts()
        };
        match resolve_environment(&with_file, &p) {
            Err(e) => assert!(e.to_string().contains("--env-file"), "{e}"),
            Ok(_) => panic!("--env-file without -e was accepted"),
        }
        // Neither flag: no environment, and no error.
        assert!(resolve_environment(&opts(), &p).unwrap().is_none());
    }

    #[test]
    fn an_environment_and_a_cluster_flag_both_naming_the_target_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = project(dir.path());
        let o = DeployOpts {
            env: Some("production".into()),
            cluster: Some("dv01".into()),
            ..opts()
        };
        match resolve_environment(&o, &p) {
            Err(e) => {
                let m = e.to_string();
                assert!(m.contains("production") && m.contains("dv01"), "{m}");
            }
            Ok(_) => panic!("-e and --cluster together were accepted"),
        }
    }

    #[test]
    fn the_environment_is_read_from_the_projects_own_manifest_by_default() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("delonix-manifest.yaml"),
            "apiVersion: cluster.delonix.io/v1beta1\n\
             kind: Environment\n\
             metadata:\n  name: staging\n\
             spec:\n  cluster: dv01\n  namespace: stg\n",
        )
        .unwrap();
        let p = project(dir.path());
        let o = DeployOpts {
            env: Some("staging".into()),
            ..opts()
        };
        let env = resolve_environment(&o, &p).unwrap().unwrap();
        assert_eq!(env.namespace, "stg");
        assert_eq!(env.engine_cluster().map(String::as_str), Some("dv01"));
    }

    #[test]
    fn cluster_yaml_is_read_before_the_old_manifest_name() {
        let dir = tempfile::tempdir().unwrap();
        let env = |ns: &str| {
            format!(
                "apiVersion: cluster.delonix.io/v1beta1\n\
                 kind: Environment\n\
                 metadata:\n  name: staging\n\
                 spec:\n  cluster: dv01\n  namespace: {ns}\n"
            )
        };
        std::fs::write(dir.path().join("delonix-manifest.yaml"), env("old")).unwrap();
        std::fs::write(dir.path().join("cluster.yaml"), env("new")).unwrap();
        let p = project(dir.path());
        let o = DeployOpts {
            env: Some("staging".into()),
            ..opts()
        };
        let got = resolve_environment(&o, &p).unwrap().unwrap();
        assert_eq!(got.namespace, "new");
    }

    #[test]
    fn an_environment_with_no_file_to_read_names_both_files_and_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let p = project(dir.path());
        let o = DeployOpts {
            env: Some("staging".into()),
            ..opts()
        };
        let m = resolve_environment(&o, &p).unwrap_err().to_string();
        for want in [
            "-e staging",
            "cluster.yaml",
            "delonix-manifest.yaml",
            "--env-file",
        ] {
            assert!(m.contains(want), "{want}: {m}");
        }
    }

    /// The parser, not a hand-built `AppCmd`: what is proved is what a user
    /// typing the old spelling gets.
    #[derive(clap::Parser)]
    struct Cli {
        #[command(subcommand)]
        cmd: AppCmd,
    }

    #[test]
    fn the_positional_name_is_refused_with_the_flag_to_type() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["app", "deploy", "shop"]).unwrap();
        let m = run(cli.cmd).unwrap_err().to_string();
        assert!(m.contains("`delonix app deploy --name shop`"), "{m}");
    }

    #[test]
    fn the_name_flag_is_parsed_and_the_positional_is_out_of_the_help() {
        use clap::{CommandFactory, Parser};
        let cli = Cli::try_parse_from(["app", "deploy", "--name", "shop"]).unwrap();
        let AppCmd::Deploy {
            name, positional, ..
        } = cli.cmd
        else {
            panic!("`app deploy` parsed as another verb");
        };
        assert_eq!(name.as_deref(), Some("shop"));
        assert!(positional.is_none());
        let mut cmd = Cli::command();
        let help = cmd
            .find_subcommand_mut("deploy")
            .unwrap()
            .render_help()
            .to_string();
        assert!(help.contains("--name <NAME>"), "{help}");
        assert!(help.contains("Usage: deploy [OPTIONS]\n"), "{help}");
    }

    #[test]
    fn a_registry_makes_the_image_pushed_and_the_reference_the_one_the_cluster_pulls() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Dockerfile.prod"), "FROM scratch\n").unwrap();
        let p = project(dir.path());
        let exe = PathBuf::from("delonix");
        // A dry run: `step` prints and runs nothing, so what is being asserted
        // is the REFERENCE this hands to the chart.
        let image = build_and_load(&opts(), &p, &exe, "dv01", Some("ghcr.io/acme/")).unwrap();
        // The trailing slash of the registry does not double up.
        assert_eq!(image, "ghcr.io/acme/shop:prod");
        // Without one, the local name the image store knows.
        let local = build_and_load(&opts(), &p, &exe, "dv01", None).unwrap();
        assert_eq!(local, "shop:prod");
    }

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

    #[test]
    fn a_project_without_a_chart_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let o = DeployOpts {
            name: None,
            dir: dir.path().to_path_buf(),
            cluster: None,
            env: None,
            env_file: None,
            kubeconfig: None,
            namespace: None,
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
            env: None,
            env_file: None,
            kubeconfig: None,
            namespace: None,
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
            env: None,
            env_file: None,
            kubeconfig: None,
            namespace: None,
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
            env: None,
            env_file: None,
            kubeconfig: None,
            namespace: None,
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

#[cfg(test)]
mod target_tests {
    use super::*;

    fn opts(dir: &Path) -> DeployOpts {
        DeployOpts {
            name: None,
            dir: dir.to_path_buf(),
            cluster: None,
            env: None,
            env_file: None,
            kubeconfig: None,
            namespace: None,
            tag: "prod".into(),
            engine: "delonix".into(),
            no_tunnel: false,
            provider: "pinggy".into(),
            no_create_cluster: false,
            set: Vec::new(),
            values: Vec::new(),
            timeout: DEFAULT_TIMEOUT_SECS,
            dry_run: true,
        }
    }

    const ENVS: &str = "apiVersion: cluster.delonix.io/v1beta1\nkind: Environment\nmetadata: { name: here }\nspec: { target: compose }\n---\napiVersion: cluster.delonix.io/v1beta1\nkind: Environment\nmetadata: { name: lab }\nspec: { cluster: lab }\n---\napiVersion: cluster.delonix.io/v1beta1\nkind: Environment\nmetadata: { name: box }\nspec: { target: vm }\n";

    /// ADR-0127 D5: no `-e` is local, `--cluster` names a cluster, and `-e`
    /// goes where its Environment's `target` says — `cluster` when it says
    /// none, as every Environment written before the field did.
    #[test]
    fn the_target_is_local_unless_a_cluster_is_named() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cluster.yaml"), ENVS).unwrap();
        let mut o = opts(dir.path());
        assert_eq!(deploy_target(&o).unwrap(), DeployTarget::Local);
        o.cluster = Some("lab".into());
        assert_eq!(deploy_target(&o).unwrap(), DeployTarget::Cluster);
        o.cluster = None;
        for (env, want) in [
            ("here", DeployTarget::Local),
            ("lab", DeployTarget::Cluster),
            ("box", DeployTarget::Vm("box".into())),
        ] {
            o.env = Some(env.into());
            assert_eq!(deploy_target(&o).unwrap(), want, "-e {env}");
        }
    }

    #[test]
    fn a_local_deploy_refuses_the_cluster_flags_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = opts(dir.path());
        assert!(cluster_only_flags(&o).is_empty());
        o.namespace = Some("x".into());
        o.set = vec!["a=b".into()];
        o.tag = "v2".into();
        assert_eq!(cluster_only_flags(&o), ["--namespace", "--tag", "--set"]);
        let err = deploy_local(&o).unwrap_err().to_string();
        assert!(
            err.contains("only a cluster deploy reads --namespace, --tag, --set"),
            "{err}"
        );
    }

    /// The port a tunnel reaches: the application's own Pod first, else the
    /// first Pod that publishes one.
    #[test]
    fn the_tunnel_reaches_the_applications_own_port() {
        let pod = |name: &str, port: Option<u64>| ManifestDoc {
            api_version: "core.delonix.io/v1beta1".into(),
            kind: super::super::kinds::POD.into(),
            metadata: manifest::Metadata {
                name: name.into(),
                namespace: None,
                labels: Default::default(),
                annotations: Default::default(),
            },
            spec: serde_yaml::from_str(&match port {
                Some(p) => format!(
                    "containers: [{{ image: x, ports: [{{ containerPort: 80, hostPort: {p} }}] }}]"
                ),
                None => "containers: [{ image: x }]".to_string(),
            })
            .unwrap(),
        };
        let docs = [
            pod("app-redis", Some(6379)),
            pod("app", Some(8080)),
            pod("app-db", None),
        ];
        assert_eq!(published_port(&docs, "app"), Some(8080));
        assert_eq!(published_port(&docs, "other"), Some(6379));
        assert_eq!(published_port(&docs[2..], "app"), None);
    }

    /// ADR-0130 D4, step 1: the image is the one `vm.yaml` declares, by its
    /// tag, with the paths it copies in; and a project with no `vm.yaml` is
    /// refused by name.
    #[test]
    fn the_vm_target_reads_the_image_off_vm_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let err = vm_image_of(dir.path(), "app").unwrap_err().to_string();
        assert!(err.contains("has no vm.yaml"), "{err}");
        std::fs::write(
            dir.path().join("vm.yaml"),
            "images:\n  app:\n    tag: app:latest\n    files: [{ src: dist, dst: /srv/app }]\n    cloud_init: ci/user-data\n",
        )
        .unwrap();
        let img = vm_image_of(dir.path(), "other").unwrap();
        assert_eq!(img.tag, "app:latest");
        assert_eq!(
            img.sources,
            [dir.path().join("dist"), dir.path().join("ci/user-data")]
        );
        std::fs::write(
            dir.path().join("vm.yaml"),
            "images:\n  web:\n    tag: w:1\n  db:\n    tag: d:1\n",
        )
        .unwrap();
        assert_eq!(vm_image_of(dir.path(), "web").unwrap().tag, "w:1");
        let err = vm_image_of(dir.path(), "app").unwrap_err().to_string();
        assert!(err.contains("several images (db, web)"), "{err}");
        std::fs::write(dir.path().join("vm.yaml"), "images:\n  app: {}\n").unwrap();
        let err = vm_image_of(dir.path(), "app").unwrap_err().to_string();
        assert!(err.contains("has no `tag:`"), "{err}");
    }

    /// The VM publishes the port the application LISTENS on — the
    /// `containerPort`, not the host port compose maps it to.
    #[test]
    fn the_vm_publishes_the_port_the_application_listens_on() {
        let pod = |name: &str, ports: &str| ManifestDoc {
            api_version: "core.delonix.io/v1beta1".into(),
            kind: super::super::kinds::POD.into(),
            metadata: manifest::Metadata {
                name: name.into(),
                namespace: None,
                labels: Default::default(),
                annotations: Default::default(),
            },
            spec: serde_yaml::from_str(&format!("containers: [{{ image: x, ports: {ports} }}]"))
                .unwrap(),
        };
        let docs = [
            pod("app-redis", "[{ containerPort: 6379 }]"),
            pod("app", "[{ containerPort: 8000, hostPort: 18000 }]"),
        ];
        assert_eq!(container_port(&docs, "app"), Some(8000));
        assert_eq!(container_port(&docs, "other"), Some(6379));
        assert_eq!(container_port(&docs[..0], "app"), None);
    }

    #[test]
    fn a_published_port_is_matched_on_both_sides_and_tcp() {
        let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(publishes(&p(&["127.0.0.1:8000:8000/tcp"]), 8000));
        assert!(publishes(&p(&["0.0.0.0:8000:8000/tcp"]), 8000));
        assert!(publishes(&p(&["[::1]:8000:8000/tcp"]), 8000));
        assert!(!publishes(&p(&["127.0.0.1:8080:8000/tcp"]), 8000));
        assert!(!publishes(&p(&["127.0.0.1:8000:8000/udp"]), 8000));
        assert!(!publishes(&[], 8000));
    }

    fn image(dir: &Path) -> VmImageSpec {
        VmImageSpec {
            file: dir.join("vm.yaml"),
            tag: "app:latest".into(),
            sources: vec![dir.join("dist")],
        }
    }

    fn line(steps: &[(String, Vec<String>)]) -> Vec<String> {
        steps.iter().map(|(_, a)| a.join(" ")).collect()
    }

    /// ADR-0130 D4 on a node that holds neither: build, then create with the
    /// port published on 127.0.0.1 — and a build whose inputs nothing has
    /// written yet is refused before it runs, naming them.
    #[test]
    fn a_first_vm_deploy_builds_the_image_and_creates_the_vm() {
        let dir = tempfile::tempdir().unwrap();
        let img = image(dir.path());
        let err = vm_steps("app", &img, None, Some(8000), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("copies") && err.contains("dist"), "{err}");
        std::fs::create_dir(dir.path().join("dist")).unwrap();
        let steps = vm_steps("app", &img, None, Some(8000), None).unwrap();
        let d = dir.path().display();
        assert_eq!(
            line(&steps),
            [
                format!("vm image build -f {d}/vm.yaml -t app:latest {d}"),
                "vm create app --disk app:latest --publish 127.0.0.1:8000:8000".to_string(),
            ]
        );
        // Built already: no build, and nothing it copies is looked for.
        std::fs::remove_dir(dir.path().join("dist")).unwrap();
        let steps = vm_steps("app", &img, Some("/s/app.qcow2"), None, None).unwrap();
        assert_eq!(line(&steps), ["vm create app --disk app:latest"]);
    }

    /// A VM that exists is started, or left running — and refused by name,
    /// never replaced, when it does not publish the port or boots another disk.
    #[test]
    fn an_existing_vm_is_started_or_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let img = image(dir.path());
        let disk = Some("/s/app.qcow2");
        let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let vm = |live: bool, boot: &[&str], next: &[&str]| VmFacts {
            live,
            disk: "/s/app.qcow2".into(),
            boot_ports: p(boot),
            next_ports: p(next),
        };
        let ok = ["127.0.0.1:8000:8000/tcp"];
        let stopped = vm(false, &ok, &ok);
        assert_eq!(
            line(&vm_steps("app", &img, disk, Some(8000), Some(&stopped)).unwrap()),
            ["vm start app"]
        );
        let running = vm(true, &ok, &ok);
        assert!(vm_steps("app", &img, disk, Some(8000), Some(&running))
            .unwrap()
            .is_empty());
        let err = vm_steps("app", &img, disk, Some(8000), Some(&vm(false, &[], &[])))
            .unwrap_err()
            .to_string();
        assert!(err.contains("--publish-add 127.0.0.1:8000:8000"), "{err}");
        let err = vm_steps("app", &img, disk, Some(8000), Some(&vm(true, &[], &ok)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("vm restart app"), "{err}");
        let err = vm_steps(
            "app",
            &img,
            Some("/s/other.qcow2"),
            Some(8000),
            Some(&running),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("boots /s/app.qcow2, not the image app:latest"),
            "{err}"
        );
    }

    #[test]
    fn a_vm_deploy_refuses_the_cluster_flags_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = opts(dir.path());
        o.namespace = Some("x".into());
        let err = deploy_vm(&o, "box").unwrap_err().to_string();
        assert!(
            err.contains(
                "only a cluster deploy reads --namespace, and Environment 'box' is `target: vm`"
            ),
            "{err}"
        );
    }
}
