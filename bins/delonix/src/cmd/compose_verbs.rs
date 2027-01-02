//! The `compose` verbs that act on a project's existing containers, and the
//! ones that prepare or try one service (#1803).

use super::*;
use crate::cmd::container;
use delonix_linux::reconcile_status;
use std::io::{IsTerminal, Write};
use std::os::fd::{AsFd, AsRawFd};

/// On a `compose run` container, next to the project's label: `down` removes
/// it, and the verbs over services leave it alone.
pub(super) const ONEOFF_LABEL: &str = "delonix.io/compose-oneoff";

#[derive(clap::Args)]
pub struct ProjectArgs {
    /// Repeatable, like `up`'s.
    #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
    file: Vec<PathBuf>,
    #[arg(short = 'p', long = "project-name")]
    project: Option<String>,
}

#[derive(Subcommand)]
pub enum ComposeVerb {
    /// Stops the project's containers, and keeps them.
    Stop {
        /// Only these services (default: all).
        services: Vec<String>,
        /// Seconds to wait before SIGKILL (default: `stop_grace_period`, or 10).
        #[arg(short = 't', long)]
        timeout: Option<u64>,
        #[command(flatten)]
        at: ProjectArgs,
    },
    /// Starts containers that `stop` left.
    Start {
        /// Only these services (default: all).
        services: Vec<String>,
        #[command(flatten)]
        at: ProjectArgs,
    },
    /// Restarts the project's containers.
    Restart {
        /// Only these services (default: all).
        services: Vec<String>,
        /// Seconds to wait before SIGKILL (default: `stop_grace_period`, or 10).
        #[arg(short = 't', long)]
        timeout: Option<u64>,
        #[command(flatten)]
        at: ProjectArgs,
    },
    /// Runs a command in a service's running container.
    ///
    /// With a terminal, unless `-T` or the input or output is not one.
    Exec {
        #[command(flatten)]
        at: ProjectArgs,
        /// No terminal, for a script.
        #[arg(short = 'T', long = "no-tty")]
        no_tty: bool,
        /// Run in the background.
        #[arg(short = 'd', long)]
        detach: bool,
        /// Environment variable for this command (`KEY=VAL`, repeatable).
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        #[arg(short = 'w', long)]
        workdir: Option<String>,
        #[arg(short = 'u', long)]
        user: Option<String>,
        /// Which container, in a service with several.
        #[arg(long, default_value_t = 1)]
        index: usize,
        /// Service, then the command and its arguments.
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            required = true,
            value_name = "SERVICE"
        )]
        service_command: Vec<String>,
    },
    /// Runs one command in a NEW container of a service.
    ///
    /// The services it depends on are started first. The container publishes no
    /// port, and stays after it ends unless `--rm`.
    Run {
        #[command(flatten)]
        at: ProjectArgs,
        /// Remove the container when it ends.
        #[arg(long)]
        rm: bool,
        /// No terminal, for a script.
        #[arg(short = 'T', long = "no-tty")]
        no_tty: bool,
        /// Run in the background.
        #[arg(short = 'd', long)]
        detach: bool,
        /// Do not start the services it depends on.
        #[arg(long = "no-deps")]
        no_deps: bool,
        /// Environment variable (`KEY=VAL`, repeatable).
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        #[arg(short = 'w', long)]
        workdir: Option<String>,
        #[arg(short = 'u', long)]
        user: Option<String>,
        /// Name of the container.
        #[arg(long)]
        name: Option<String>,
        /// Program to run instead of the image's entrypoint.
        #[arg(long)]
        entrypoint: Option<String>,
        /// Service, then the command and its arguments (default: the service's).
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            required = true,
            value_name = "SERVICE"
        )]
        service_command: Vec<String>,
    },
    /// Builds the images of the services with a `build:`.
    Build {
        /// Only these services (default: all).
        services: Vec<String>,
        #[command(flatten)]
        at: ProjectArgs,
    },
    /// Pulls the images of the services without a `build:`.
    Pull {
        /// Only these services (default: all).
        services: Vec<String>,
        /// Print only the image ids.
        #[arg(short = 'q', long)]
        quiet: bool,
        #[command(flatten)]
        at: ProjectArgs,
    },
}

/// The named services and everything they depend on; all of them for no name.
/// A service named on the command line needs no `--profile`.
pub(super) fn select(mut compose: ComposeFile, services: &[String]) -> Result<ComposeFile> {
    check_names(&compose, services)?;
    if services.is_empty() {
        return Ok(compose);
    }
    let mut keep: BTreeSet<String> = BTreeSet::new();
    let mut next = services.to_vec();
    while let Some(name) = next.pop() {
        if let Some(svc) = compose.services.get(&name) {
            if keep.insert(name) {
                next.extend(svc.depends_on.names());
            }
        }
    }
    compose.services.retain(|name, _| keep.contains(name));
    for svc in compose.services.values_mut() {
        svc.profiles.clear();
    }
    Ok(compose)
}

fn check_names(compose: &ComposeFile, services: &[String]) -> Result<()> {
    match services.iter().find(|s| !compose.services.contains_key(*s)) {
        None => Ok(()),
        Some(s) => {
            let known: Vec<&str> = compose.services.keys().map(String::as_str).collect();
            Err(Error::NotFound(format!(
                "compose service '{s}' — the file has: {}",
                known.join(", ")
            )))
        }
    }
}

struct Project {
    compose: ComposeFile,
    name: String,
    base: PathBuf,
}

fn open(at: ProjectArgs) -> Result<Project> {
    let (compose, default, base, _) = load_compose(at.file)?;
    let name = at.project.unwrap_or(default);
    Ok(Project {
        compose,
        name,
        base,
    })
}

/// The project's containers of `services`, dependencies first.
fn members(p: &Project, store: &Store, services: &[String]) -> Result<Vec<Container>> {
    check_names(&p.compose, services)?;
    let all = p.compose.services.keys().cloned().collect();
    let order = topo_sort(&p.compose.services, &all)?;
    let service = |c: &Container| c.labels.get(COMPOSE_SERVICE_LABEL).cloned();
    let mut found: Vec<Container> = store
        .list()?
        .into_iter()
        .filter(|c| is_member(c, &p.name))
        .filter(|c| services.is_empty() || service(c).is_some_and(|s| services.contains(&s)))
        .collect();
    found.iter_mut().for_each(|c| {
        reconcile_status(c);
    });
    // `web` before `web-2`, as `up` numbers them.
    found.sort_by_key(|c| {
        let at = service(c).and_then(|s| order.iter().position(|o| *o == s));
        (at.unwrap_or(usize::MAX), c.name.len(), c.name.clone())
    });
    if found.is_empty() {
        return Err(Error::NotFound(format!(
            "container of project '{}' for that — `compose up` creates them",
            p.name
        )));
    }
    Ok(found)
}

fn grace(p: &Project, c: &Container, asked: Option<u64>) -> Result<u64> {
    let service = c.labels.get(COMPOSE_SERVICE_LABEL);
    let declared = match service.and_then(|s| p.compose.services.get_key_value(s)) {
        Some((name, svc)) => stop_wait(svc, name)?,
        None => None,
    };
    Ok(asked
        .or(declared)
        .or(c.stop_timeout)
        .unwrap_or(DEFAULT_STOP_GRACE_SECS))
}

fn is_up(c: &Container) -> bool {
    matches!(c.status, Status::Running | Status::Paused)
}

/// The service, and the rest of the line without a leading `--`.
fn split(mut line: Vec<String>) -> (String, Vec<String>) {
    let service = line.remove(0);
    if line.first().is_some_and(|a| a == "--") {
        line.remove(0);
    }
    (service, line)
}

fn on_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

pub(super) fn run(verb: ComposeVerb) -> Result<()> {
    let (images, store) = open_stores()?;
    match verb {
        ComposeVerb::Stop {
            services,
            timeout,
            at,
        } => {
            let p = open(at)?;
            for c in members(&p, &store, &services)?.iter().rev() {
                if is_up(c) {
                    container::cmd_stop(&store, &c.name, grace(&p, c, timeout)?)?;
                }
            }
            Ok(())
        }
        ComposeVerb::Start { services, at } => {
            let p = open(at)?;
            for c in members(&p, &store, &services)? {
                if !is_up(&c) {
                    container::cmd_start(&images, &store, &c.name)?;
                }
            }
            Ok(())
        }
        ComposeVerb::Restart {
            services,
            timeout,
            at,
        } => {
            let p = open(at)?;
            for c in members(&p, &store, &services)? {
                let secs = grace(&p, &c, timeout)?;
                container::cmd_restart(&images, &store, &c.name, Some(secs))?;
            }
            Ok(())
        }
        ComposeVerb::Exec {
            at,
            no_tty,
            detach,
            env,
            workdir,
            user,
            index,
            service_command,
        } => {
            let p = open(at)?;
            let (service, command) = split(service_command);
            let found = members(&p, &store, std::slice::from_ref(&service))?;
            let c = index.checked_sub(1).and_then(|i| found.get(i));
            let c = c.ok_or_else(|| {
                Error::NotFound(format!("container {index} of compose service '{service}'"))
            })?;
            let tty = !no_tty && !detach && on_terminal();
            container::cmd_exec(
                &images,
                &store,
                &c.name,
                detach,
                !detach,
                tty,
                &env,
                &[],
                workdir.as_deref(),
                user.as_deref(),
                false,
                &command,
            )
        }
        run @ ComposeVerb::Run { .. } => run_once(run, &images, &store),
        ComposeVerb::Build { services, at } => {
            let p = open(at)?;
            check_names(&p.compose, &services)?;
            let mut docs: Vec<ManifestDoc> = Vec::new();
            for (name, svc) in &p.compose.services {
                let Some(build) = svc.build.as_ref() else {
                    continue;
                };
                if !services.is_empty() && !services.contains(name) {
                    continue;
                }
                let tag = svc.image.clone();
                let tag = tag.unwrap_or_else(|| compose_scoped_name(&p.name, name));
                let doc = service_build_to_image_doc(name, build, &p.base, &tag)?;
                if !docs.iter().any(|d| d.spec == doc.spec) {
                    docs.push(doc);
                }
            }
            if docs.is_empty() {
                output::info(crate::cmd::po::t("no service here has a `build:`"));
            }
            crate::cmd::image::apply(&docs)
        }
        ComposeVerb::Pull {
            services,
            quiet,
            at,
        } => {
            let p = open(at)?;
            check_names(&p.compose, &services)?;
            let wanted = |n: &String, s: &ComposeService| {
                s.build.is_none() && (services.is_empty() || services.contains(n))
            };
            let named = p.compose.services.iter().filter(|(n, s)| wanted(n, s));
            let refs: BTreeSet<String> = named.filter_map(|(_, s)| s.image.clone()).collect();
            for image in refs {
                crate::cmd::image::cmd_pull(&images, &image, None, quiet)?;
            }
            Ok(())
        }
    }
}

/// While it lives, what is printed on stdout goes to stderr.
struct StdoutToStderr(Option<std::os::fd::OwnedFd>);

impl StdoutToStderr {
    fn start() -> Self {
        let _ = std::io::stdout().flush();
        let saved = std::io::stdout().as_fd().try_clone_to_owned().ok();
        if saved.is_some() {
            // SAFETY: both are this process's standard descriptors.
            unsafe { libc::dup2(2, 1) };
        }
        Self(saved)
    }
}

impl Drop for StdoutToStderr {
    fn drop(&mut self) {
        let _ = std::io::stdout().flush();
        if let Some(saved) = &self.0 {
            // SAFETY: `saved` is an open duplicate of the original stdout.
            unsafe { libc::dup2(saved.as_raw_fd(), 1) };
        }
    }
}

fn run_once(verb: ComposeVerb, images: &ImageStore, store: &Store) -> Result<()> {
    let ComposeVerb::Run {
        at,
        rm,
        no_tty,
        detach,
        no_deps,
        env,
        workdir,
        user,
        name,
        entrypoint,
        service_command,
    } = verb
    else {
        return Ok(());
    };
    let Project {
        compose,
        name: project,
        base,
    } = open(at)?;
    let (service, command) = split(service_command);
    let one = select(compose, std::slice::from_ref(&service))?;
    let t = translate_with(&one, &project, &base, &[], HostPorts::Declared)?;
    // stdout belongs to the command: `x=$(compose run -T web ...)`.
    let preparing = StdoutToStderr::start();
    for doc in &t.image_docs {
        let tag = doc.spec["build"]["tag"].as_str().unwrap_or_default();
        if images.resolve(tag).is_err() {
            crate::cmd::image::apply(std::slice::from_ref(doc))?;
        }
    }
    crate::cmd::network::apply(&t.network_docs)?;
    crate::cmd::volume::apply(&t.volume_docs)?;
    let secrets = materialize_secret_docs(&t.pending_secret_docs)?;
    crate::cmd::secret::apply(&secrets, &base)?;

    let Some((mut opts, _)) = t.containers[&service].first().cloned() else {
        return Ok(());
    };
    let extra = extra_networks(
        &one.services[&service],
        &service,
        &resolve_network_names(&project, &one),
    )?;
    if !extra.is_empty() {
        output::warn(&crate::cmd::po::tf(
            "the container is only on {net}: a `compose run` joins the service's first network",
            &[("net", &opts.net)],
        ));
    }
    let deps = one.services[&service].depends_on.names();
    if !no_deps && !deps.is_empty() {
        up_project(&select(one, &deps)?, &project, &base, false, &[])?;
    }

    let id = delonix_node::generate_id();
    opts.name = name.or_else(|| Some(format!("{project}-{service}-run-{}", &id[..8])));
    opts.labels.push(format!("{ONEOFF_LABEL}=true"));
    opts.ports.clear();
    opts.ip = None;
    opts.restart = "no".into();
    opts.health = None;
    opts.rm = rm;
    opts.detach = detach;
    opts.stdin_open = !detach;
    opts.tty = !no_tty && !detach && on_terminal();
    opts.env.extend(env);
    opts.workdir = workdir.or(opts.workdir);
    opts.user = user.or(opts.user);
    if let Some(program) = entrypoint {
        opts.entrypoint = Some(vec![program]);
        opts.command.clear();
    }
    if !command.is_empty() {
        opts.command = command;
    }
    drop(preparing);
    let others = siblings(&store.list()?, &project, &service);
    let hosts = service_host_entries(std::slice::from_ref(&opts.net), &others);
    opts.add_host.extend(hosts);
    container::cmd_run(images, store, opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "services:
  web: { image: a, depends_on: [api] }
  api: { image: b, depends_on: [db], profiles: [x] }
  db: { image: c, networks: [back] }
  other: { image: d }
networks: { back: {} }
";

    fn file() -> ComposeFile {
        serde_yaml::from_str(FILE).unwrap()
    }

    fn names(c: &ComposeFile) -> Vec<&str> {
        c.services.keys().map(String::as_str).collect()
    }

    #[test]
    fn a_named_service_brings_what_it_depends_on_and_nothing_else() {
        let one = |s: &str| select(file(), &[s.to_string()]).unwrap();
        assert_eq!(names(&one("web")), ["api", "db", "web"]);
        assert_eq!(names(&one("db")), ["db"]);
        assert!(one("web").services["api"].profiles.is_empty());
        assert_eq!(names(&select(file(), &[]).unwrap()).len(), 4);
        let e = select(file(), &["nope".into()]).err().unwrap().to_string();
        assert!(
            e.contains("nope") && e.contains("api, db, other, web"),
            "{e}"
        );
    }

    #[test]
    fn the_default_network_exists_only_for_a_service_that_uses_it() {
        let nets = |services: &[&str]| -> Vec<String> {
            let asked: Vec<String> = services.iter().map(|s| s.to_string()).collect();
            let c = select(file(), &asked).unwrap();
            let t = translate_with(&c, "p", Path::new("/"), &[], HostPorts::Declared).unwrap();
            t.network_docs
                .into_iter()
                .map(|d| d.metadata.name)
                .collect()
        };
        assert_eq!(nets(&["db"]), ["p_back"]);
        assert_eq!(nets(&["other"]), ["p_back", "p_default"]);
    }

    #[test]
    fn the_command_starts_after_the_service() {
        let line = |v: &[&str]| split(v.iter().map(|s| s.to_string()).collect());
        assert_eq!(line(&["web", "--", "ls", "-l"]).1, ["ls", "-l"]);
        assert_eq!(
            line(&["web", "ls", "--"]),
            ("web".into(), vec!["ls".into(), "--".into()])
        );
    }
}
