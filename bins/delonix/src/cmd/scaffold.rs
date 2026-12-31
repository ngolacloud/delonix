//! `delonix <group> init` — bootstraps a complete, working project with **one
//! command**: the files come already filled in (images included), ready to
//! `build`/`apply`/`create` without editing anything.
//!
//! # Rule these templates follow
//!
//! **They only use fields the parser ACTUALLY reads.** A scaffold that emits
//! YAML with silently-ignored fields is worse than none: it gives the illusion
//! of configuration. Every field here is wired to code (`ContainerSpec`,
//! `VmSpec`, `KindCluster`…); what does not exist yet appears as a comment,
//! never as an active key.
//!
//! # Resilience by default
//!
//! What is generated uses `restart: always` (a detached supervisor that
//! captures the real exit code and restarts — see `container::run_supervised`),
//! named volumes for state (they survive the container's `rm`) and ports
//! published by the ingress. It is the requested "resilient and working" — not
//! a skeleton that has to be completed.

use std::path::{Path, PathBuf};

use delonix_model::{Error, Result};

// Templates embedded by `build.rs`: `TEMPLATES: &[(&str, &[(&str, &str, bool)])]`
// = [(name, [(relative-path, content, executable)])], and `TEMPLATE_META`.
include!(concat!(env!("OUT_DIR"), "/templates.rs"));

/// Default images — this is what fills the project when `--image` is NOT
/// passed. Pinned by digest where reproducibility matters. The generic app
/// base is no longer a constant here: with no `--image` the scaffold emits a
/// distroless multi-stage build (see `delonixfile`), with the registry resolved
/// at generation time from `DELONIX_DISTROLESS_REGISTRY`.
const DEFAULT_DB_IMAGE: &str = "postgres:16-alpine";
const DEFAULT_VM_IMAGE: &str = "k8s-golden";

/// What to generate.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Target {
    Container,
    Vm,
    Cluster,
    /// Complete project: Delonixfile + manifest (all Kinds) + cluster.
    Stack,
}

impl Target {
    /// The command that runs this generator, as it is typed.
    fn init_command(self) -> &'static str {
        match self {
            Target::Container => "container init",
            Target::Vm => "vm init",
            Target::Cluster => "cluster init",
            Target::Stack => "stack init",
        }
    }
}

/// What the person generating may settle on the command line instead of at
/// the prompt: the ports the project publishes and the names its certificate
/// covers. One struct, flattened into every `init` that takes a template, so
/// the three entry points cannot grow different flags.
#[derive(clap::Args, Clone, Debug, Default)]
pub(crate) struct EdgeArgs {
    /// Host and container port of the service, instead of the template's own.
    #[arg(long)]
    pub port: Option<u16>,
    /// HTTPS port, on a template that serves TLS (nginx, httpd, haproxy).
    #[arg(long = "tls-port")]
    pub tls_port: Option<u16>,
    /// Extra host name or address for the generated TLS certificate (repeatable; localhost is always included).
    #[arg(long)]
    pub hostname: Vec<String>,
}

impl EdgeArgs {
    fn is_empty(&self) -> bool {
        self.port.is_none() && self.tls_port.is_none() && self.hostname.is_empty()
    }
}

pub(crate) struct InitOpts {
    pub dir: PathBuf,
    pub name: String,
    /// `None` = fill with the target's default image (the explicit request:
    /// "without passing --image it already fills in the images").
    pub image: Option<String>,
    pub force: bool,
    /// `--template <name>`: instead of the generic scaffold, generates a
    /// COMPLETE PROJECT for a language/framework (e.g. `fastapi`) with best
    /// practices — code, Dockerfile, compose.yaml, tests and dotfiles. `list`
    /// shows the available ones.
    pub template: Option<String>,
    /// `--up`: after generating, brings the project's `compose.yaml` up
    /// (`delonix compose up`: build, then the containers in `depends_on`
    /// order) and waits until the service is healthy — in a single command.
    pub up: bool,
    /// `-v`/`--template-version`: a version parameter some templates read —
    /// an image tag (`odoo`), a framework version (`django`/`laravel`/
    /// `nextjs`/`nestjs`/`node`/`fastapi`), or a toolchain version (`go`, which
    /// has no framework to pin) — each documents the exact accepted form in
    /// its own README. Refused with a clear error on a template that has no
    /// `version=` in its `template.meta` — a version flag that is silently
    /// ignored would be worse than one that does not exist yet.
    pub template_version: Option<String>,
    /// `--port`/`--tls-port`/`--hostname`.
    pub edge: EdgeArgs,
}

/// Names of the available templates, for `--help`/errors.
pub(crate) fn template_names() -> Vec<&'static str> {
    TEMPLATES.iter().map(|(n, _)| *n).collect()
}

/// Whether a template supports TLS (has `tls=` in its `template.meta`).
/// Used by autocomplete to filter unsupported `--tls-port` / `--hostname` flags.
pub(crate) fn template_supports_tls(template_name: &str) -> bool {
    !template_meta(canonical_template(template_name))
        .tls_port
        .is_empty()
}

/// Whether a template has a version parameter (`version=` in its `template.meta`).
/// Used by autocomplete to filter unsupported `-v` / `--template-version` flags.
pub(crate) fn template_has_version(template_name: &str) -> bool {
    template_meta(canonical_template(template_name)).has_version
}

/// Whether this names a real template — an alias counts, since it resolves to
/// one. Completion asks BEFORE filtering flags: `template_meta` answers for an
/// unknown name with its own defaults (no version, no TLS), so without this a
/// typo — or a half-typed name, which is the common case under TAB — would
/// hide every flag the template "does not support".
pub(crate) fn template_is_known(template_name: &str) -> bool {
    let name = canonical_template(template_name);
    TEMPLATES.iter().any(|(n, _)| *n == name)
}

/// Old template names that still answer, mapped to the directory that now
/// holds the template. A rename does not change what the project IS, so the
/// alias is silent — the same rule as a renamed Kind (`KIND_ALIASES`). `python`
/// always generated a FastAPI service; the template carries that name now, and
/// a script written against `-t python` keeps producing the same project.
const TEMPLATE_ALIASES: &[(&str, &str)] = &[("python", "fastapi")];

/// The canonical template name for what the user typed (an alias resolves to
/// its target; anything else passes through, to be refused by the caller with
/// the list of real names).
pub(crate) fn canonical_template(name: &str) -> &str {
    TEMPLATE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, target)| *target)
        .unwrap_or(name)
}

/// What a template's `template.meta` declares (embedded by build.rs).
#[derive(Clone, Copy, Debug, PartialEq)]
struct TemplateMeta {
    port: &'static str,
    health: &'static str,
    /// Default `-v`; `""` when the template has no version parameter.
    version: &'static str,
    /// Accepted `-v` values, comma-separated (`""`: any plain version).
    versions: &'static str,
    /// Lock file of the template's package manager (`""`: none).
    lock: &'static str,
    /// Seconds `--up` waits for the health path to answer 200.
    wait_secs: u64,
    /// TLS port (`""` when the template does not serve TLS).
    tls_port: &'static str,
    /// Whether the template has a version parameter.
    has_version: bool,
}

/// Default `8000` + the apps' health + no version if the template does not
/// declare one.
fn template_meta(name: &str) -> TemplateMeta {
    TEMPLATE_META
        .iter()
        .find(|m| m.0 == name)
        .map(
            |&(_, port, health, version, versions, lock, wait_secs, tls_port)| TemplateMeta {
                port,
                health,
                version,
                versions,
                lock,
                wait_secs,
                tls_port,
                has_version: !version.is_empty(),
            },
        )
        .unwrap_or(TemplateMeta {
            port: "8000",
            health: "/api/v1/health/live",
            version: "",
            versions: "",
            lock: "",
            wait_secs: 120,
            tls_port: "",
            has_version: false,
        })
}

/// Checks a project name before it is substituted anywhere. The name becomes
/// a container name, an image tag, an npm/Composer/Go module name and a YAML
/// scalar at once; the one shape all of them accept is a DNS label: lowercase
/// letters, digits and inner hyphens, at most 63 characters. Measured before
/// this check: a directory `My App"x` produced an unparsable `package.json`
/// and `Weird Go` a `module Weird Go` — both with exit 0.
pub(crate) fn check_project_name(name: &str) -> Result<()> {
    let b = name.as_bytes();
    let ok = !b.is_empty()
        && b.len() <= 63
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-';
    if ok {
        return Ok(());
    }
    Err(Error::Invalid(super::po::tf(
        "project name '{name}' is not usable: it becomes a container name, an image tag and a \
         package name, so it must be lowercase letters, digits and inner hyphens (at most 63) \
         — pass --name {suggestion}",
        &[("name", name), ("suggestion", &slug(name))],
    )))
}

/// The project name of a container/stack scaffold: `--name` exactly as given
/// (and refused later when it is not usable), otherwise the DIRECTORY name.
///
/// A directory is named for people (`My App`, `Shop_API`), so a derived name
/// that is not usable is turned into the nearest valid one and SAID, instead
/// of refusing a directory the operator did not name for this tool. An
/// explicit `--name` is never rewritten: a value someone typed is either used
/// or refused.
///
/// `canonicalize` cannot be used: the directory may not exist yet (it is
/// `init` that creates it). `.`/empty resolve to the cwd; a new path uses its
/// basename.
/// The line `init` prints when every file it would write is already there.
///
/// `{dir}` is `.` on the commonest invocation of all — `delonix init` with no
/// argument — and the sentence puts a full stop right after it, so the line
/// came out as `already exist in ..`: a path and a punctuation mark that read
/// as a typo, or as a parent directory. Canonicalizing names the directory the
/// message is actually talking about, which is the useful thing to print
/// anyway; `.` told the operator nothing they did not type.
///
/// Unlike [`project_name`] above, canonicalize is safe here: this line is only
/// reached once the files have been found ON DISK, so the directory exists. It
/// still falls back to the path as given rather than refusing to print.
fn already_complete_line(dir: &Path, init: &str) -> String {
    let shown = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    super::po::tf(
        "nothing to do — all files already exist in {dir}. To update them, use --force:\n  delonix {init} --force",
        &[
            ("dir", &shown.display().to_string()),
            ("init", init),
        ],
    )
}

pub(crate) fn project_name(explicit: Option<String>, dir: &Path) -> String {
    if let Some(n) = explicit {
        return n;
    }
    let p = if dir.as_os_str().is_empty() || dir == Path::new(".") {
        std::env::current_dir().ok()
    } else {
        Some(dir.to_path_buf())
    };
    let raw = p
        .as_deref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".to_string());
    if check_project_name(&raw).is_ok() {
        return raw;
    }
    let derived = slug(&raw);
    super::output::info(&super::po::tf(
        "directory '{dir}' is not usable as a project name; using '{name}' (choose another with --name)",
        &[("dir", &raw), ("name", &derived)],
    ));
    derived
}

/// The nearest valid project name to `name` (used in the error's suggestion).
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(63).collect();
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "app".to_string()
    } else {
        out
    }
}

/// A `-v` value is copied into `pyproject.toml`, `package.json`, `go.mod`,
/// `composer.json` and a `FROM` line, so it may only be a plain version —
/// `1`, `1.2` or `1.2.3`. Measured before: `-v '5.2.*", "evil==1'` added a
/// dependency to `pyproject.toml`. When the template lists the values it
/// supports, the version must be one of them or a more precise form of one
/// (`5.2.3` under `5.2`): a framework major the template was not validated
/// against is refused with the list, not discovered by the first build.
fn check_version(tname: &str, v: &str, accepted: &str) -> Result<()> {
    let plain = !v.is_empty()
        && v.split('.').count() <= 3
        && v.split('.')
            .all(|p| !p.is_empty() && p.len() <= 6 && p.bytes().all(|c| c.is_ascii_digit()));
    if !plain {
        return Err(Error::Invalid(super::po::tf(
            "-v '{v}' is not a plain version (1, 1.2 or 1.2.3)",
            &[("v", v)],
        )));
    }
    if accepted.is_empty() {
        return Ok(());
    }
    let inside = accepted
        .split(',')
        .map(str::trim)
        .any(|a| v == a || v.strip_prefix(a).is_some_and(|rest| rest.starts_with('.')));
    if inside {
        Ok(())
    } else {
        Err(Error::Invalid(super::po::tf(
            "template '{tname}' is validated with -v {accepted}; '{v}' is outside that range",
            &[("tname", tname), ("accepted", accepted), ("v", v)],
        )))
    }
}

/// Resolves `-v`/`--template-version` against a template's own default. `-v`
/// only means anything on a template that declares one (`default_version`
/// non-empty in its `template.meta`) — refusing it elsewhere beats silently
/// ignoring a flag the user explicitly passed. Pure and independent of the
/// embedded `TEMPLATES`/`TEMPLATE_META` tables, so the refusal is testable
/// without depending on a real template that happens to have no `version=`
/// (as of this writing, every shipped template does).
fn resolve_version<'a>(
    tname: &str,
    requested: Option<&'a str>,
    default_version: &'a str,
    accepted: &str,
) -> Result<&'a str> {
    match (requested, default_version) {
        (Some(_), "") => Err(Error::Invalid(super::po::tf(
            "template '{tname}' has no version parameter — drop -v/--template-version",
            &[("tname", tname)],
        ))),
        (Some(v), _) => {
            check_version(tname, v, accepted)?;
            Ok(v)
        }
        (None, d) => Ok(d),
    }
}

/// Derives a valid Python module from the project name: lowercase,
/// `[a-z0-9_]`, and never starting with a digit (otherwise it is not an identifier).
fn python_module(name: &str) -> String {
    let mut m: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if m.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(true) {
        m.insert(0, 'a');
    }
    m
}

/// Substitutes the `__NAME__`/`__MODULE__`/`__PORT__`/`__TLS_PORT__`/
/// `__TEMPLATE_VERSION__`/`__DISTROLESS_REGISTRY__` tokens (in contents AND
/// paths). The distroless registry is resolved from the environment at
/// generation time (default `gcr.io/distroless`) and baked in, so a project is
/// pinned to the registry that was configured when it was scaffolded.
fn subst(s: &str, o: &InitOpts, module: &str, plan: &Plan, version: &str) -> String {
    s.replace("__NAME__", &o.name)
        .replace("__MODULE__", module)
        .replace("__TLS_PORT__", plan.tls_port.as_deref().unwrap_or(""))
        .replace("__PORT__", &plan.port)
        .replace("__TEMPLATE_VERSION__", version)
        .replace(
            super::distroless::REGISTRY_TOKEN,
            &super::distroless::registry(),
        )
}

/// An optional key of a template's `template.meta` (`tls=`, `open=`, `login=`,
/// `password=`, `wait=`). `None` when the template does not declare it.
fn meta_kv(tname: &str, key: &str) -> Option<&'static str> {
    TEMPLATE_KV
        .iter()
        .find(|(n, _)| *n == tname)
        .and_then(|(_, kv)| kv.iter().find(|(k, _)| *k == key))
        .map(|(_, v)| *v)
}

/// What the generator decided for this project beyond the template's own
/// defaults: the ports it will publish and the names its certificate covers.
/// The template's `template.meta` gives the defaults; an interactive run may
/// change them (a busy port, a real host name).
pub(crate) struct Plan {
    pub port: String,
    /// The HTTPS port, for a template that declares `tls=<port>`.
    pub tls_port: Option<String>,
    /// Names and addresses the generated certificate is valid for.
    pub hosts: Vec<String>,
}

/// The names a locally generated certificate always covers.
const LOCAL_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

impl Plan {
    /// The template's own defaults, with nothing asked.
    fn defaults(tname: &str) -> Self {
        Plan {
            port: template_meta(tname).port.to_string(),
            tls_port: meta_kv(tname, "tls").map(String::from),
            hosts: LOCAL_HOSTS.iter().map(|h| h.to_string()).collect(),
        }
    }
}

/// The first port at or after `from` that nothing on this host holds.
fn next_free_port(from: u16) -> u16 {
    (from..=u16::MAX)
        .find(|p| !delonix_sdn::host_port_busy("127.0.0.1", *p, delonix_sdn::Proto::Tcp))
        .unwrap_or(from)
}

/// Asks one question with a default; Enter (or a closed stdin) keeps it.
fn prompt_line(question: &str, default: &str) -> String {
    use std::io::Write;
    eprint!("{question} [{default}] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
        return default.to_string();
    }
    match line.trim() {
        "" => default.to_string(),
        s => s.to_string(),
    }
}

/// A port the project wants that is already held: on a terminal the user
/// picks another (the next free one is offered); otherwise it is kept and
/// said — `--up` refuses later with the owner's name, and a project generated
/// for later use may well find the port free by then.
fn settle_port(what: &str, wanted: &str, taken: &[u16], interactive: bool) -> String {
    let Ok(n) = wanted.parse::<u16>() else {
        return wanted.to_string();
    };
    if !delonix_sdn::host_port_busy("127.0.0.1", n, delonix_sdn::Proto::Tcp) && !taken.contains(&n)
    {
        return wanted.to_string();
    }
    let mut free = next_free_port(n.saturating_add(1));
    while taken.contains(&free) {
        free = next_free_port(free.saturating_add(1));
    }
    if !interactive {
        super::output::warn(&super::po::tf(
            "{what} port {port} is already in use on this host — the project is generated with it anyway; port {free} is free",
            &[("what", what), ("port", wanted), ("free", &free.to_string())],
        ));
        return wanted.to_string();
    }
    loop {
        let answer = prompt_line(
            &super::po::tf(
                "{what} port {port} is already in use. Which port instead?",
                &[("what", what), ("port", wanted)],
            ),
            &free.to_string(),
        );
        match answer.parse::<u16>() {
            Ok(p)
                if p > 0
                    && !delonix_sdn::host_port_busy("127.0.0.1", p, delonix_sdn::Proto::Tcp)
                    && !taken.contains(&p) =>
            {
                return p.to_string()
            }
            _ => eprintln!(
                "{}",
                super::po::tf(
                    "port {port} is not usable — pick a free one",
                    &[("port", &answer)]
                )
            ),
        }
    }
}

/// A name a certificate can carry: a DNS name or an IP literal. Refuses
/// anything else, because the list ends up on a `mkcert` command line.
fn valid_cert_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && !h.starts_with('-')
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '*'))
}

/// Settles what a template leaves to the person generating the project, and
/// then says whether this host can publish what was settled.
///
/// The warning lives HERE and not only in the `--up` preflight because the
/// common flow is to generate now and `compose up` later: there the refusal
/// lands long after the flag was given, with the image already built. A
/// warning and not a refusal, because a project may legitimately be generated
/// for a host whose threshold is lower than this one's.
fn plan_for(tname: &str, interactive: bool, edge: &EdgeArgs) -> Result<Plan> {
    let plan = settle_plan(tname, interactive, edge)?;
    for (flag, port) in std::iter::once(("--port", &plan.port))
        .chain(plan.tls_port.iter().map(|t| ("--tls-port", t)))
    {
        if let Ok(n) = port.parse::<u16>() {
            if !delonix_sdn::can_bind_host_port("127.0.0.1", n, delonix_sdn::Proto::Tcp) {
                super::output::warn(&privileged_port_message(flag, port));
            }
        }
    }
    Ok(plan)
}

/// Settles what a template leaves to the person generating the project.
/// Nothing is asked off a terminal: the defaults are the answer there.
fn settle_plan(tname: &str, interactive: bool, edge: &EdgeArgs) -> Result<Plan> {
    let mut plan = Plan::defaults(tname);
    // A flag is an answer: what it settles is neither asked nor second-guessed.
    plan.port = match edge.port {
        Some(p) => p.to_string(),
        None => settle_port("HTTP", &plan.port, &[], interactive),
    };
    let Some(tls) = plan.tls_port.clone() else {
        if edge.tls_port.is_some() || !edge.hostname.is_empty() {
            return Err(Error::Invalid(super::po::tf(
                "template '{tname}' does not serve TLS — drop --tls-port/--hostname",
                &[("tname", tname)],
            )));
        }
        return Ok(plan);
    };
    let taken: Vec<u16> = plan.port.parse().into_iter().collect();
    let tls = match edge.tls_port {
        Some(p) => p.to_string(),
        None => settle_port("HTTPS", &tls, &taken, interactive),
    };
    if tls == plan.port {
        return Err(Error::Invalid(super::po::tf(
            "the HTTP and the HTTPS port are both {port} — they must differ",
            &[("port", &tls)],
        )));
    }
    plan.tls_port = Some(tls);
    let mut add = |h: &str, strict: bool| -> Result<()> {
        if !valid_cert_host(h) {
            let msg = super::po::tf(
                "'{host}' is not a host name or an address — left out of the certificate",
                &[("host", h)],
            );
            if strict {
                return Err(Error::Invalid(super::po::tf(
                    "--hostname {host}: not a host name or an address",
                    &[("host", h)],
                )));
            }
            super::output::warn(&msg);
        } else if !plan.hosts.iter().any(|x| x == h) {
            plan.hosts.push(h.to_string());
        }
        Ok(())
    };
    if !edge.hostname.is_empty() {
        for h in &edge.hostname {
            add(h, true)?;
        }
    } else if interactive {
        let answer = prompt_line(
            super::po::t(
                "Extra host names for the TLS certificate, space-separated (localhost is always included)",
            ),
            "none",
        );
        for h in answer
            .split([' ', ','])
            .filter(|h| !h.is_empty() && *h != "none")
        {
            add(h, false)?;
        }
    }
    Ok(plan)
}

/// Where a project's certificate came from.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum CertSource {
    /// Signed by this machine's `mkcert` CA.
    Mkcert,
    /// Self-signed by this binary: no tool on the host could do better.
    SelfSigned,
    /// Already in `./tls`; left alone.
    Kept,
}

/// Writes `bytes` to `path` readable by the owner only, replacing what is there.
/// Renders a `.env.tmpl` into `<dir>/.env`: the named secrets are filled in
/// and the file is written 0600. An existing `.env` is NEVER overwritten (not
/// even with `--force`) — the secrets in it may already be in use, and silently
/// rotating them is worse than refusing. Returns whether a file was written.
fn write_env_file(dir: &Path, template: &str) -> Result<bool> {
    let dest = dir.join(".env");
    refuse_symlinks(dir, &dest)?;
    if dest.exists() {
        super::output::warn(super::po::t(
            ".env already exists — kept as is (delete it to regenerate the secrets)",
        ));
        return Ok(false);
    }
    write_private(&dest, fill_env_secrets(template)?.as_bytes())?;
    Ok(true)
}

/// Replaces every `__SECRET_<NAME>__` token with a fresh URL-safe random value;
/// the SAME `<NAME>` gets the SAME value (so a password reused in a connection
/// URL and in the service's own variable match), a DIFFERENT name an
/// independent one. URL-safe base64, so a secret is safe inside a `scheme://`.
///
/// Every `{random32}` token is replaced with an INDEPENDENT fresh value: 32
/// random bytes in standard base64 (the shape `APP_KEY=base64:…` wants — a key
/// that must decode to exactly 32 bytes, which the URL-safe no-pad `__SECRET__`
/// form does not).
fn fill_env_secrets(template: &str) -> Result<String> {
    let mut names: Vec<String> = Vec::new();
    let mut rest = template;
    while let Some(p) = rest.find("__SECRET_") {
        let body = &rest[p + "__SECRET_".len()..];
        let Some(end) = body.find("__") else { break };
        let name = body[..end].to_string();
        if !names.contains(&name) {
            names.push(name);
        }
        rest = &body[end + 2..];
    }
    let mut out = template.to_string();
    for name in names {
        out = out.replace(&format!("__SECRET_{name}__"), &random_secret(24)?);
    }
    // `{random32}`: independent per occurrence, so two keys never collide.
    while out.contains("{random32}") {
        out = out.replacen("{random32}", &random_key_32()?, 1);
    }
    Ok(out)
}

/// 32 random bytes as standard (padded) base64 — a valid Laravel `APP_KEY`
/// body once prefixed with `base64:`. From `/dev/urandom`, no fallback.
fn random_key_32() -> Result<String> {
    use base64::Engine;
    use std::io::Read;
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// `n` random bytes as URL-safe base64 (no padding). From `/dev/urandom`, no
/// fallback: a secret that is not random is worse than an error.
fn random_secret(n: usize) -> Result<String> {
    use base64::Engine;
    use std::io::Read;
    let mut bytes = vec![0u8; n];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    Ok(())
}

/// Makes sure `<dir>/tls` holds a certificate and its key for `hosts`:
/// `tls.crt`, `tls.key`, and `tls.pem` (both, for servers that want one file).
///
/// The files are mounted into the container and never enter the image. An
/// existing pair is kept — a certificate somebody installed (a public one, a
/// corporate one) is not ours to replace on a re-run.
///
/// `mkcert` is preferred when the host has it: its certificates are trusted by
/// this machine's browsers once `mkcert -install` has been run. Without it the
/// certificate is self-signed here, which serves HTTPS just the same and makes
/// a browser warn.
///
/// `key_mode` is the permission the freshly written **private key** gets. It is
/// `0o600` by default (an edge proxy — nginx/httpd/haproxy — reads it as root,
/// so nobody else needs to). A template whose container terminates TLS as a
/// NON-root user (fastapi runs as `app`, uid 10001) sets `tls_key_mode=0644` in
/// its `template.meta`: a rootless bind mount surfaces the host-owned key as
/// `root:root` inside the user namespace, so without the world-read bit the
/// unprivileged service gets `EACCES` loading it. These are local, localhost
/// mkcert/self-signed development certificates (see `.gitignore` → `tls/`), so
/// the loosened bit never applies to a production key.
fn ensure_tls(dir: &Path, hosts: &[String], key_mode: u32) -> Result<CertSource> {
    // A unit test must not reach the developer's own mkcert: the first call
    // creates a CA under the home directory, outside anything a test owns.
    let mkcert = if cfg!(test) {
        "mkcert-not-in-tests"
    } else {
        "mkcert"
    };
    ensure_tls_with(dir, hosts, mkcert, key_mode)
}

/// [`ensure_tls`] with the `mkcert` program named by the caller.
fn ensure_tls_with(
    dir: &Path,
    hosts: &[String],
    mkcert: &str,
    key_mode: u32,
) -> Result<CertSource> {
    let tls = dir.join("tls");
    std::fs::create_dir_all(&tls)?;
    let (crt, key, pem) = (
        tls.join("tls.crt"),
        tls.join("tls.key"),
        tls.join("tls.pem"),
    );
    let source = if crt.exists() && key.exists() {
        CertSource::Kept
    } else {
        let by_mkcert = std::process::Command::new(mkcert)
            .arg("-cert-file")
            .arg(&crt)
            .arg("-key-file")
            .arg(&key)
            .arg("--")
            .args(hosts)
            .output()
            .is_ok_and(|o| o.status.success() && crt.exists() && key.exists());
        if by_mkcert {
            CertSource::Mkcert
        } else {
            let m = super::ingress_proxy::self_signed_pem(hosts)?;
            std::fs::write(&crt, m.cert_pem)?;
            write_private(&key, m.key_pem.as_bytes())?;
            CertSource::SelfSigned
        }
    };
    // Only a key WE just wrote is re-permissioned; a kept certificate (one the
    // developer installed) is left exactly as found. `write_private`/`mkcert`
    // both land the key at 0600, which the default `key_mode` preserves — a
    // non-root TLS consumer (fastapi) widens it to 0644 (see the doc comment).
    if source != CertSource::Kept && key_mode != 0o600 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(key_mode))?;
    }
    let mut both = std::fs::read(&crt)?;
    both.extend(std::fs::read(&key)?);
    write_private(&pem, &both)?;
    Ok(source)
}

/// The adopted files that encode a CI pipeline, a package manager or a commit
/// tool. Written into an adopted project only when it has no CI of its own
/// AND uses the template's package manager (its lock file is present):
/// measured before, an npm project with its own workflow received a pnpm
/// `ci.yml` and `.gitlab-ci.yml` that could not run.
const CI_FILES: [&str; 6] = [
    ".github/workflows/ci.yml",
    ".github/dependabot.yml",
    ".gitlab-ci.yml",
    "sonar-project.properties",
    "commitlint.config.js",
    // `.mjs` where the package is CommonJS (nextjs, nestjs): without it the
    // commitlint config was written into an adopted project whose CI was
    // deliberately skipped — a config for a gate that is not there.
    "commitlint.config.mjs",
];

/// Why the CI files must not be written into the adopted project at `dir`,
/// or `None` when they fit it.
fn adopt_ci_skip_reason(dir: &Path, lock: &str) -> Option<String> {
    let workflows = dir.join(".github/workflows");
    let has_workflow = std::fs::read_dir(&workflows)
        .map(|mut it| it.next().is_some())
        .unwrap_or(false);
    if has_workflow || dir.join(".gitlab-ci.yml").exists() {
        return Some(super::po::t("the project already has its own CI").to_string());
    }
    if !lock.is_empty() && !dir.join(lock).exists() {
        return Some(super::po::tf(
            "the project has no {lock}, so it does not use the package manager the template's CI runs",
            &[("lock", lock)],
        ));
    }
    None
}

/// The only files a template writes when ADOPTING an existing project — never
/// its demo source (`src/`, `test/`, `README.md`, `package.json`/`go.mod`/...):
/// those are the template author's own example code, and dropping them next
/// to a real project would either collide with what is already there or sit
/// unused.
///
/// `Dockerfile`/`compose.yaml`/`.dockerignore` carry the one assumption this
/// whole mode has to make (the demo's file layout) — flagged by the warning
/// after generation, not hidden. A project that already has its own
/// `Dockerfile` keeps it (an existing file is never overwritten without
/// `--force`), and the adopted `compose.yaml` builds that one. `.env.tmpl`
/// comes along because the adopted `compose.yaml` reads `.env` (`env_file`):
/// without it the stack cannot start; it is rendered once, never over an
/// existing `.env`. The rest — CI/CD pipelines, SonarQube config,
/// git-flow/Conventional-Commits docs, commitlint config — are generic: they
/// describe the LANGUAGE's own build/test commands (already read from the
/// template's real `package.json`/`pyproject.toml`/etc., not invented), never a
/// source path specific to the demo app, so they carry no such risk and are
/// exactly as safe to hand to a real project as to a fresh one.
const ADOPT_FILES: [&str; 10] = [
    "Dockerfile",
    "compose.yaml",
    ".env.tmpl",
    ".dockerignore",
    ".github/workflows/ci.yml",
    ".gitlab-ci.yml",
    "sonar-project.properties",
    "CONTRIBUTING.md",
    "commitlint.config.js",
    ".github/dependabot.yml",
];

/// True when `dir` already has something in it. The signal for "this is a
/// real, already-existing project" is deliberately this generic (not
/// per-template evidence like `package.json`): it also covers `delonix init`
/// re-run a second time on its own output, which must not splat the demo
/// files back over edits the user has since made.
fn dir_has_content(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut it| it.next().is_some())
        .unwrap_or(false)
}

/// Generates a project from an embedded template. `show_next` prints the next
/// steps (build/apply/curl) — suppressed when `--up` will do them.
///
/// Switches to ADOPT mode when `o.dir` already has content that is not this
/// template's own earlier output: writes only [`ADOPT_FILES`] instead of the
/// full demo project, and warns that the Dockerfile's `COPY`/`CMD` assume the
/// demo's own file layout and need a look before `compose up` — never presented
/// as "ready", since the shape of the real project might not match what got
/// written. Over its own output it writes the same glue, and says so.
fn render_template(tname: &str, o: &InitOpts, show_next: bool) -> Result<()> {
    let plan = Plan::defaults(canonical_template(tname));
    render_planned(tname, o, show_next, false, &plan).map(|_| ())
}

/// [`render_template`] with the ports and certificate names already settled.
/// Returns where the certificate came from, for a template that serves TLS.
///
/// `up`: the project is brought up right after (`--up`). Then a compose.yaml
/// that differs from the template's is the project's own, edited on purpose,
/// and `--up` brings it up as it is — only a re-scaffold without `--up` is
/// refused over it (see [`refuse_foreign_project`]).
fn render_planned(
    tname: &str,
    o: &InitOpts,
    show_next: bool,
    up: bool,
    plan: &Plan,
) -> Result<Option<CertSource>> {
    let tname = canonical_template(tname);
    if tname == "list" {
        println!(
            "{}: {}",
            super::po::t("available templates"),
            template_names().join(", ")
        );
        return Ok(None);
    }
    let files = TEMPLATES
        .iter()
        .find(|(n, _)| *n == tname)
        .map(|(_, f)| *f)
        .ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "template '{tname}' does not exist — available: {available}",
                &[
                    ("tname", tname),
                    ("available", &template_names().join(", ")),
                ],
            ))
        })?;
    // Everything substituted is checked BEFORE the first file is written:
    // a refusal after half the project exists would be the misleading partial
    // output the checks are here to prevent.
    check_project_name(&o.name)?;
    let module = python_module(&o.name);
    let meta = template_meta(tname);
    let version = resolve_version(
        tname,
        o.template_version.as_deref(),
        meta.version,
        meta.versions,
    )?;
    // #1119: a directory that holds this template's own earlier output is the
    // same project, not a foreign one to adopt — a file that only the full
    // scaffold writes (adoption never does) is there, byte for byte. Either way
    // only the glue is written again: the example code is never put back over
    // what the user has since changed or removed.
    let existing = dir_has_content(&o.dir);
    let own = existing
        && files
            .iter()
            .filter(|(rel, _, _)| !ADOPT_FILES.contains(rel))
            .any(|(rel, content, _)| {
                std::fs::read_to_string(o.dir.join(subst(rel, o, &module, plan, version)))
                    .is_ok_and(|disk| disk == subst(content, o, &module, plan, version))
            });
    let adopt = existing && !own;
    let ci_skip = if adopt {
        adopt_ci_skip_reason(&o.dir, meta.lock)
    } else {
        None
    };
    let all_outputs: Vec<(PathBuf, String, bool)> = files
        .iter()
        .filter(|(rel, _, _)| !existing || ADOPT_FILES.contains(rel))
        .filter(|(rel, _, _)| ci_skip.is_none() || !CI_FILES.contains(rel))
        .map(|(rel, content, exec)| {
            (
                o.dir.join(subst(rel, o, &module, plan, version)),
                subst(content, o, &module, plan, version),
                *exec,
            )
        })
        .collect();
    // `.env.tmpl` is not written as-is: it is the SOURCE of the project's
    // `.env`, rendered once with fresh random secrets (`__SECRET_<NAME>__`),
    // written 0600, and never overwritten. Everything else is a plain write.
    let is_env_tmpl = |dest: &Path| dest.file_name().and_then(|s| s.to_str()) == Some(".env.tmpl");
    let (env_tmpl, outputs): (Vec<_>, Vec<_>) = all_outputs
        .into_iter()
        .partition(|(dest, _, _)| is_env_tmpl(dest));
    // Every destination is checked before the first write, so a refusal
    // leaves the directory exactly as it was.
    for (dest, _, _) in &outputs {
        refuse_symlinks(&o.dir, dest)?;
    }
    match refuse_foreign_project(&outputs, tname, &o.dir, o.force) {
        Err(_) if up => super::output::warn(&super::po::tf(
            "compose.yaml in {dir} is not the one the '{tname}' template writes — \
             --up brings up the project's own, as it is",
            &[("dir", &o.dir.display().to_string()), ("tname", tname)],
        )),
        r => r?,
    }
    std::fs::create_dir_all(&o.dir)?;
    // One line for the files, not one per file: a template writes about seventy,
    // and the list buried the phases that follow (the lockfile, git, the build).
    // `DELONIX_VERBOSE=1` still lists them. A file that was SKIPPED is always
    // named: that one is an exception the reader has to see.
    let list_files = super::output::is_verbose();
    let started = std::time::Instant::now();
    let mut n = 0;
    for (dest, content, exec) in &outputs {
        n += usize::from(write_file_at(
            &o.dir, dest, content, o.force, *exec, list_files,
        )?);
    }
    for (_, content, _) in &env_tmpl {
        n += usize::from(write_env_file(&o.dir, content)?);
    }
    if n > 0 {
        super::output::done_line(
            &super::po::tf("Project files: {n} written", &[("n", &n.to_string())]),
            "📝",
            started.elapsed(),
        );
    }
    if let Some(why) = &ci_skip {
        super::output::warn(&super::po::tf(
            "CI files not written: {why}",
            &[("why", why)],
        ));
    }
    // compose.yaml mounts `./tls`, so the certificate has to exist before the
    // first `compose up` — with or without `--up`.
    let cert = match plan.tls_port {
        Some(_) => {
            // `tls_key_mode=0644` (octal) for a template whose container reads the
            // key as a non-root user; absent → 0600, the private-key default.
            let key_mode = meta_kv(tname, "tls_key_mode")
                .and_then(|m| u32::from_str_radix(m.trim_start_matches("0o"), 8).ok())
                .unwrap_or(0o600);
            let source = ensure_tls(&o.dir, &plan.hosts, key_mode)?;
            eprintln!("  {}", cert_line(source, &plan.hosts));
            Some(source)
        }
        None => None,
    };
    if n == 0 {
        eprintln!("{}", already_complete_line(&o.dir, "init"));
        return Ok(cert);
    }
    // The project is complete here: a repository with everything in it is the
    // starting point, not a chore. Adoption is left alone — that project has
    // its own history — and so is a re-run over our own output, which has one.
    if !existing {
        // Produce the dependency lock against the version just written, BEFORE
        // the first commit, so it lands in it (the generated project's own code
        // is scaffolded, not adopted, so this is ours to add).
        let mut p = super::output::Progress::new();
        generate_lockfile(tname, &o.dir, &mut p);
        format_sources(tname, &o.dir, &mut p);
        p.step(super::po::t("Git repository (main + develop)"), "🌱");
        match git_init(&o.dir) {
            None => p.ok(),
            Some(why) => {
                p.fail();
                super::output::warn(&why);
            }
        }
    }
    if adopt {
        println!(
            "{}",
            super::po::tf(
                "adopted '{name}' ({tname}) in {dir} — only build/CI glue was written \
                 (Dockerfile, compose.yaml, CI/CD, SonarQube, CONTRIBUTING.md), the project's \
                 own code was left untouched.",
                &[
                    ("name", &o.name),
                    ("tname", tname),
                    ("dir", &shown_dir(&o.dir))
                ],
            )
        );
        super::output::warn(super::po::t(
            "the Dockerfile's COPY/CMD and compose.yaml assume the demo project's own file \
             layout — review them against this project's actual structure before `compose up`",
        ));
        if !env_tmpl.is_empty() && !gitignore_covers_env(&o.dir) {
            // Doing it beats saying it. The warning that stood here left a 0600 `.env`
            // of generated passwords untracked in a repository whose `.gitignore` did
            // not cover it, and `git add -A && git commit` is the next thing anyone
            // types. We are already writing files into this project; one more line in
            // its `.gitignore` is the same kind of change, and it is the only one that
            // actually closes the hole.
            match ignore_env(&o.dir) {
                Ok(path) => println!(
                    "{}",
                    super::po::tf(
                        "  .env added to {path}: it holds generated passwords, and this \
                         project did not keep it out of git",
                        &[("path", &path)],
                    )
                ),
                Err(e) => super::output::warn(&super::po::tf(
                    ".env holds generated passwords and this project's .gitignore does \
                     not list it ({err}) — add `.env` to .gitignore before the next commit",
                    &[("err", &e.to_string())],
                )),
            }
        }
    } else if own {
        println!(
            "{}",
            super::po::tf(
                "'{name}' ({tname}) in {dir} is the project this template generated — \
                 {n} missing file(s) written again, the rest left as it is.",
                &[
                    ("name", &o.name),
                    ("tname", tname),
                    ("dir", &o.dir.display().to_string()),
                    ("n", &n.to_string())
                ],
            )
        );
    } else {
        println!(
            "{}",
            super::po::tf(
                "done. Project '{name}' ({tname}) in {dir}.",
                &[
                    ("name", &o.name),
                    ("tname", tname),
                    ("dir", &o.dir.display().to_string())
                ],
            )
        );
    }
    if show_next {
        let cd = if o.dir == Path::new(".") {
            String::new()
        } else {
            format!("cd {} && ", o.dir.display())
        };
        println!("{}", template_next_steps(tname, plan, &cd, &o.name));
    }
    Ok(cert)
}

/// The commands printed after a template is generated without `--up`: bring
/// the stack up from compose.yaml with Delonix — or the same file with
/// Docker/Podman — and ask the health path. Pure, so the promise is testable.
///
/// A template that ships a Helm chart gets a fourth line, for the other place
/// its project can run: `app deploy` builds the production image, puts it in a
/// cluster (creating one if none answers) and prints a public URL. Printed
/// here because this block is the one a first-time user reads, and until it
/// said so the command existed and nothing pointed at it.
fn template_next_steps(tname: &str, plan: &Plan, cd: &str, name: &str) -> String {
    let mut out = super::po::tf(
        "  {cd}delonix compose up                # builds and starts the stack (compose.yaml)\n  \
         {cd}docker compose up -d --build      # …or the same file with Docker/Podman\n  \
         {cd}curl {url}",
        &[("cd", cd), ("url", &health_url(tname, plan, "-k "))],
    );
    // ADR-0127 D5: every template deploys on this node; one with a chart
    // also into Kubernetes, through the environments of its cluster.yaml.
    out.push('\n');
    out.push_str(&super::po::tf(
        "  {cd}delonix app deploy --name {name}   # on this node, with a public URL",
        &[("cd", cd), ("name", name)],
    ));
    if template_ships_a_chart(tname) {
        out.push('\n');
        out.push_str(&super::po::tf(
            "  {cd}delonix app deploy --name {name} -e staging   # …or into Kubernetes (cluster.yaml)",
            &[("cd", cd), ("name", name)],
        ));
    }
    out
}

/// Does this template carry its own Helm chart — the thing `app deploy`
/// installs? Read from the embedded template and not from a list, so a
/// template that gains (or loses) a chart needs no second edit here.
fn template_ships_a_chart(tname: &str) -> bool {
    TEMPLATES
        .iter()
        .find(|(n, _)| *n == canonical_template(tname))
        .is_some_and(|(_, files)| {
            files
                .iter()
                .any(|(rel, _, _)| *rel == "deploy/helm/__NAME__/Chart.yaml")
        })
}

/// Where the template's health path answers on this machine: plain HTTP on
/// the service port, or HTTPS on the TLS port for a template that serves TLS
/// itself on its one port (`tls_redirect=no` — nothing listens in plain text).
/// `prefix` goes before the URL in the HTTPS case (`-k ` for a `curl` line).
fn health_url(tname: &str, plan: &Plan, prefix: &str) -> String {
    let health = template_meta(tname).health;
    match &plan.tls_port {
        Some(tls) if meta_kv(tname, "tls_redirect") == Some("no") => {
            format!("{prefix}https://localhost:{tls}{health}")
        }
        _ => format!("localhost:{}{health}", plan.port),
    }
}

/// Whether `<dir>/.gitignore` keeps `.env` out of git — the file an adopted
/// project's `compose.yaml` reads its passwords from. A line-level reading of
/// the patterns that cover a top-level `.env`; anything subtler (a negation, a
/// nested `.gitignore`) answers `false`, which only costs a warning.
fn gitignore_covers_env(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(".gitignore"))
        .map(|text| {
            text.lines()
                .map(str::trim)
                .any(|l| matches!(l, ".env" | "/.env" | ".env*" | "/.env*" | "*.env"))
        })
        .unwrap_or(false)
}

/// The project directory as a SENTENCE names it. `delonix init .` printed
/// "done. Full project in .." — the `.` plus the sentence's own full stop, which
/// reads as the parent directory, on the last line a first-time user sees. The
/// directory exists by the time this runs, so it can be resolved; if it cannot,
/// the path as given is still better than nothing.
fn shown_dir(dir: &Path) -> String {
    std::fs::canonicalize(dir)
        .unwrap_or_else(|_| dir.to_path_buf())
        .display()
        .to_string()
}

/// Appends `.env` to the adopted project's `.gitignore`, creating the file when it has
/// none, and answers the path written. Never rewrites a line that is already there —
/// the caller only calls this when [`gitignore_covers_env`] said no — and keeps the
/// existing content byte for byte, adding the newline the file may be missing.
fn ignore_env(dir: &Path) -> std::io::Result<String> {
    let path = dir.join(".gitignore");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut out = existing.clone();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str("# Generated by `delonix init`: holds this stack's passwords.\n.env\n");
    std::fs::write(&path, out)?;
    Ok(path.display().to_string())
}

/// Writes a file, refusing to destroy work without `--force`.
fn write_file(path: &Path, content: &str, force: bool) -> Result<bool> {
    let root = path.parent().unwrap_or(Path::new("."));
    write_file_mode(root, path, content, force, false)
}

/// Refuses a destination reached through a symlink: in an adopted directory a
/// `.github` or `Delonixfile` that is a link would otherwise send the write
/// somewhere outside the project — `Path::exists` follows links, and a
/// dangling one even reads as "absent, go ahead".
fn refuse_symlinks(root: &Path, path: &Path) -> Result<()> {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(Error::Invalid(super::po::tf(
                "{path} is a symbolic link — refusing to write through it",
                &[("path", &cur.display().to_string())],
            )));
        }
    }
    Ok(())
}

/// [`write_file`] inside the project root `root`, never through a symlink,
/// with the executable bit when the template file had it.
fn write_file_mode(
    root: &Path,
    path: &Path,
    content: &str,
    force: bool,
    exec: bool,
) -> Result<bool> {
    write_file_at(root, path, content, force, exec, true)
}

/// [`write_file_mode`], with the `created:` line only when `announce`: a
/// template prints one summary line for all its files instead.
fn write_file_at(
    root: &Path,
    path: &Path,
    content: &str,
    force: bool,
    exec: bool,
    announce: bool,
) -> Result<bool> {
    refuse_symlinks(root, path)?;
    if path.exists() && !force {
        eprintln!(
            "{}",
            super::po::tf(
                "  already exists, skipped: {path}  (use --force to overwrite)",
                &[("path", &path.display().to_string())],
            )
        );
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, content).map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf("writing {path}", &[("path", &path.display().to_string())])
        ))
    })?;
    if exec {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    if announce {
        eprintln!(
            "{}",
            super::po::tf(
                "  created: {path}",
                &[("path", &path.display().to_string())]
            )
        );
    }
    Ok(true)
}

/// Is stdin an interactive terminal? (menu/questions only make sense on a TTY).
fn stdin_is_tty() -> bool {
    // SAFETY: `isatty` takes an integer fd and has no preconditions.
    unsafe { libc::isatty(0) == 1 }
}

/// Numbered menu of the templates + the "generic" option. `Some(name)` =
/// template; `None` = generic scaffold. Reprompts on invalid input; accepts a
/// number or a name.
fn choose_template_interactive() -> Result<Option<String>> {
    use std::io::Write;
    let names = template_names();
    eprintln!("\nChoose a template (Enter for the generic scaffold):");
    for (i, n) in names.iter().enumerate() {
        eprintln!("  {}) {}", i + 1, n);
    }
    eprintln!(
        "  {}) generic — Delonixfile + manifest, no app code",
        names.len() + 1
    );
    loop {
        eprint!("> ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
            return Ok(None);
        }
        let s = line.trim();
        if s.is_empty() {
            return Ok(None);
        }
        if let Ok(k) = s.parse::<usize>() {
            if (1..=names.len()).contains(&k) {
                return Ok(Some(names[k - 1].to_string()));
            }
            if k == names.len() + 1 {
                return Ok(None);
            }
        } else if names.contains(&canonical_template(s)) {
            return Ok(Some(canonical_template(s).to_string()));
        }
        eprintln!("invalid — pick 1..{}", names.len() + 1);
    }
}

/// Yes/no question. On non-TTY it returns the default (without blocking scripts).
fn prompt_yes(question: &str, default_yes: bool) -> bool {
    use std::io::Write;
    if !stdin_is_tty() {
        return default_yes;
    }
    eprint!(
        "{question} {} ",
        if default_yes { "[Y/n]" } else { "[y/N]" }
    );
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
        return default_yes;
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "" => default_yes,
        "y" | "yes" | "s" | "sim" => true,
        _ => false,
    }
}

/// One line saying where the certificate came from and what that means for a
/// browser — said at generation, and again when the project is up.
fn cert_line(source: CertSource, hosts: &[String]) -> String {
    let names = hosts.join(", ");
    match source {
        CertSource::Mkcert => super::po::tf(
            "certificate: ./tls, issued by this machine's mkcert CA for {names} — browsers here trust it once `mkcert -install` has been run",
            &[("names", &names)],
        ),
        CertSource::SelfSigned => super::po::tf(
            "certificate: ./tls, self-signed for {names} — HTTPS works and browsers will warn; install mkcert and run `sh scripts/tls.sh` for one this machine trusts",
            &[("names", &names)],
        ),
        CertSource::Kept => super::po::t("certificate: ./tls already had one — kept as it is").to_string(),
    }
}

/// What `--up` prints once the project answers: where to open it, what the
/// certificate is, the credentials when the template declares any, and the
/// commands that come next. Pure, so the promise is testable.
fn up_summary(
    tname: &str,
    name: &str,
    dir: &Path,
    plan: &Plan,
    cert: Option<CertSource>,
) -> Vec<String> {
    let health = template_meta(tname).health;
    let port = plan.port.as_str();
    let open = meta_kv(tname, "open").unwrap_or(health);
    // A reverse-proxy template (nginx/httpd/haproxy) also serves plain HTTP on
    // `port` and redirects it to HTTPS; a template that declares `tls_redirect=no`
    // (an application serving TLS itself on the one port) does not, so the
    // redirect line — and the plain-HTTP health URL below — would be a false
    // promise for it.
    let redirects_http = meta_kv(tname, "tls_redirect") != Some("no");
    let mut out = vec![format!(
        "✨ {}",
        super::po::tf("{name} is UP", &[("name", name)])
    )];
    match &plan.tls_port {
        Some(tls) => {
            out.push(format!("   open:    https://localhost:{tls}{open}"));
            if redirects_http {
                out.push(format!(
                    "            {}",
                    super::po::tf("http://localhost:{port} redirects there", &[("port", port)])
                ));
            }
        }
        None => out.push(format!("   open:    http://localhost:{port}{open}")),
    }
    if let Some(source) = cert {
        out.push(format!("   {}", cert_line(source, &plan.hosts)));
    }
    if let (Some(login), Some(password)) = (meta_kv(tname, "login"), meta_kv(tname, "password")) {
        out.push(format!("   user:    {login}"));
        out.push(format!("   pass:    {password}"));
        out.push(format!(
            "            {}",
            super::po::t("these are the image's factory credentials — change them before anyone else can reach the port (see README.md)")
        ));
    }
    match &plan.tls_port {
        Some(tls) if !redirects_http => {
            out.push(format!("   health:  https://localhost:{tls}{health}"));
        }
        _ => out.push(format!("   health:  http://localhost:{port}{health}")),
    }
    out.push(format!("   logs:    delonix container logs -f {name}"));
    out.push(format!(
        "   stop:    delonix compose down -f {}   {}",
        dir.join("compose.yaml").display(),
        super::po::t("(named volumes are kept; -v deletes them too)")
    ));
    out
}

/// Seconds `--up` waits for the health path: the template's `wait=`, or 120.
fn wait_secs(tname: &str) -> u64 {
    template_meta(tname).wait_secs
}

/// Makes the generated project a git repository, on `main`, with everything
/// it was just given in one commit — so the next step is `git remote add
/// <name> <url> && git push <name> main` and not four commands of setup.
///
/// Four things it refuses to do, each because doing it would be worse:
///
///  * **inside an existing work tree** (a monorepo subdirectory) it does
///    nothing: a nested repository there is a trap that only shows up when
///    someone pushes and the files are not in it;
///  * **over an existing `.git`** it does nothing — that repository is the
///    project's history, not ours to add to;
///  * **without `git` on the PATH** it says so and carries on; a scaffold is
///    not the place to fail for a tool the project does not need to build;
///  * **without an author configured** it leaves the files STAGED and prints
///    the two `git config` lines, instead of inventing a name and an address
///    that would end up in the history of every project generated here.
///
/// `--initial-branch` needs git 2.28; older git gets the same result from
/// `symbolic-ref`, which has always existed.
/// The branches a generated repository is born with: `main` — checked out, the
/// release line — and `develop`, the integration line its own `CONTRIBUTING.md`
/// documents. Named once so a document that cites a base branch and a generator
/// that does not create it cannot both ship (#1105).
const GENERATED_BRANCHES: [&str; 2] = ["main", "develop"];

fn git_init(dir: &Path) -> Option<String> {
    let [release_line, integration_line] = GENERATED_BRANCHES;
    use std::process::{Command, Stdio};
    let git = |args: &[&str]| -> Option<std::process::Output> {
        Command::new("git")
            .args(["-C", &dir.display().to_string()])
            .args(args)
            .output()
            .ok()
    };
    // A `git` that fails to START and one that starts and exits non-zero are
    // both unusable, and only the first is an `Err`: the status is read too,
    // because the probe has to answer "git works", not "git launches".
    let usable = Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|st| st.success());
    if !usable {
        return Some(
            super::po::t("git does not work here, so the project is not a repository yet").into(),
        );
    }
    if dir.join(".git").exists() {
        return None;
    }
    // Already inside someone else's work tree: a nested repository here is a
    // trap, and `git rev-parse` is the only honest way to ask.
    if git(&["rev-parse", "--is-inside-work-tree"]).is_some_and(|o| o.status.success()) {
        return Some(
            super::po::t(
                "this directory is already inside a git repository — not creating one inside it",
            )
            .into(),
        );
    }
    let ok = git(&["init", &format!("--initial-branch={release_line}")])
        .is_some_and(|o| o.status.success())
        || (git(&["init"]).is_some_and(|o| o.status.success())
            && git(&[
                "symbolic-ref",
                "HEAD",
                &format!("refs/heads/{release_line}"),
            ])
            .is_some_and(|o| o.status.success()));
    if !ok {
        return Some(
            super::po::t("`git init` failed, so the project is not a repository yet").into(),
        );
    }
    if !git(&["add", "-A"]).is_some_and(|o| o.status.success()) {
        return Some(super::po::t("the files could not be staged").into());
    }
    let Some(out) = git(&["commit", "-m", "chore: scaffold"]) else {
        return Some(super::po::t("the commit could not be run").into());
    };
    if out.status.success() {
        // The `develop` line the project's own CONTRIBUTING.md documents.
        //
        // Twelve of the thirteen templates ship a CONTRIBUTING.md whose
        // branching model names `develop` as the integration branch, and whose
        // first command is literally `git checkout -b feature/my-thing
        // develop`. The generator created `main` only, so that command answered
        // `fatal: 'develop' is not a commit` (rc=128) in a repository one
        // minute old: a promise the generated project could not keep, with
        // exit 0 (owner decision, 2026-12-04 — the generator creates it).
        //
        // It has to come AFTER the first commit: `git branch` on an unborn HEAD
        // fails, there being no commit to point at. HEAD stays on `main` — the
        // default branch a first `git push -u origin main` expects; `develop`
        // exists beside it, which is all the documented flow needs.
        //
        // A failure here is NOT fatal and NOT silent: the repository and its
        // commit are real and useful without the second branch, so it is
        // reported as a warning naming the one command that completes it.
        if !git(&["branch", integration_line]).is_some_and(|o| o.status.success()) {
            return Some(
                super::po::t(
                    "git repository created on `main` with the first commit, but the `develop` \
                     branch that CONTRIBUTING.md documents could not be created:\n\
                     \x20 git branch develop",
                )
                .into(),
            );
        }
        return None;
    }
    // A commit fails for more than a missing author: a signing key that is not
    // there, a `commit-msg` hook inherited from `init.templateDir`, a
    // read-only object store. Blaming the author names a cause nobody verified
    // and hands over two commands that fix none of those — the same family as
    // «the ENOENT of a `Command::status()` is not a missing file». So the
    // author is named only when it really is absent; otherwise git's own words
    // are quoted, because they are the ones that say what happened.
    let has =
        |k: &str| git(&["config", k]).is_some_and(|o| o.status.success() && !o.stdout.is_empty());
    if !has("user.email") || !has("user.name") {
        return Some(
            super::po::t(
                "git repository created on `main` and everything staged, but the commit needs an author:\n\
                 \x20 git config user.name  \"Your Name\"\n\
                 \x20 git config user.email you@example.com\n\
                 \x20 git commit -m \"chore: scaffold\"",
            )
            .into(),
        );
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let why = err
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    Some(super::po::tf(
        "git repository created on `main` and everything staged, but the commit failed: {why}",
        &[("why", why)],
    ))
}

/// The file that decides what gets STARTED here: the `compose.yaml` that
/// `compose up` reads. Config and code are deliberately not in this set — a
/// hand-edited `nginx.conf` is the normal state of a generated project and
/// must never stop anything — and neither is the `Dockerfile`: a project that
/// is being adopted keeps its own (it is never overwritten), and what it
/// builds is the project's business; which stack comes up is decided by
/// compose.yaml.
fn is_build_glue(dest: &Path) -> bool {
    dest.file_name().and_then(|n| n.to_str()) == Some("compose.yaml")
}

/// The `FROM`s of a Dockerfile, in order — what identifies the project a
/// recipe builds, independently of ports, names and comments.
///
/// Compared as BYTES and never as `&l[..5]`: a Dockerfile is someone else's
/// file and a line may well start with a multi-byte character (a comment such
/// as `# nginx — …`), where slicing by byte index panics mid-character.
fn from_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| {
            let b = l.as_bytes();
            b.len() > 5 && b[..5].eq_ignore_ascii_case(b"from ")
        })
        .map(String::from)
        .collect()
}

/// The images a compose file RUNS as they are, `image: <ref>` per service in
/// file order: a service that also has `build:` is left out, because its
/// `image:` is only the tag the build gets (`<name>:dev`) — what it is made of
/// is in the Dockerfile's [`from_lines`]. A file that does not parse as a
/// compose file says nothing.
fn compose_images(text: &str) -> Vec<String> {
    let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(text) else {
        return Vec::new();
    };
    let Some(services) = doc.get("services").and_then(|s| s.as_mapping()) else {
        return Vec::new();
    };
    services
        .values()
        .filter(|svc| svc.get("build").is_none())
        .filter_map(|svc| svc.get("image").and_then(|i| i.as_str()))
        .map(|i| format!("image: {i}"))
        .collect()
}

/// Refuses when the glue already on disk is not the glue this command would
/// write. Measured in production: `delonix init -t odoo <dir>` over a
/// directory already holding an nginx project wrote nothing, printed
/// "nothing to do (everything already existed)" — and then `--up` went on to
/// build and start the NGINX project, waiting for odoo's health path on
/// odoo's port. The command reported success for something it had not done.
///
/// Scoped to [`is_build_glue`] so that editing the generated config, or the
/// adopted project's own code, never trips it; and skipped under `--force`,
/// which is the answer to this refusal. A re-run with the SAME template and
/// the SAME flags renders byte-identical glue and goes through untouched —
/// that is the idempotent second `--up`, which has to keep working.
fn refuse_foreign_project(
    outputs: &[(PathBuf, String, bool)],
    tname: &str,
    dir: &Path,
    force: bool,
) -> Result<()> {
    if force {
        return Ok(());
    }
    for (dest, content, _) in outputs {
        if !is_build_glue(dest) {
            continue;
        }
        // Absent → it is about to be written; there is nothing to conflict with.
        let Ok(on_disk) = std::fs::read_to_string(dest) else {
            continue;
        };
        if on_disk == *content {
            continue;
        }
        // What each side runs or builds: the images compose.yaml runs as they
        // are and the `FROM`s of the Dockerfile beside it (on disk, and the one
        // the template would write). What both sides share — the same
        // database, the same SonarQube — says nothing and is dropped.
        let sibling = dest.with_file_name("Dockerfile");
        let disk_df = std::fs::read_to_string(&sibling).unwrap_or_default();
        let tpl_df = outputs
            .iter()
            .find(|(d, _, _)| *d == sibling)
            .map(|(_, c, _)| c.as_str())
            .unwrap_or("");
        let mut have = compose_images(&on_disk);
        have.extend(from_lines(&disk_df));
        let mut want = compose_images(content);
        want.extend(from_lines(tpl_df));
        let (have, want): (Vec<String>, Vec<String>) = (
            have.iter().filter(|l| !want.contains(l)).cloned().collect(),
            want.iter().filter(|l| !have.contains(l)).cloned().collect(),
        );
        let detail = if have.is_empty() || want.is_empty() {
            String::new()
        } else {
            super::po::tf(
                " (it declares `{have}`, the '{tname}' template declares `{want}`)",
                &[
                    ("have", &have.join(", ")),
                    ("tname", tname),
                    ("want", &want.join(", ")),
                ],
            )
        };
        return Err(Error::Conflict(super::po::tf(
            "{file} already in {dir} is not the one this command would write{detail} — \
             bring up what is there with `delonix compose up`, \
             pass --force to overwrite it with the '{tname}' template, or pick another directory",
            &[
                (
                    "file",
                    dest.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("compose.yaml"),
                ),
                ("dir", &dir.display().to_string()),
                ("detail", &detail),
                ("tname", tname),
            ],
        )));
    }
    Ok(())
}

/// Why a port below the host's threshold cannot be published here, and the two
/// ways out. Shares its shape with the engine's own refusal in
/// `cmd::container` — the same fact, said at the moment the flag is given
/// instead of after a whole image has been built for it.
///
/// The threshold is read through `cmd::system`'s reader and not a second one
/// of our own: two readers of the same sysctl are two numbers that can
/// disagree. Unreadable → the sentence is still true, it just loses the
/// number.
fn privileged_port_message(flag: &str, port: &str) -> String {
    let n: u32 = port.parse().unwrap_or(0);
    let have = match super::system::read_sysctl("net.ipv4.ip_unprivileged_port_start") {
        Some(v) => super::po::tf(" (this host starts at {start})", &[("start", &v)]),
        None => String::new(),
    };
    super::po::tf(
        "{flag} {port} needs privilege to bind on this host — rootless cannot publish \
         ports below net.ipv4.ip_unprivileged_port_start{have}\n\
         \n\
         fix it with ONE of these:\n\
         \x20 {flag} {alt}    # generate the project on an unprivileged port\n\
         \x20 curl -fsSL {url} | bash -s -- --low-ports    # or lower the threshold for good (host-wide)",
        &[
            ("flag", flag),
            ("port", port),
            ("have", &have),
            // 80 → 8080, 443 → 8443, 943 → 8943; always inside u16.
            ("alt", &(n + 8000).to_string()),
            (
                "url",
                "https://github.com/ngolacloud/delonix/\
                 releases/latest/download/install.sh",
            ),
        ],
    )
}

/// A port this project is about to publish that this host will not hand out:
/// one something else already holds, or one below the host's privileged-port
/// threshold. Said BEFORE the build, with the owner's name or the way out:
/// found only at `compose up`, it costs the whole build first.
fn refuse_unusable_ports(plan: &Plan, name: &str) -> Result<()> {
    // A port held by THIS project's own running container is not a conflict:
    // `--up` run a second time on a project that is already up has to reach
    // `compose up`, which leaves it running. Measured: it stopped here, naming the
    // project's own slirp as "another process".
    let own = |port: &str| -> Option<String> {
        let (_, store) = super::util::open_stores().ok()?;
        super::container::port_owner(&store, port).ok().flatten()
    };
    let is_ours = |owner: &str| owner == name || owner.starts_with(&format!("{name}-"));
    for (flag, port) in std::iter::once(("--port", &plan.port))
        .chain(plan.tls_port.iter().map(|t| ("--tls-port", t)))
    {
        let Ok(n) = port.parse::<u16>() else { continue };
        // Privilege first, and it is a different question from "taken": the
        // probe answers `true` for EADDRINUSE on purpose, so the two never
        // mask each other. `compose up` refuses this one too, but only after
        // the whole image has been built for a port it was never going to
        // publish.
        if !delonix_sdn::can_bind_host_port("127.0.0.1", n, delonix_sdn::Proto::Tcp) {
            return Err(Error::Invalid(privileged_port_message(flag, port)));
        }
        if !delonix_sdn::host_port_busy("127.0.0.1", n, delonix_sdn::Proto::Tcp) {
            continue;
        }
        let owner = match own(port) {
            Some(c) if is_ours(&c) => continue,
            Some(c) => super::po::tf("the delonix container {name}", &[("name", &c)]),
            None => delonix_sdn::host_port_owner_process(n)
                .unwrap_or_else(|| super::po::t("another process").to_string()),
        };
        return Err(Error::Invalid(super::po::tf(
            "port {port} is already in use on this host (by {owner}) — free it, or change the port in compose.yaml (and in the config that names it), then run `delonix compose up`",
            &[("port", port), ("owner", &owner)],
        )));
    }
    Ok(())
}

/// Brings the project's `compose.yaml` up and waits until healthy. A single
/// command until it is UP.
///
/// Goes through `delonix compose up` and NOT a hand-rolled `container run`:
/// compose.yaml is the actual declaration (network, volumes, the database and
/// the other services, `restart`/`healthcheck`/`depends_on`), the same file
/// the README tells the user to run with either engine, so `--up` brings up
/// exactly what `delonix compose up` or `docker compose up -d --build` would.
/// The `odoo` template is the sharpest example: Odoo will not boot without its
/// database, which compose starts first (`depends_on: service_healthy`).
///
/// **The build draws its own steps.** `compose up` inherits this terminal, so
/// every instruction of the Dockerfile (`RUN apk add …`, `RUN pnpm install`,
/// the packaging) opens and closes its own animated line — the build is where
/// the time goes, and a single spinner over it did not move for minutes.
fn build_and_up(
    tname: &str,
    name: &str,
    dir: &Path,
    plan: &Plan,
    cert: Option<CertSource>,
) -> Result<()> {
    let health = template_meta(tname).health;
    let port = plan.port.as_str();
    refuse_unusable_ports(plan, name)?;
    let exe = delonix_node::own_exe().map_err(|e| Error::Invalid(e.to_string()))?;
    eprintln!(
        "\n{}",
        super::po::tf("Bringing up {name} (compose.yaml) 🚀", &[("name", name)])
    );
    // `compose up` itself recreates a container whose image was rebuilt or
    // whose definition changed (#1118), so one run is the whole of it.
    compose_up(&exe, dir)?;

    let mut p = super::output::Progress::new();
    p.step("Waiting until healthy", "❤️ ");
    // #1117: a template that serves TLS itself on its one port (`tls_redirect=no`)
    // has nothing in plain text on `port` — it is asked on the TLS port, in TLS.
    match &plan.tls_port {
        Some(tls) if meta_kv(tname, "tls_redirect") == Some("no") => {
            wait_health(tls, health, true, wait_secs(tname))?
        }
        _ => wait_health(port, health, false, wait_secs(tname))?,
    }
    p.ok();
    drop(p);

    println!();
    for line in up_summary(tname, name, dir, plan, cert) {
        println!("{line}");
    }
    Ok(())
}

/// `delonix compose up -f compose.yaml` in `dir`, on this terminal: the build
/// and each service draw their own lines, and a failure is shown where it
/// happened.
fn compose_up(exe: &Path, dir: &Path) -> Result<()> {
    let status = std::process::Command::new(exe)
        .args(["compose", "up", "-d", "-f", "compose.yaml"])
        .current_dir(dir)
        .status()
        .map_err(|e| Error::Invalid(e.to_string()))?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Invalid(
            super::po::t("`delonix compose up` failed — the step that failed is shown above")
                .into(),
        ))
    }
}

/// True when `bin` is found on `$PATH` as a regular file.
fn tool_on_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|p| p.join(bin).is_file()))
        .unwrap_or(false)
}

/// Generate the dependency lockfile right after the project is written, so the
/// FIRST commit is reproducible and the template's CI — which requires the
/// lockfile committed — is green from the start.
///
/// A template parameterised by framework version (`-v`) cannot SHIP a static
/// lockfile: the resolution depends on the version just chosen, so one static
/// lock would be wrong for every other version and `--locked`/`--frozen` would
/// refuse it. The lock is therefore produced HERE, against the version that was
/// written, with the host toolchain.
///
/// Best-effort on purpose: no toolchain on PATH, or a resolver that cannot
/// reach the network, is a WARNING and never a failure — `delonix init` still
/// finishes, and the Dockerfile and CI already tell the user how to produce the
/// lock by hand. Skipped when the lockfile already exists (idempotent re-run).
///
/// Never in a unit test: there it ran the HOST's package manager against the
/// network for every rendered project (`pnpm install` per Node template), and
/// `pnpm` under Node 24 left a `node-compile-cache` in the test's `TMPDIR`,
/// which `tmp_roots_gate.py` reports as a leak. Which command each lock needs
/// is [`lock_command`], tested on its own.
fn generate_lockfile(tname: &str, dir: &Path, p: &mut super::output::Progress) {
    if cfg!(test) {
        return;
    }
    let Some(lock) = meta_kv(tname, "lock") else {
        return;
    };
    if lock.is_empty() || dir.join(lock).exists() {
        return;
    }
    // A lock name the generator does not know how to produce: leave it to
    // the Dockerfile/CI guidance rather than guess a command.
    let Some((bin, args)) = lock_command(lock) else {
        return;
    };
    let cmd = format!("{bin} {}", args.join(" "));
    if !tool_on_path(bin) {
        super::output::warn(&super::po::tf(
            "{bin} is not on PATH — skipping {lock}; run `{cmd}` in the project and commit {lock} for reproducible builds",
            &[("bin", bin), ("lock", lock), ("cmd", &cmd)],
        ));
        return;
    }
    p.step(
        &super::po::tf("{lock} ({cmd})", &[("lock", lock), ("cmd", &cmd)]),
        "🔒",
    );
    // Offline first: the resolver's local index is enough for a fresh
    // project's handful of well-known dependencies, and it answers in half a
    // second. The online resolution it replaces took 3.5 s with a warm index
    // and 10 s with a cold one (measured 2026-12-10, `-t rust`). Without a
    // local index, or when it lacks a version, the offline run fails and the
    // online one runs exactly as before. The versions it picks are the newest
    // the local index knows, which is the index the host's own builds use.
    let offline = offline_flag(lock).and_then(|flag| {
        std::process::Command::new(bin)
            .args(args)
            .arg(flag)
            .current_dir(dir)
            .output()
            .ok()
            .filter(|o| o.status.success() && dir.join(lock).exists())
    });
    let run = match offline {
        Some(o) => Ok(o),
        None => std::process::Command::new(bin)
            .args(args)
            .current_dir(dir)
            .output(),
    };
    match run {
        Ok(o) if o.status.success() && dir.join(lock).exists() => p.ok(),
        Ok(o) => {
            p.fail();
            super::output::warn(&super::po::tf(
            "could not generate {lock} (`{cmd}` failed) — run it in the project and commit {lock} for reproducible builds:\n{stderr}",
            &[
                ("lock", lock),
                ("cmd", &cmd),
                ("stderr", String::from_utf8_lossy(&o.stderr).trim()),
            ],
            ))
        }
        Err(e) => {
            p.fail();
            super::output::warn(&super::po::tf(
                "could not run `{cmd}` to generate {lock} ({err}) — run it by hand and commit {lock}",
                &[("cmd", &cmd), ("lock", lock), ("err", &e.to_string())],
            ))
        }
    }
}

/// The flag that makes `lock`'s resolver use only what is already on this
/// host, or `None` for one where that has not been measured. Only Cargo's is
/// listed: it is the one whose online resolution was measured as the slow part
/// of `init -t rust`.
fn offline_flag(lock: &str) -> Option<&'static str> {
    match lock {
        "Cargo.lock" => Some("--offline"),
        _ => None,
    }
}

/// Runs the project's own formatter over what was just generated, for a template whose
/// formatting CANNOT be decided in the template file.
///
/// Measured 2026-12-04: a generated `-t rust` project failed its own `make check` on
/// `cargo fmt --all --check`. Formatting the template's sources does not fix it, because
/// two of rustfmt's decisions depend on the PROJECT NAME: the crate's own `use
/// <name>::…` lines sort by that name among the other imports, and a `use <name>::m::{…}`
/// list wraps or does not depending on how long the name is. The template holds
/// `__MODULE__`; the user holds `their_project`. Only the generated tree can be
/// formatted correctly, so that is where it is done.
///
/// Best effort, and quiet about it: an unformatted project still builds, runs and
/// passes its tests, and `make fmt` fixes it — unlike a missing lockfile, which makes
/// the build irreproducible and therefore earns a warning.
fn format_sources(tname: &str, dir: &Path, p: &mut super::output::Progress) {
    if cfg!(test) {
        return;
    }
    let Some((bin, args)) = (match tname {
        "rust" => Some(("cargo", &["fmt"][..])),
        _ => None,
    }) else {
        return;
    };
    if !tool_on_path(bin) {
        return;
    }
    p.step(
        &super::po::tf(
            "Formatting ({bin} {args})",
            &[("bin", bin), ("args", &args.join(" "))],
        ),
        "✨",
    );
    let _ = std::process::Command::new(bin)
        .args(args)
        .current_dir(dir)
        .output();
    // Best effort, as the doc says: a formatter that failed leaves a project
    // that still builds, so the line closes either way.
    p.ok();
}

/// The command that produces lockfile `lock`, or `None` for one the generator
/// does not know.
fn lock_command(lock: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match lock {
        "uv.lock" => ("uv", &["lock"]),
        "pnpm-lock.yaml" => ("pnpm", &["install", "--lockfile-only", "--ignore-scripts"]),
        "Cargo.lock" => ("cargo", &["generate-lockfile"]),
        "composer.lock" => (
            "composer",
            &[
                "update",
                "--no-install",
                "--no-interaction",
                "--no-progress",
            ],
        ),
        _ => return None,
    })
}

/// Waits for `health` to answer 200, up to `secs`.
///
/// A ceiling, not a delay: a healthy app answers as soon as it is up. It was
/// 40s, and measured on a loaded host (load ~30) Odoo 20 took ~85s from its
/// first log line to serving HTTP — `--up` reported a failure on a stack that
/// came up on its own a minute later. A template that needs longer says so
/// with `wait=` in its `template.meta`.
fn wait_health(port: &str, health: &str, tls: bool, secs: u64) -> Result<()> {
    for _ in 0..secs * 2 {
        if http_ok(port, health, tls) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err(Error::Invalid(super::po::tf(
        "the container started but did not become healthy in {secs}s — see `delonix container logs`",
        &[("secs", &secs.to_string())],
    )))
}

/// Minimal GET to `127.0.0.1:port` (HTTP/1.0, in TLS when `tls`); `true` if
/// the response is `200`.
fn http_ok(port: &str, path: &str, tls: bool) -> bool {
    use std::io::{Read, Write};
    let Ok(s) = std::net::TcpStream::connect(format!("127.0.0.1:{port}")) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(std::time::Duration::from_secs(2)));
    let mut stream: Box<dyn ReadWrite> = if tls {
        match any_cert_client(s) {
            Some(t) => Box::new(t),
            None => return false,
        }
    } else {
        Box::new(s)
    };
    let req = format!("GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 128];
    matches!(stream.read(&mut buf), Ok(n) if String::from_utf8_lossy(&buf[..n]).contains(" 200 "))
}

trait ReadWrite: std::io::Read + std::io::Write {}
impl<T: std::io::Read + std::io::Write> ReadWrite for T {}

/// A TLS client over `tcp` that accepts any certificate. It only ever asks
/// 127.0.0.1 for the health path of the project `init` just brought up — whose
/// certificate `init` made itself, or mkcert's — and sends nothing secret:
/// whether the chain verifies is not the question the wait asks.
fn any_cert_client(
    tcp: std::net::TcpStream,
) -> Option<
    tokio_rustls::rustls::StreamOwned<tokio_rustls::rustls::ClientConnection, std::net::TcpStream>,
> {
    use std::sync::Arc;
    use tokio_rustls::rustls::{self, client::danger, crypto, pki_types};
    #[derive(Debug)]
    struct AnyCert(Arc<crypto::CryptoProvider>);
    impl danger::ServerCertVerifier for AnyCert {
        fn verify_server_cert(
            &self,
            _: &pki_types::CertificateDer<'_>,
            _: &[pki_types::CertificateDer<'_>],
            _: &pki_types::ServerName<'_>,
            _: &[u8],
            _: pki_types::UnixTime,
        ) -> std::result::Result<danger::ServerCertVerified, rustls::Error> {
            Ok(danger::ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            m: &[u8],
            c: &pki_types::CertificateDer<'_>,
            d: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<danger::HandshakeSignatureValid, rustls::Error> {
            crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
        }
        fn verify_tls13_signature(
            &self,
            m: &[u8],
            c: &pki_types::CertificateDer<'_>,
            d: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<danger::HandshakeSignatureValid, rustls::Error> {
            crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }
    let provider = Arc::new(crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
        .with_no_client_auth();
    let name = pki_types::ServerName::try_from("localhost").ok()?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).ok()?;
    Some(rustls::StreamOwned::new(conn, tcp))
}

pub(crate) fn init(target: Target, o: &InitOpts) -> Result<()> {
    // `--template list` only lists.
    if o.template.as_deref() == Some("list") {
        return render_template("list", o, false);
    }
    // No `--template` on an interactive TTY: open the menu. On non-TTY
    // (scripts/CI) it falls back to the generic scaffold, as always.
    // The template menu/flag is for CONTAINERIZED APPS (django/nginx/...): it
    // only makes sense in `container init`/`stack init`. In `vm init`/`cluster
    // init` the user wants the TARGET's scaffold — before this, picking a
    // template in `vm init` built and started a CONTAINER (seen live: gunicorn
    // running where a VM was expected).
    let templates_apply = matches!(target, Target::Container | Target::Stack);
    if !templates_apply && o.template.is_some() && o.template.as_deref() != Some("list") {
        return Err(delonix_model::Error::Invalid(
            super::po::t(
                "app templates scaffold containerized apps — use `delonix stack init --template <t>`; this command scaffolds a VM/cluster project",
            )
            .into(),
        ));
    }
    let chosen: Option<String> = match &o.template {
        Some(t) => Some(t.clone()),
        None if templates_apply && stdin_is_tty() => choose_template_interactive()?,
        None => None,
    };
    // Same non-negotiable as inside `render_template`: `-v` without a
    // template to apply it to (no `-t`, and none picked from the interactive
    // menu either) would otherwise be silently swallowed right here, never
    // reaching `resolve_version` at all.
    if chosen.is_none() && !o.edge.is_empty() {
        return Err(Error::Invalid(
            super::po::t(
                "--port/--tls-port/--hostname need a template to apply them to — pass -t/--template",
            )
            .into(),
        ));
    }
    if chosen.is_none() && o.template_version.is_some() {
        return Err(Error::Invalid(
            super::po::t(
                "-v/--template-version needs a template to apply it to — pass -t/--template",
            )
            .into(),
        ));
    }
    // The generic container/stack scaffold writes the name into a manifest and
    // an image tag too; a VM/cluster scaffold keeps its own naming rules.
    if templates_apply {
        check_project_name(&o.name)?;
    }
    // A template (via flag or menu) → complete project; optionally an animated
    // build+run (`--up`, or the interactive question).
    if let Some(t) = &chosen {
        let tname = canonical_template(t);
        if !TEMPLATES.iter().any(|(n, _)| *n == tname) {
            // Unknown name: let the renderer say so, with the list.
            return render_template(t, o, false);
        }
        // What only the person generating can decide is asked here, on a
        // terminal, before anything is written: a port that is taken, the
        // names the certificate must cover, whether to start it now.
        let interactive = stdin_is_tty();
        let plan = plan_for(tname, interactive, &o.edge)?;
        let do_up = o.up || (interactive && prompt_yes("Build and start it now?", true));
        let cert = render_planned(t, o, !do_up, do_up, &plan)?;
        if do_up {
            build_and_up(tname, &o.name, &o.dir, &plan, cert)?;
        }
        return Ok(());
    }
    std::fs::create_dir_all(&o.dir)?;
    let mut n = 0;
    match target {
        Target::Container => {
            n += usize::from(write_file(
                &o.dir.join("Delonixfile"),
                &delonixfile(o),
                o.force,
            )?);
            n += usize::from(write_file(
                &o.dir.join("delonix-manifest.yaml"),
                &manifest_container(o),
                o.force,
            )?);
        }
        Target::Vm => {
            n += usize::from(write_file(
                &o.dir.join("delonix-manifest.yaml"),
                &manifest_vm(o),
                o.force,
            )?);
        }
        Target::Cluster => {
            n += usize::from(write_file(
                &o.dir.join("cluster-kind.yaml"),
                &cluster_kind(o),
                o.force,
            )?);
            n += usize::from(write_file(
                &o.dir.join("cluster-vm.yaml"),
                &cluster_vm(o),
                o.force,
            )?);
            n += usize::from(write_file(
                &o.dir.join("cluster-ssh.yaml"),
                &cluster_ssh(o),
                o.force,
            )?);
        }
        Target::Stack => {
            n += usize::from(write_file(
                &o.dir.join("Delonixfile"),
                &delonixfile(o),
                o.force,
            )?);
            n += usize::from(write_file(
                &o.dir.join("delonix-manifest.yaml"),
                &manifest_stack(o),
                o.force,
            )?);
            n += usize::from(write_file(
                &o.dir.join("cluster-kind.yaml"),
                &cluster_kind(o),
                o.force,
            )?);
            n += usize::from(write_file(
                &o.dir.join(".dockerignore"),
                DOCKERIGNORE,
                o.force,
            )?);
            n += usize::from(write_file(&o.dir.join("README.md"), &readme(o), o.force)?);
        }
    }
    if n == 0 {
        eprintln!("{}", already_complete_line(&o.dir, target.init_command()));
        return Ok(());
    }
    // The generic scaffold writes the same kind of artefact as a template does
    // — a Delonixfile, a manifest, a README — so it becomes a repository for
    // the same reason. Leaving it out would be a difference nobody could
    // explain from the outside.
    if let Some(why) = git_init(&o.dir) {
        super::output::warn(&why);
    }
    println!("{}", next_steps(target, o));
    Ok(())
}

fn next_steps(target: Target, o: &InitOpts) -> String {
    let cd = if o.dir == Path::new(".") {
        String::new()
    } else {
        format!("cd {} && ", o.dir.display())
    };
    match target {
        Target::Container => super::po::tf(
            "done. Now:\n  {cd}delonix build -t {name}:dev .\n  {cd}delonix container apply",
            &[("cd", &cd), ("name", &o.name)],
        ),
        Target::Vm => super::po::tf("done. Now:\n  {cd}delonix stack apply", &[("cd", &cd)]),
        Target::Cluster => super::po::tf(
            "done. Now:\n  {cd}delonix cluster create --name {name}    # local, no manifest\n  (or edit cluster-vm.yaml / cluster-ssh.yaml for VMs / remote hosts)",
            &[("cd", &cd), ("name", &o.name)],
        ),
        Target::Stack => super::po::tf(
            "done. Full project in {dir}. Now:\n  \
             {cd}delonix build -t {name}:dev .        # builds the app's image\n  \
             {cd}delonix stack apply              # network + volume + DB + app, all up\n  \
             {cd}delonix container ls",
            &[
                ("dir", &shown_dir(&o.dir)),
                ("cd", &cd),
                ("name", &o.name),
            ],
        ),
    }
}

// ---------------------------------------------------------------- templates

fn delonixfile(o: &InitOpts) -> String {
    // When the person pins a base with `--image`, respect it verbatim in a
    // single stage (they chose the OS userland, shell included). With no
    // `--image`, the scaffold is distroless-by-default: a multi-stage build
    // whose RUNTIME stage is a distroless base (no shell, no package manager),
    // with a static `busybox` copied in only so the untouched skeleton still
    // serves out of the box. Delonix's third pillar beside rootless-first and
    // daemonless. The registry is resolved at generation time from
    // `DELONIX_DISTROLESS_REGISTRY` (default `gcr.io/distroless`).
    if let Some(base) = o.image.clone() {
        return format!(
            "# Delonixfile — mesma gramática do Dockerfile, com extensões Delonix.\n\
             # Constrói com:  delonix build -t {name}:dev .\n\
             #\n\
             # Base fixada com `--image`: build single-stage, com a userland que\n\
             # escolheste. Para a base distroless por omissão, gera sem `--image`.\n\
             FROM {base}\n\
             \n\
             WORKDIR /app\n\
             \n\
             # As dependências primeiro: esta camada só é reconstruída quando elas mudam.\n\
             # RUN apk add --no-cache python3\n\
             \n\
             COPY . /app\n\
             \n\
             # Extensões Delonix (aceites pelo parser; ver AGENTS.md):\n\
             #   CPUS 2\n\
             #   MEMORY 512M\n\
             #   HEALTHCHECK CMD wget -qO- http://localhost:8080/health || exit 1\n\
             \n\
             EXPOSE 8080\n\
             CMD [\"sh\", \"-c\", \"echo 'a servir na 8080'; while true; do sleep 3600; done\"]\n",
            name = o.name,
            base = base
        );
    }
    let registry = super::distroless::registry();
    format!(
        "# Delonixfile — mesma gramática do Dockerfile, com extensões Delonix.\n\
         # Constrói com:  delonix build -t {name}:dev .\n\
         #\n\
         # Distroless por omissão: a imagem final não traz shell, gestor de\n\
         # pacotes nem userland — só a tua aplicação. O `busybox` estático entra\n\
         # apenas para este esqueleto servir sem edições; substitui o CMD (e o\n\
         # stage `tools`) pelo teu binário/serviço. Registo distroless\n\
         # configurável com DELONIX_DISTROLESS_REGISTRY (omissão: gcr.io/distroless).\n\
         # Se a imagem distroless não existir no pull, o Delonix recorre à base\n\
         # convencional equivalente automaticamente.\n\
         FROM busybox:1.37-musl AS tools\n\
         \n\
         FROM {registry}/base-debian12:nonroot\n\
         WORKDIR /app\n\
         COPY --from=tools /bin/busybox /bin/busybox\n\
         COPY . /app\n\
         \n\
         # Extensões Delonix (aceites pelo parser; ver AGENTS.md):\n\
         #   CPUS 2\n\
         #   MEMORY 512M\n\
         \n\
         EXPOSE 8080\n\
         # uid:gid numérico — válido na imagem distroless E na base de recurso.\n\
         USER 65532:65532\n\
         HEALTHCHECK CMD [\"/bin/busybox\", \"wget\", \"-qO-\", \"http://127.0.0.1:8080/\"]\n\
         CMD [\"/bin/busybox\", \"httpd\", \"-f\", \"-v\", \"-p\", \"8080\", \"-h\", \"/app\"]\n",
        name = o.name,
        registry = registry
    )
}

fn manifest_container(o: &InitOpts) -> String {
    let img = o.image.clone().unwrap_or_else(|| format!("{}:dev", o.name));
    // COMPLETE template: the full `kind: Container` spec, with defaults and one
    // comment per field. Delete what you do not need — the parser accepts any
    // subset (only `image` is mandatory).
    CONTAINER_REFERENCE
        .replace("{name}", &o.name)
        .replace("{image}", &img)
}

/// Complete reference for `kind: Container` (all the fields that `apply` reads).
const CONTAINER_REFERENCE: &str = r#"# Apply with:  delonix container apply
apiVersion: delonix.io/v1
kind: Container
metadata:
  name: {name}
spec:
  image: {image}              # required — the only mandatory field
  # command + args override the image ENTRYPOINT/CMD (docker semantics):
  command: []                 # e.g. ["nginx", "-g", "daemon off;"]
  entrypoint: null            # override the image ENTRYPOINT ("" clears it)
  detach: true                # run in the background (a manifest is declarative)
  restart: always             # no | on-failure[:max] | always | unless-stopped
  # --- network ---
  network: host               # host | none | <a network created by `network create`>
  ports: []                   # ["8080:80"] — gives the container its own netns + slirp NAT
  networkAlias: []            # DNS aliases on the network
  knows: []                   # restrict name resolution to these containers (isolation)
  netBps: null                # egress rate limit (e.g. "10mbit"), only with a custom network
  netBurst: null              # burst for netBps
  # --- storage ---
  volumes: []                 # ["data:/var/lib", "/host/path:/inside:ro"]
  tmpfs: []                   # ["/scratch"]
  # --- resources (cgroup v2) ---
  memory: max                 # 64M | 2G | max (no cap)
  cpus: "1.0"                 # CPU cores
  cpuWeight: null             # relative CPU weight under contention (1-10000)
  cpuset: null                # pin to CPUs, e.g. "0-3"
  ioWeight: null              # relative I/O weight
  # --- env & secrets ---
  env: []                     # ["KEY=value"]
  envFile: []                 # ["./.env"]
  secret: []                  # vault secret names (see `delonix secret`); injected as env
  secretFiles: false          # true → secrets go to /run/secrets/<name> instead of env
  # --- security ---
  privileged: false           # all caps, seccomp off — trusted workloads only
  readOnly: false             # read-only rootfs (writes go to tmpfs/volumes)
  capAdd: []                  # ["NET_ADMIN"]
  capDrop: []                 # ["MKNOD"]
  securityOpt: []             # ["seccomp=unconfined", "apparmor=<profile>"]
  apparmor: null              # AppArmor profile
  selinux: null               # SELinux context
  userns: false               # force the subuid user namespace (default-on in rootless)
  hostPid: false              # share the host PID namespace
  hostIpc: false              # share the host IPC namespace
  detect: false               # seccomp in log mode — discover the syscalls a workload uses
  # --- devices & limits ---
  devices: []                 # ["/dev/fuse"]
  gpus: null                  # all | nvidia | dri
  ulimit: []                  # ["nofile=1024:2048"]
  sysctl: []                  # ["net.core.somaxconn=1024"]
  # --- misc ---
  labels: []                  # ["tier=frontend"]
  logDriver: null             # json | cri
"#;

fn manifest_vm(o: &InitOpts) -> String {
    let img = o
        .image
        .clone()
        .unwrap_or_else(|| DEFAULT_VM_IMAGE.to_string());
    VM_REFERENCE
        .replace("{name}", &o.name)
        .replace("{image}", &img)
}

/// Complete reference for `kind: VirtualMachine` (mirrors `delonix_vm::VmConfig`), plus the
/// two resources it needs around it.
///
/// **The Network is here because the VM already referenced it and nothing
/// created it.** Measured on a fresh `vm init`: the generated project failed its
/// own `delonix stack validate` with «Vm 'x' → network 'x-net' is not declared
/// nor does it exist». A scaffold whose first act is to produce something that
/// does not apply teaches the wrong thing about the tool.
///
/// **The Volume is declared and deliberately NOT attached**, and the comment on
/// it says why rather than leaving the reader to find out: `spec.volumes` needs
/// virtio-9p, which is libvirt only (the engine auto-selects it and refuses an
/// explicit `backend: cloud-hypervisor` beside volumes), while `network:` is the
/// rootless SDN, which only a Cloud Hypervisor VM joins — a libvirt domain lives
/// on the host's `virbr0`. Attaching both would generate a manifest that looks
/// right and silently drops one of them, which is the shape this engine spends
/// its time removing.
const VM_REFERENCE: &str = r#"# Apply with:  delonix stack apply   (the VM needs the Network below)
# The golden VM image is built once with:
#   delonix vm image build -t {image} --k8s-version 1.34
---
apiVersion: delonix.io/v1
kind: Network
metadata:
  name: {name}-net
spec:
  driver: bridge              # bridge | macvlan | ipvlan | overlay
  # subnet: 10.89.0.0/16      # optional — picked automatically when omitted
---
apiVersion: delonix.io/v1
kind: Volume
metadata:
  name: {name}-data
spec:
  driver: local               # local | nfs (for a NAS, use an `nfs:` block)
  # quota: 2g                 # hard cap as root, monitored in rootless
---
apiVersion: delonix.io/v1
kind: VirtualMachine
metadata:
  name: {name}
spec:
  disk: {image}               # required — base qcow2/raw (an overlay is made per VM)
  vcpus: 2
  memory: 2G                  # "2G" | "1024M" (a "…i" suffix is accepted, k8s-style)
  network: {name}-net         # the kind: Network above — the VM's tap joins it
  restart_policy: null        # no | on-failure | always
  # volumes:                  # NOT set together with `network:` above, and that
  #   - name: {name}-data     # is a real constraint, not caution: volumes need
  #     mountPath: /mnt/data  # virtio-9p (libvirt only), and a libvirt domain
  #     readOnly: false       # lives on virbr0, not on the rootless SDN that a
  #                           # kind: Network is. Pick one: keep `network:` for
  #                           # the SDN, or drop it and uncomment these for
  #                           # shared storage. `{name}-data` is declared above
  #                           # either way, and containers of this stack can use
  #                           # it with no such trade-off.
  # --- boot: firmware (cloud images) OR direct kernel ---
  firmware: null              # UEFI firmware path (typical for cloud images)
  kernel: null                # direct kernel boot (alternative to firmware)
  initrd: null                # initramfs for direct kernel boot
  cmdline: null               # kernel cmdline for direct boot
  # --- cloud-init ---
  seed: null                  # path to a prebuilt NoCloud ISO (hostname/ssh come from here)
                              # via manifest only a ready seed is accepted; use
                              # `delonix vm create --user-data …` to generate one.
  # --- performance / passthrough ---
  hugepages: false
  cpu_affinity: null          # pin vCPUs, e.g. "8-15"
  devices: []                 # VFIO PCI passthrough (sysfs paths)
  # --- hypervisor: omit the block and the engine picks one ---
  # provider:
  #   type: libvirt           # cloud-hypervisor | libvirt | proxmox
  net_mode: null              # libvirt only: user | nat | bridge
  bridge: null                # host bridge / libvirt network
"#;

fn manifest_stack(o: &InitOpts) -> String {
    let app = o.image.clone().unwrap_or_else(|| format!("{}:dev", o.name));
    // `kind: Application`, NOT `kind: Container`: the Container Kind is
    // `Form::Sunset(Application)`, so a project scaffolded on it printed
    // «`kind: Container` still works, but `kind: Application` is the way
    // forward» on its very first `stack apply` — the generator chose the
    // spelling and then the engine told the author off for it. An Application is
    // `Form::Sugar(Pod)` and lowers to one Pod per replica inside `stack apply`,
    // which is how this stays a stack manifest while naming the Kind the catalog
    // points at. The apiVersion is the per-Kind canonical one rather than the
    // shared legacy `delonix.io/v1`: the legacy form keeps loading by the
    // ADR-0020 promise and warns about nothing, but it is accepted for ANY Kind,
    // so it is the one spelling where a Kind/group mismatch cannot be caught.
    format!(
        "# Projecto completo: volume + BD + app. Aplica TUDO com:\n\
         #   delonix stack apply\n\
         #\n\
         # Ordem de aplicação (por dependência): Network -> Volume -> Image -> Vm -> Application.\n\
         # Semântica: \"garante presente\", idempotente por nome. Fail-fast SEM rollback:\n\
         # o que já foi aplicado antes de um erro FICA aplicado.\n\
         #\n\
         # PORQUÊ SEM `network:` E SEM `expose:` — não é esquecimento, é a opção\n\
         # mais simples para um scaffold que tem de funcionar à primeira:\n\
         #   Estes Pods ficam em `--net host` (o default) e falam entre si por\n\
         #   `127.0.0.1` — testado e funcional em rootless, sem nenhum passo extra\n\
         #   (`network create`).\n\
         #     * `network: <rede>` (isolamento + DNS por nome) TAMBÉM funciona em\n\
         #       rootless (re-exec `nsenter ... ip netns exec` para dentro da netns\n\
         #       do holder — ver AGENTS.md/`reexec_into_netns`). Troca para esta forma\n\
         #       quando precisares de isolamento real ou de vários stacks a partilhar\n\
         #       portas iguais; usa o NOME do Pod (não `127.0.0.1`) no\n\
         #       DATABASE_URL nesse caso.\n\
         #     * `expose:` dá ao Pod uma netns PRÓPRIA com slirp — óptimo para\n\
         #       expor ao mundo, mas o slirp corre com `--disable-host-loopback`, por\n\
         #       isso a app deixaria de alcançar a BD em `127.0.0.1` (usa `network:`\n\
         #       + o nome do Pod nesse caso também).\n\
         apiVersion: storage.delonix.io/v1beta1\n\
         kind: Volume\n\
         metadata:\n  name: {name}-data\n\
         spec: {{}}\n\
         ---\n\
         apiVersion: compute.delonix.io/v1beta1\n\
         kind: Application\n\
         metadata:\n  name: {name}-db\n\
         spec:\n  \
         # Supervisor destacado: captura o exit code real e reinicia. Um `stop`\n  \
         # explícito é respeitado (não ressuscita).\n  \
         restartPolicy: Always\n  \
         # Volume NOMEADO: os dados sobrevivem ao `rm`. O `source:` aponta para o\n  \
         # `kind: Volume` acima, por nome — é a extensão delonix do PodSpec.\n  \
         volumes:\n    - name: {name}-data\n      source: {name}-data\n  \
         containers:\n    - name: db\n      \
         image: {db}\n      \
         env:\n        - name: POSTGRES_PASSWORD\n          value: troca-me\n        \
         - name: POSTGRES_DB\n          value: {name}\n      \
         volumeMounts:\n        - name: {name}-data\n          mountPath: /var/lib/postgresql/data\n\
         ---\n\
         apiVersion: compute.delonix.io/v1beta1\n\
         kind: Application\n\
         metadata:\n  name: {name}-app\n\
         spec:\n  \
         restartPolicy: Always\n  \
         containers:\n    - name: app\n      \
         # Constrói primeiro:  delonix build -t {app} .\n      \
         image: {app}\n      \
         env:\n        - name: APP_ENV\n          value: dev\n        \
         - name: DATABASE_URL\n          value: postgres://postgres:troca-me@127.0.0.1:5432/{name}\n",
        name = o.name,
        db = DEFAULT_DB_IMAGE,
        app = app
    )
}

fn cluster_kind(o: &InitOpts) -> String {
    let img = o
        .image
        .clone()
        .unwrap_or_else(|| super::kindmode::DEFAULT_NODE_IMAGE.to_string());
    format!(
        "# Cluster Kubernetes LOCAL, em containers — sem Docker e sem o binário `kind`.\n\
         #   delonix cluster create --name {name}       # não precisa deste ficheiro\n\
         #   delonix cluster apply -f cluster-kind.yaml # versiona a config no git\n\
         apiVersion: delonix.io/v1\n\
         kind: KubernetesCluster\n\
         metadata:\n  name: {name}\n\
         spec:\n  \
         # kind = containers aqui | vm = VMs douradas | ssh = hosts remotos\n  \
         mode: kind\n  \
         k8sVersion: \"1.34\"\n  \
         podSubnet: 10.244.0.0/16\n  \
         serviceSubnet: 10.96.0.0/12\n  \
         # default = a CNI da imagem (kindnet); none = aplicas a tua depois\n  \
         cni: default\n  \
         controlPlane:\n    replicas: 1\n  \
         workers:\n    replicas: 0\n  \
         kind:\n    \
         # Fixada por digest: uma tag móvel tornaria o cluster irreprodutível.\n    \
         image: {img}\n    \
         apiServerPort: 6443\n",
        name = o.name,
        img = img
    )
}

fn cluster_vm(o: &InitOpts) -> String {
    format!(
        "# Cluster Kubernetes em microVMs (kernel próprio por nó — isolamento de\n\
         # hipervisor). A imagem dourada já traz kubeadm/kubelet/kubectl + delonix-cri:\n\
         # arrancar um nó NÃO instala nada.\n\
         #   delonix vm image build -t {img} --k8s-version 1.34   # uma vez\n\
         #   delonix network create {name}-net\n\
         #   delonix cluster apply -f cluster-vm.yaml\n\
         apiVersion: delonix.io/v1\n\
         kind: KubernetesCluster\n\
         metadata:\n  name: {name}\n\
         spec:\n  \
         mode: vm\n  \
         k8sVersion: \"1.34\"\n  \
         podSubnet: 10.244.0.0/16\n  \
         serviceSubnet: 10.96.0.0/12\n  \
         # default serves ONE node only here (refused above one); for workers\n  \
         # use none and apply your own CNI after the bootstrap\n  \
         cni: default\n  \
         controlPlane:\n    replicas: 1   # >1 exige controlPlaneEndpoint (LB/VIP)\n  \
         workers:\n    replicas: 0\n  \
         vm:\n    \
         image: {img}\n    \
         network: {name}-net\n    \
         vcpus: 2\n    \
         memory: 2G\n    \
         bootTimeout: 300s\n",
        name = o.name,
        img = DEFAULT_VM_IMAGE
    )
}

fn cluster_ssh(o: &InitOpts) -> String {
    format!(
        "# Cluster Kubernetes em hosts remotos JÁ EXISTENTES (datacenter/bare-metal).\n\
         # O delonix NÃO cria estas máquinas: têm de estar vivas, alcançáveis por SSH,\n\
         # e o utilizador tem de ter `sudo` NOPASSWD.\n\
         #   delonix cluster apply -f cluster-ssh.yaml\n\
         #\n\
         # Idempotente SEM ficheiro de estado (\"Terraform sem .tfstate\"): cada passo\n\
         # tem um `check` e um `apply`. Correr duas vezes não faz nada de novo.\n\
         apiVersion: delonix.io/v1\n\
         kind: KubernetesCluster\n\
         metadata:\n  name: {name}\n\
         spec:\n  \
         mode: ssh\n  \
         k8sVersion: \"1.34\"\n  \
         podSubnet: 10.244.0.0/16\n  \
         serviceSubnet: 10.96.0.0/12\n  \
         # Em produção instalas normalmente a TUA CNI (Cilium, Calico...).\n  \
         cni: none\n  \
         # HA: com >1 control-plane isto é OBRIGATÓRIO (o kubeadm precisa de um\n  \
         # endereço estável à frente deles). O delonix não provisiona o LB.\n  \
         controlPlaneEndpoint: \"k8s-api.exemplo.ao:6443\"\n  \
         controlPlane:\n    hosts:\n      - address: 10.0.0.11\n      - address: 10.0.0.12\n      - address: 10.0.0.13\n  \
         workers:\n    hosts:\n      - address: 10.0.0.21\n      - address: 10.0.0.22\n  \
         ssh:\n    user: delonix\n    keyPath: ~/.ssh/id_ed25519\n    port: 22\n  \
         # Só `stacked` é suportado; `external` é recusado com erro claro.\n  \
         etcd:\n    mode: stacked\n",
        name = o.name
    )
}

const DOCKERIGNORE: &str =
    "# Fora do contexto de build (menos bytes a copiar, imagem mais pequena).\n\
                            .git\n\
                            target/\n\
                            node_modules/\n\
                            *.qcow2\n\
                            delonix-manifest.yaml\n\
                            cluster-*.yaml\n";

fn readme(o: &InitOpts) -> String {
    format!(
        "# {name}\n\n\
         Projecto Delonix — containers e Kubernetes **sem daemon e sem root**.\n\n\
         ## Arrancar\n\n\
         ```bash\n\
         delonix build -t {name}:dev .   # constrói a imagem da app (Delonixfile)\n\
         delonix stack apply             # rede + volume + BD + app\n\
         delonix container ls\n\
         delonix container logs -f {name}-app\n\
         ```\n\n\
         ## Kubernetes local\n\n\
         ```bash\n\
         delonix cluster create --name {name}    # nós em containers, sem Docker\n\
         kubectl --kubeconfig ~/.local/share/delonix/clusters/{name}-kubeconfig.yaml get nodes\n\
         delonix delete clusters {name}\n\
         ```\n\n\
         ## Ficheiros\n\n\
         | Ficheiro | O quê |\n\
         |---|---|\n\
         | `Delonixfile` | Build da imagem (gramática do Dockerfile + extensões) |\n\
         | `delonix-manifest.yaml` | Rede, volume, BD e app — `delonix stack apply` |\n\
         | `cluster-kind.yaml` | Cluster Kubernetes local |\n\n\
         ## Notas honestas\n\n\
         - O build é **single-stage** (multi-stage é recusado com erro claro).\n\
         - `stack apply` é *garante-presente*, fail-fast e **sem rollback**.\n\
         - `restart: always` é servido por um supervisor por container (não há daemon);\n\
           sem daemon, não há ressurreição no reboot do host.\n\
         - Os containers do stack ficam em `--net host` e falam por `127.0.0.1`.\n\
           Redes de utilizador (isolamento + DNS por nome) têm uma limitação\n\
           conhecida em rootless (`setns`) — só funcionam como root. Ver o\n\
           comentário no topo do `delonix-manifest.yaml`.\n",
        name = o.name
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project path that does not exist yet, inside a temp dir the guard
    /// removes when the test ends.
    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("project");
        (tmp, dir)
    }

    /// `delonix init` with no argument passes `.`, and the message puts a full
    /// stop straight after the directory — which printed `already exist in ..`,
    /// read as a typo and told the operator nothing. The line has to name a
    /// real directory.
    /// Passing `.` is the whole point: an absolute path never showed the bug,
    /// so a test built on a `tempdir()` path would pass against the broken
    /// version too and prove nothing. `delonix init` with no argument is what
    /// reaches this, and it passes `.`.
    #[test]
    fn the_nothing_to_do_line_names_the_directory_instead_of_a_bare_dot() {
        let cwd = std::fs::canonicalize(".").unwrap();

        let line = already_complete_line(Path::new("."), "stack init");
        assert!(
            !line.contains(" in .."),
            "the path's dot collided with the sentence's: {line}"
        );
        assert!(
            line.contains(&cwd.display().to_string()),
            "the line has to name the directory: {line}"
        );
    }

    /// A path the filesystem cannot resolve still has to produce a line — the
    /// fallback prints what it was given rather than swallowing the message.
    #[test]
    fn the_nothing_to_do_line_survives_a_path_that_does_not_resolve() {
        let line = already_complete_line(Path::new("/definitely/does/not/exist"), "cluster init");
        assert!(
            line.contains("/definitely/does/not/exist"),
            "with no canonicalize, it shows the path as given: {line}"
        );
        assert!(line.contains("delonix cluster init --force"), "{line}");
    }

    #[test]
    fn dir_has_content_is_false_for_a_path_that_does_not_exist() {
        let (_tmp, dir) = scratch();
        assert!(!dir_has_content(&dir), "a nonexistent path has no content");
    }

    #[test]
    fn dir_has_content_is_false_for_an_empty_directory() {
        let (_tmp, dir) = scratch();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!dir_has_content(&dir));
    }

    #[test]
    fn dir_has_content_is_true_as_soon_as_there_is_one_entry() {
        let (_tmp, dir) = scratch();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("already-has-something"), "x").unwrap();
        assert!(dir_has_content(&dir));
    }

    /// An empty directory still gets the WHOLE scaffold — the case that has
    /// always been covered, and the one that must not regress now that adoption
    /// mode exists.
    #[test]
    fn scaffold_in_an_empty_directory_writes_the_complete_project() {
        let (_tmp, dir) = scratch();
        let o = InitOpts {
            dir: dir.clone(),
            name: "app".into(),
            image: None,
            force: false,
            template: Some("node".into()),
            template_version: None,
            up: false,
            edge: Default::default(),
        };
        render_template("node", &o, false).unwrap();
        assert!(dir.join("Dockerfile").exists());
        assert!(dir.join("compose.yaml").exists());
        assert!(
            dir.join("src/index.ts").exists(),
            "the complete scaffold must write the example code too"
        );
        assert!(dir.join("package.json").exists());
        assert!(
            dir.join(".github/workflows/ci.yml").exists(),
            "a fresh scaffold is born with CI/CD ready"
        );
    }

    /// A directory with a REAL project already inside only gets the Dockerfile,
    /// compose.yaml and the dockerignore — never the template's example code,
    /// which would collide with (or sit unused next to) the real code.
    #[test]
    fn adoption_in_an_existing_project_only_writes_the_glue() {
        let (_tmp, dir) = scratch();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::write(dir.join("server.js"), "// the user's real code").unwrap();
        let o = InitOpts {
            dir: dir.clone(),
            name: "app".into(),
            image: None,
            force: false,
            template: Some("node".into()),
            template_version: None,
            up: false,
            edge: Default::default(),
        };
        render_template("node", &o, false).unwrap();
        assert!(dir.join("Dockerfile").exists());
        assert!(dir.join("compose.yaml").exists());
        assert!(dir.join(".dockerignore").exists());
        assert!(
            !dir.join("src").exists(),
            "adoption never writes the template's example code"
        );
        assert!(
            !dir.join("README.md").exists(),
            "adoption never writes the template's README"
        );
        // The user's real code survives intact.
        assert_eq!(
            std::fs::read_to_string(dir.join("server.js")).unwrap(),
            "// the user's real code"
        );
    }

    /// Re-running `init` over its OWN earlier scaffold (now non-empty) has to
    /// switch to adoption — never dump the example code again over edits the
    /// user may already have made.
    #[test]
    fn re_running_init_over_its_own_output_switches_to_adoption() {
        let (_tmp, dir) = scratch();
        let o = InitOpts {
            dir: dir.clone(),
            name: "app".into(),
            image: None,
            force: false,
            template: Some("node".into()),
            template_version: None,
            up: false,
            edge: Default::default(),
        };
        render_template("node", &o, false).unwrap();
        std::fs::remove_dir_all(dir.join("src")).unwrap();
        render_template("node", &o, false).unwrap();
        assert!(
            !dir.join("src").exists(),
            "the second pass must not recreate the example code"
        );
    }

    /// #1119: a re-run over the template's own output is the same project, not
    /// a foreign one — its own CI does not count as «the project already has its
    /// own CI», so a glue file that went missing (here the GitHub workflow, with
    /// the GitLab one still there) is written again. A foreign project with a
    /// CI of its own still gets none.
    #[test]
    fn re_running_init_over_its_own_output_is_the_same_project() {
        let (_tmp, dir) = scratch();
        let o = InitOpts {
            dir: dir.clone(),
            name: "app".into(),
            image: None,
            force: false,
            template: Some("node".into()),
            template_version: None,
            up: false,
            edge: Default::default(),
        };
        render_template("node", &o, false).unwrap();
        let workflow = dir.join(".github/workflows/ci.yml");
        std::fs::remove_file(&workflow).unwrap();
        render_template("node", &o, false).unwrap();
        assert!(workflow.exists(), "our own CI was taken for the project's");

        let (_tmp2, foreign) = scratch();
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join(".gitlab-ci.yml"), "test: {script: [make]}\n").unwrap();
        std::fs::write(foreign.join("pnpm-lock.yaml"), "").unwrap();
        render_template(
            "node",
            &InitOpts {
                dir: foreign.clone(),
                ..o
            },
            false,
        )
        .unwrap();
        assert!(!foreign.join(".github/workflows/ci.yml").exists());
    }

    /// `-v`/`--template-version` only means anything on a template that
    /// declares its own default version (`template.meta`'s `version=`) —
    /// passing it to another one has to be a clear refusal, never a value
    /// silently ignored. Exercised against `resolve_version` directly
    /// (not through a real template) because every shipped template now
    /// declares a version — this proves the guard survives even so, for
    /// whatever future template doesn't.
    #[test]
    fn v_refused_on_a_template_without_a_version() {
        let err = resolve_version("future-template", Some("1.2.3"), "", "").unwrap_err();
        assert!(
            err.to_string().contains("has no version parameter"),
            "unexpected error: {err}"
        );
    }

    /// Without `-v`, a template with no default (`""`) just gets `""` back —
    /// no refusal, because nothing was explicitly asked for.
    #[test]
    fn no_v_and_no_default_is_not_an_error() {
        assert_eq!(
            resolve_version("future-template", None, "", "").unwrap(),
            ""
        );
    }

    /// `-v` with NO `-t`/`--template` at all — no real template to apply it
    /// to, and `resolve_version` is never even reached — used to be silently
    /// swallowed by `init()` before ever getting there. Refused now, same
    /// non-negotiable as everywhere else this flag is checked. A non-TTY
    /// test process never opens the interactive menu, so `chosen` stays
    /// `None` deterministically here.
    #[test]
    fn v_with_no_t_at_all_is_refused_before_generating_anything() {
        let (_tmp, dir) = scratch();
        let o = InitOpts {
            dir: dir.clone(),
            name: "app".into(),
            image: None,
            force: false,
            template: None,
            template_version: Some("1.2.3".into()),
            up: false,
            edge: Default::default(),
        };
        let err = init(Target::Container, &o).unwrap_err();
        assert!(
            err.to_string().contains("needs a template to apply it to"),
            "unexpected error: {err}"
        );
        assert!(!dir.exists(), "should not have generated anything");
    }

    /// The `odoo` template substitutes `__TEMPLATE_VERSION__` with the `-v`
    /// value in EVERY file — compose.yaml (`image: odoo:<version>`), the
    /// `.pylintrc`/`.pylintrc-mandatory` (`valid-odoo-versions=<version>`)
    /// and `config/odoo.conf`, not just the README.
    #[test]
    fn odoo_with_v_substitutes_the_version_in_every_file() {
        let (_tmp, dir) = scratch();
        let o = InitOpts {
            dir: dir.clone(),
            name: "myodoo".into(),
            image: None,
            force: false,
            template: Some("odoo".into()),
            template_version: Some("18.0".into()),
            up: false,
            edge: Default::default(),
        };
        render_template("odoo", &o, false).unwrap();
        let compose = std::fs::read_to_string(dir.join("compose.yaml")).unwrap();
        assert!(
            compose.contains("image: odoo:18.0"),
            "compose.yaml did not reference the requested version:\n{compose}"
        );
        let dockerfile = std::fs::read_to_string(dir.join("Dockerfile")).unwrap();
        assert!(
            dockerfile.contains("FROM odoo:18.0"),
            "the production image did not pin the requested version:\n{dockerfile}"
        );
        let pylintrc = std::fs::read_to_string(dir.join(".pylintrc")).unwrap();
        assert!(pylintrc.contains("valid-odoo-versions=18.0"));
        assert!(
            !compose.contains("__TEMPLATE_VERSION__"),
            "token not substituted"
        );
    }

    /// Without `-v`, the `odoo` template falls back to `template.meta`'s own
    /// default version — the token must never survive by anyone's omission.
    #[test]
    fn odoo_without_v_uses_the_default_version() {
        let (_tmp, dir) = scratch();
        let o = InitOpts {
            dir: dir.clone(),
            name: "myodoo".into(),
            image: None,
            force: false,
            template: Some("odoo".into()),
            template_version: None,
            up: false,
            edge: Default::default(),
        };
        render_template("odoo", &o, false).unwrap();
        let compose = std::fs::read_to_string(dir.join("compose.yaml")).unwrap();
        assert!(
            !compose.contains("__TEMPLATE_VERSION__"),
            "without -v, template.meta's default version must fill the token:\n{compose}"
        );
        assert!(
            compose.contains("image: odoo:20.0"),
            "without -v the odoo template defaults to Odoo 20:\n{compose}"
        );
        // Odoo 20 listens on 127.0.0.1 unless told otherwise, which inside a
        // container means the published port never answers. Both configs, the
        // one compose.yaml mounts and the dev_mode one.
        for conf in ["config/odoo.conf", "config/odoo-dev.conf"] {
            let text = std::fs::read_to_string(dir.join(conf)).unwrap();
            assert!(
                text.lines().any(|l| l.trim() == "http_interface = 0.0.0.0"),
                "{conf} must bind every interface:\n{text}"
            );
        }
    }

    /// `python` was the FastAPI template's old name. It keeps answering, and
    /// it must produce the SAME project as `fastapi` — an alias that rendered
    /// something different would be a second template under a misleading name.
    #[test]
    fn the_python_alias_renders_the_fastapi_template() {
        // Every file of the two renders, path and content: the template may
        // change its layout, the alias may not change what it produces.
        let render = |t: &str| {
            let (_tmp, dir) = scratch();
            render_template(t, &opts(dir.clone(), "myapi", t, None), false).unwrap();
            let mut files = std::collections::BTreeMap::new();
            let mut stack = vec![dir.clone()];
            while let Some(d) = stack.pop() {
                for e in std::fs::read_dir(&d).unwrap() {
                    let p = e.unwrap().path();
                    // `.git` is metadata, and its objects differ byte for
                    // byte between two runs of the SAME template.
                    if p.file_name().and_then(|n| n.to_str()) == Some(".git") {
                        continue;
                    }
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.file_name().and_then(|n| n.to_str()) == Some(".env") {
                        // `.env` holds freshly generated random secrets — different
                        // on every render by design, so it is not byte-comparable.
                        continue;
                    } else if p
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        == Some("tls")
                    {
                        // `tls/` holds a freshly generated certificate and key —
                        // self-signed ones differ on every render, like `.env`.
                        continue;
                    } else {
                        let rel = p.strip_prefix(&dir).unwrap().to_path_buf();
                        files.insert(rel, std::fs::read(&p).unwrap());
                    }
                }
            }
            files
        };
        let (fastapi, alias) = (render("fastapi"), render("python"));
        assert!(fastapi.contains_key(Path::new("pyproject.toml")));
        assert_eq!(fastapi, alias);
        assert!(template_names().contains(&"fastapi"));
        assert!(
            !template_names().contains(&"python"),
            "an alias is not listed as a template"
        );
    }

    /// The FastAPI project ships the single compose stack (`compose.yaml`),
    /// its `Dockerfile`, and a generated `.env` with INDEPENDENT random secrets
    /// written 0600 — and never leaks the `.env.tmpl` source or an unresolved
    /// `__SECRET_…__` token.
    #[test]
    fn fastapi_generates_compose_dockerfile_and_a_secret_env() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, dir) = scratch();
        render_template(
            "fastapi",
            &opts(dir.clone(), "myapi", "fastapi", None),
            false,
        )
        .unwrap();

        assert!(
            dir.join("compose.yaml").is_file(),
            "compose.yaml is written"
        );
        assert!(dir.join("Dockerfile").is_file(), "Dockerfile is written");
        assert!(
            !dir.join(".env.tmpl").exists(),
            ".env.tmpl is the source, never written into the project"
        );

        let env_path = dir.join(".env");
        let env = std::fs::read_to_string(&env_path).unwrap();
        assert!(
            !env.contains("__SECRET_"),
            "every secret token is filled:\n{env}"
        );
        let mode = std::fs::metadata(&env_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, ".env is private");

        // A name reused across variables gets the SAME value; two different
        // names get independent ones.
        let kv = |key: &str| -> String {
            env.lines()
                .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
                .unwrap_or_else(|| panic!("{key} in .env:\n{env}"))
                .to_string()
        };
        let rabbit = kv("RABBITMQ_DEFAULT_PASS");
        assert!(
            kv("RABBITMQ_URL").contains(&format!("app:{rabbit}@")),
            "the broker password is reused verbatim in the URL"
        );
        assert_eq!(
            kv("SONAR_JDBC_PASSWORD"),
            kv("POSTGRES_PASSWORD"),
            "Sonar reuses its database password"
        );
        assert_ne!(
            rabbit,
            kv("POSTGRES_PASSWORD"),
            "independent secrets differ"
        );

        // The committed .gitignore keeps the generated secrets out of git.
        let gitignore = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert!(
            gitignore.lines().any(|l| l.trim() == ".env"),
            ".env is ignored"
        );
    }

    /// A second render over an existing `.env` keeps it: rotating secrets a
    /// project may already be using is worse than refusing.
    #[test]
    fn a_second_render_never_overwrites_an_existing_env() {
        let (_tmp, dir) = scratch();
        render_template(
            "fastapi",
            &opts(dir.clone(), "myapi", "fastapi", None),
            false,
        )
        .unwrap();
        let first = std::fs::read_to_string(dir.join(".env")).unwrap();
        let mut again = opts(dir.clone(), "myapi", "fastapi", None);
        again.force = true;
        render_template("fastapi", &again, false).unwrap();
        assert_eq!(
            first,
            std::fs::read_to_string(dir.join(".env")).unwrap(),
            "--force does not rotate the secrets in an existing .env"
        );
    }

    /// The Laravel project ships the same single compose stack as FastAPI:
    /// `compose.yaml` (never the old `docker-compose.yaml`) and a generated
    /// `.env` whose APP_KEY is a valid `base64:`-prefixed 32-byte key, with the
    /// RabbitMQ and Sonar passwords reused verbatim where a pair must match.
    #[test]
    fn laravel_generates_the_single_compose_stack_and_a_valid_app_key() {
        use base64::Engine;
        let (_tmp, dir) = scratch();
        render_template(
            "laravel",
            &opts(dir.clone(), "myapp", "laravel", None),
            false,
        )
        .unwrap();

        assert!(
            dir.join("compose.yaml").is_file(),
            "compose.yaml is written"
        );
        assert!(
            !dir.join("docker-compose.yaml").exists(),
            "the old docker-compose.yaml is gone"
        );
        assert!(
            dir.join("docs/services.md").is_file(),
            "docs/services.md ships"
        );

        let env = std::fs::read_to_string(dir.join(".env")).unwrap();
        assert!(
            !env.contains("__SECRET_"),
            "every secret token is filled:\n{env}"
        );
        assert!(
            !env.contains("{random32}"),
            "the APP_KEY token is filled:\n{env}"
        );

        let kv = |key: &str| -> String {
            env.lines()
                .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
                .unwrap_or_else(|| panic!("{key} in .env:\n{env}"))
                .to_string()
        };
        // APP_KEY: base64: + exactly 32 random bytes (what Laravel requires).
        let app_key = kv("APP_KEY");
        let raw = app_key
            .strip_prefix("base64:")
            .expect("APP_KEY is base64:-prefixed");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(raw)
                .unwrap()
                .len(),
            32,
            "APP_KEY decodes to 32 bytes"
        );
        // Passwords reused across a pair match; independent ones differ.
        assert_eq!(
            kv("RABBITMQ_PASSWORD"),
            kv("RABBITMQ_DEFAULT_PASS"),
            "broker pass reused"
        );
        assert_eq!(
            kv("SONAR_JDBC_PASSWORD"),
            kv("POSTGRES_PASSWORD"),
            "Sonar reuses its db password"
        );
        assert_ne!(
            kv("RABBITMQ_PASSWORD"),
            kv("POSTGRES_PASSWORD"),
            "independent secrets differ"
        );
    }

    /// `-v` on the pure-config templates (`nginx`/`httpd`/`haproxy`) pins the
    /// upstream image tag, the same idiom as `odoo` — never a dependency file.
    /// A directory is named for people: the derived project name is the
    /// nearest usable one. An explicit `--name` comes back untouched, so the
    /// check that follows can refuse it.
    #[test]
    fn a_directory_name_is_turned_into_a_usable_project_name() {
        for (dir, want) in [
            ("My App", "my-app"),
            ("Shop_API", "shop-api"),
            ("/srv/Weird", "weird"),
            ("fine-name", "fine-name"),
        ] {
            let got = project_name(None, Path::new(dir));
            assert_eq!(got, want, "{dir}");
            assert!(check_project_name(&got).is_ok(), "{got}");
        }
        assert_eq!(
            project_name(Some("Bad_Name".into()), Path::new("x")),
            "Bad_Name"
        );
        assert!(check_project_name("Bad_Name").is_err());
    }

    #[test]
    fn nginx_httpd_haproxy_with_v_pin_the_image_tag() {
        for (tpl, from_prefix) in [
            ("nginx", "FROM nginx:"),
            ("httpd", "FROM httpd:"),
            ("haproxy", "FROM haproxy:"),
        ] {
            let (_tmp, dir) = scratch();
            let o = InitOpts {
                dir: dir.clone(),
                name: "myapp".into(),
                image: None,
                force: false,
                template: Some(tpl.into()),
                template_version: Some("9.9".into()),
                up: false,
                edge: Default::default(),
            };
            render_template(tpl, &o, false).unwrap();
            let dockerfile = std::fs::read_to_string(dir.join("Dockerfile")).unwrap();
            assert!(
                dockerfile.contains(&format!("{from_prefix}9.9-alpine")),
                "{tpl}: Dockerfile did not pin the requested tag:\n{dockerfile}"
            );
            assert!(
                !dockerfile.contains("__TEMPLATE_VERSION__"),
                "{tpl}: token not substituted"
            );
        }
    }

    fn opts(dir: PathBuf, name: &str, template: &str, v: Option<&str>) -> InitOpts {
        InitOpts {
            dir,
            name: name.into(),
            image: None,
            force: false,
            template: Some(template.into()),
            template_version: v.map(String::from),
            up: false,
            edge: Default::default(),
        }
    }

    /// A project this generator scaffolds must not be BORN on a Kind the catalog
    /// is retiring. `delonix stack init` wrote `kind: Container`, which is
    /// `Form::Sunset(Application)`, so the first `stack apply` of a brand-new
    /// project printed «`kind: Container` still works, but `kind: Application`
    /// is the way forward (2 document(s) here)» — the generator picked the
    /// spelling and the engine then told the author off for it.
    ///
    /// Derived from `FACTS` through `Form::Sunset`, never from a list written
    /// here: the day another Kind enters sunset, this fails on the generator
    /// that still names it, and names it.
    ///
    /// `Target::Container` is deliberately NOT covered. `delonix container init`
    /// asks for a container, and the file it writes is the COMPLETE
    /// `kind: Container` reference — twenty-three of its fields still have no
    /// `Application` equivalent, so converting it would delete documentation
    /// instead of moving it. There the sunset warning is the engine saying
    /// something true to someone who asked for that Kind by name.
    #[test]
    fn the_scaffolded_stack_is_not_born_on_a_sunset_kind() {
        let (_tmp, dir) = scratch();
        let o = opts(dir, "loja", "stack", None);
        let manifest = manifest_stack(&o);

        let mut named = Vec::new();
        for line in manifest.lines() {
            if let Some(kind) = line.strip_prefix("kind: ") {
                let kind = kind.trim();
                named.push(kind.to_string());
                let facts = super::super::kinds::facts(kind)
                    .unwrap_or_else(|| panic!("`kind: {kind}` is not in the catalog at all"));
                if let super::super::kinds::Form::Sunset(successor) = facts.form {
                    panic!(
                        "`delonix stack init` scaffolds `kind: {kind}`, which the catalog is \
                         retiring in favour of `kind: {successor}` — every new project would \
                         print the sunset warning on its first `stack apply`. Write \
                         `kind: {successor}` in `manifest_stack` instead."
                    );
                }
            }
        }
        assert!(
            !named.is_empty(),
            "the scaffolded manifest declared no Kind at all — the test read nothing"
        );
    }

    /// The name lands in package.json, go.mod, composer.json, YAML and an image
    /// tag at once; before this check `My App"x` produced an unparsable
    /// package.json with exit 0.
    #[test]
    fn a_project_name_must_be_a_dns_label_and_the_error_suggests_one() {
        for ok in ["a", "my-svc", "svc2", &"x".repeat(63)] {
            assert!(check_project_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "My App",
            "my_app",
            "-a",
            "a-",
            "caf\u{e9}",
            "a\"b",
            &"x".repeat(64),
        ] {
            assert!(check_project_name(bad).is_err(), "{bad:?} accepted");
        }
        assert_eq!(slug("My App\"x"), "my-app-x");
        assert_eq!(slug("___"), "app");
        let (_tmp, dir) = scratch();
        let err = render_template("go", &opts(dir.clone(), "Weird Go", "go", None), false);
        assert!(
            err.is_err() && !dir.exists(),
            "a refused name must write nothing"
        );
    }

    /// `-v` is copied into manifests; only a plain version inside the
    /// template's validated range passes.
    #[test]
    fn a_version_must_be_plain_and_inside_the_declared_range() {
        assert!(check_version("t", "5", "").is_ok());
        assert!(check_version("t", "5.2.3", "").is_ok());
        for bad in [
            "",
            "5.",
            ".5",
            "5.2.3.4",
            "v5",
            "5.2.*\", \"evil==1",
            "latest",
            "1234567",
        ] {
            assert!(check_version("t", bad, "").is_err(), "{bad:?} accepted");
        }
        assert!(check_version("t", "5.2", "5.2,6.0").is_ok());
        assert!(
            check_version("t", "5.2.7", "5.2,6.0").is_ok(),
            "a patch of a listed minor"
        );
        assert!(
            check_version("t", "5.20", "5.2,6.0").is_err(),
            "5.20 is not 5.2"
        );
        let e = check_version("t", "4.2", "5.2,6.0")
            .unwrap_err()
            .to_string();
        assert!(e.contains("5.2,6.0"), "{e}");
    }

    /// A symlink among the destinations refuses the whole render before the
    /// first file is written.
    #[test]
    fn a_symlinked_destination_refuses_the_render_and_writes_nothing() {
        let (tmp, dir) = scratch();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        let outside = tmp.path().join("outside");
        std::os::unix::fs::symlink(&outside, dir.join("compose.yaml")).unwrap();
        let before: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let err = render_template("go", &opts(dir.clone(), "sl", "go", None), false);
        assert!(err.unwrap_err().to_string().contains("symbolic link"));
        let after: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            before.len(),
            after.len(),
            "a file was written before the refusal"
        );
        assert!(!outside.exists(), "the write went through the link");
    }

    #[test]
    fn an_executable_template_file_stays_executable() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, dir) = scratch();
        let f = dir.join("run.sh");
        std::fs::create_dir_all(&dir).unwrap();
        write_file_mode(&dir, &f, "#!/bin/sh\n", false, true).unwrap();
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    /// Adoption writes CI only into a project that has none and uses the
    /// template's package manager.
    #[test]
    fn adopted_ci_needs_no_existing_ci_and_the_templates_lock() {
        let (_tmp, dir) = scratch();
        std::fs::create_dir_all(dir.join(".github/workflows")).unwrap();
        assert!(
            adopt_ci_skip_reason(&dir, "pnpm-lock.yaml").is_some(),
            "no lock"
        );
        std::fs::write(dir.join("pnpm-lock.yaml"), "").unwrap();
        assert!(adopt_ci_skip_reason(&dir, "pnpm-lock.yaml").is_none());
        std::fs::write(dir.join(".github/workflows/test.yml"), "").unwrap();
        assert!(
            adopt_ci_skip_reason(&dir, "pnpm-lock.yaml").is_some(),
            "own CI"
        );
        assert!(adopt_ci_skip_reason(&dir, "").is_some());
    }

    /// ADR-0127 D2's gate, which replaces the #1116 test. The owner's
    /// objection of 2026-12-02 was a second description of the same project;
    /// a template ships a `stack.yaml` again, and the gate is what keeps it from
    /// being one: a `kind: Stack` that points at `compose.yaml` and declares
    /// none of what compose already says — no Pod, Volume or Network, nor the
    /// shapes that lower into a Pod. What `compose.yaml` cannot say is allowed
    /// in. That it loads, every service a Pod, is
    /// `compose::lower::tests::the_templates_lower_through_a_stack`.
    ///
    /// The rest of the old glue stays gone: no Delonixfile, no
    /// `delonix-manifest*`, no opt-in tunnel file, and nothing that tells a
    /// reader to build with `delonix build -t`.
    /// ADR-0124 D6: a template whose dependency manifest declares an
    /// OpenTelemetry SDK is born pointing at the collector `telemetry up` runs.
    ///
    /// The list of templates is DERIVED, never written here: a template is in
    /// scope exactly when its **dependency manifest** declares an OpenTelemetry
    /// SDK — `go.mod`, `package.json`, `requirements*.txt`, `pyproject.toml`,
    /// `composer.json` or `Cargo.toml`. That is what makes this a gate rather
    /// than a snapshot, and the derivation had to be measured to get right: the
    /// first version looked for the variable's NAME in the template's source,
    /// and caught the `rust` template, whose `src/telemetry.rs` names it in a
    /// comment while the crate has no exporter at all. Reading a name in a
    /// comment is not being able to export. The declared dependency is, and it
    /// separates the seven that can from the five server templates (nginx,
    /// httpd, haproxy, wordpress, odoo) — third-party programs that never read
    /// an `OTEL_*` variable — and from `rust`, which D6 says has still to gain
    /// the exporter the others have. When it does, this test fails until its
    /// `compose.yaml` is wired too, which is the point.
    #[test]
    fn a_template_that_can_export_is_born_pointing_at_the_collector() {
        let manifests = [
            "go.mod",
            "package.json",
            "pyproject.toml",
            "composer.json",
            "Cargo.toml",
        ];
        let mut wired = 0;
        for (tpl, files) in TEMPLATES {
            let reads_it = files.iter().any(|(rel, body, _)| {
                let file = rel.rsplit('/').next().unwrap_or(rel);
                let is_manifest = manifests.contains(&file)
                    || (file.starts_with("requirements") && file.ends_with(".txt"));
                is_manifest && (body.contains("opentelemetry") || body.contains("open-telemetry"))
            });
            let compose = files
                .iter()
                .find(|(rel, _, _)| *rel == "compose.yaml")
                .map(|(_, body, _)| *body);
            let Some(compose) = compose else { continue };
            let doc: serde_yaml::Value = serde_yaml::from_str(compose)
                .unwrap_or_else(|e| panic!("{tpl}: compose.yaml does not parse: {e}"));
            let services = doc["services"]
                .as_mapping()
                .unwrap_or_else(|| panic!("{tpl}: compose.yaml has no services"));
            for (name, svc) in services {
                let env = &svc["environment"];
                // Only the app's own services carry `APP_ENV`; a database or a
                // broker in the same file is not the app and exports nothing.
                if env["APP_ENV"].as_str().is_none() {
                    continue;
                }
                let name = name.as_str().unwrap_or_default();
                if !reads_it {
                    assert!(
                        env["OTEL_EXPORTER_OTLP_ENDPOINT"].is_null(),
                        "{tpl}/{name}: points at a collector, but nothing in the template declares \
                         an OpenTelemetry SDK — that is a comment pretending to be a feature"
                    );
                    continue;
                }
                assert_eq!(
                    env["OTEL_EXPORTER_OTLP_ENDPOINT"].as_str(),
                    Some("http://otel.delonix.internal:4318"),
                    "{tpl}/{name}: the OTLP/HTTP port of the collector, by the internal name the \
                     engine's DNS serves — `delonix telemetry up` names the container `otel` for \
                     exactly this"
                );
                assert_eq!(
                    env["OTEL_SERVICE_NAME"].as_str(),
                    Some(name),
                    "{tpl}/{name}: the service names ITSELF — and the cost of forgetting was \
                     measured on 2026-12-19 against the pinned Prometheus: a resource with no \
                     `service.name` is stored with NO `job` label at all, not with a placeholder, \
                     so the samples are there and nothing keyed on `job` finds them. With it, \
                     `job` is the name; with a `service.namespace` too, `<namespace>/<name>`"
                );
                assert_eq!(
                    env["OTEL_RESOURCE_ATTRIBUTES"].as_str(),
                    Some("deployment.environment.name=production"),
                    "{tpl}/{name}: the same environment `APP_ENV` already declares"
                );
                wired += 1;
            }
        }
        assert!(
            wired >= 10,
            "10 app services across 8 templates were wired when this was written; {wired} now — if \
             a template left, lower it in the same commit with the reason"
        );
    }

    /// ADR-0124 D6 in Kubernetes: the same three variables in the Helm values,
    /// with the ONE difference the cluster forces.
    ///
    /// `otel.delonix.internal` is served by this engine's own resolver and does
    /// NOT reach a pod — measured: not one reference to `delonix.internal` in
    /// the cluster, CNI or CRI paths, because a pod's DNS comes from the
    /// kubelet and CoreDNS. A chart that shipped the Compose value would ship a
    /// name that never resolves, so the chart uses the conventional
    /// in-namespace Service name instead, and `values-staging.yaml` is the one
    /// place the environment attribute differs — without it both environments
    /// report as `production` and a destination shows one environment with two
    /// sets of numbers in it.
    #[test]
    fn the_chart_carries_the_same_wiring_and_staging_says_it_is_staging() {
        let mut charts = 0;
        for (tpl, files) in TEMPLATES {
            let find = |want: &str| {
                files
                    .iter()
                    .find(|(rel, _, _)| *rel == want)
                    .map(|(_, body, _)| *body)
            };
            let Some(values) = find("deploy/helm/__NAME__/values.yaml") else {
                continue;
            };
            let compose: serde_yaml::Value =
                serde_yaml::from_str(find("compose.yaml").unwrap_or("{}")).unwrap_or_default();
            // Same derivation as the Compose gate, read off its own result: a
            // chart is in scope exactly when the app it deploys is wired.
            let wired_in_compose = compose["services"].as_mapping().is_some_and(|m| {
                m.values()
                    .any(|s| !s["environment"]["OTEL_EXPORTER_OTLP_ENDPOINT"].is_null())
            });
            let doc: serde_yaml::Value = serde_yaml::from_str(values)
                .unwrap_or_else(|e| panic!("{tpl}: values.yaml does not parse: {e}"));
            let env = &doc["env"];
            if !wired_in_compose {
                assert!(
                    env["OTEL_EXPORTER_OTLP_ENDPOINT"].is_null(),
                    "{tpl}: the chart points at a collector the app cannot talk to"
                );
                continue;
            }
            assert_eq!(
                env["OTEL_EXPORTER_OTLP_ENDPOINT"].as_str(),
                Some("http://otel-collector:4318"),
                "{tpl}: in a cluster the endpoint is an in-namespace Service, NOT \
                 `otel.delonix.internal` — that name is this engine's resolver and never \
                 resolves inside a pod"
            );
            assert_eq!(
                env["OTEL_SERVICE_NAME"].as_str(),
                Some("__NAME__"),
                "{tpl}: the release names itself; the scaffolder substitutes the marker"
            );
            assert_eq!(
                env["OTEL_RESOURCE_ATTRIBUTES"].as_str(),
                Some("deployment.environment.name=production"),
                "{tpl}: the default values are the production ones. This is NOT `APP_ENV`, \
                 which stays `production` in every environment because it is the framework's \
                 mode; this one says which deployment is reporting"
            );
            let staging: serde_yaml::Value =
                serde_yaml::from_str(find("artifacts/values-staging.yaml").unwrap_or_else(|| {
                    panic!("{tpl}: no artifacts/values-staging.yaml to say it is staging")
                }))
                .unwrap_or_else(|e| panic!("{tpl}: values-staging.yaml does not parse: {e}"));
            assert_eq!(
                staging["env"]["OTEL_RESOURCE_ATTRIBUTES"].as_str(),
                Some("deployment.environment.name=staging"),
                "{tpl}: staging has to SAY it is staging, or its numbers land in production's"
            );
            charts += 1;
        }
        assert_eq!(
            charts, 8,
            "the 8 charts of the 8 wired templates; if one left, say so in the same commit"
        );
    }

    #[test]
    fn every_template_ships_a_stack_that_points_at_its_compose_and_repeats_none_of_it() {
        for (tpl, files) in TEMPLATES {
            for (rel, body, _) in *files {
                let file = rel.rsplit('/').next().unwrap_or(rel);
                assert!(
                    !matches!(file, "Delonixfile" | "delonix-tunnel.yaml")
                        && !file.starts_with("delonix-manifest"),
                    "{tpl}: ships {rel}"
                );
                for gone in ["delonix-manifest", "delonix-tunnel", "delonix build -t"] {
                    assert!(!body.contains(gone), "{tpl}/{rel} still says `{gone}`");
                }
            }
            let stack = files
                .iter()
                .find(|(rel, _, _)| *rel == "stack.yaml")
                .map(|(_, body, _)| *body)
                .unwrap_or_else(|| panic!("{tpl}: no stack.yaml"));
            let doc: serde_yaml::Value = serde_yaml::from_str(stack).unwrap();
            assert_eq!(
                doc["kind"].as_str(),
                Some("Stack"),
                "{tpl}: stack.yaml is a Stack"
            );
            assert_eq!(
                doc["spec"]["compose"].as_str(),
                Some("compose.yaml"),
                "{tpl}: the Stack points at compose.yaml"
            );
            for repeated in [
                "pods",
                "volumes",
                "networks",
                "containers",
                "applications",
                "workloads",
                "jobs",
            ] {
                assert!(
                    doc["spec"].get(repeated).is_none(),
                    "{tpl}: stack.yaml declares `{repeated}:`, which compose.yaml already describes"
                );
            }
        }
    }

    /// ADR-0127 D1: a template that ships a Helm chart ships a `cluster.yaml`
    /// — the cluster with its Kubernetes version pinned (a version and a node
    /// image by digest, so `cluster apply` stops taking whatever the network
    /// serves) and the `staging` and `production` environments, whose values
    /// files are in `artifacts/`. A service template (no chart) ships neither:
    /// a cluster with nothing behind it to deploy would be configuration for
    /// show. That each file loads is checked by rendering it.
    #[test]
    fn a_template_with_a_chart_ships_its_cluster_and_environments() {
        for (tpl, files) in TEMPLATES {
            let file = |want: &str| {
                files
                    .iter()
                    .find(|(rel, _, _)| *rel == want)
                    .map(|(_, body, _)| *body)
            };
            let chart = files
                .iter()
                .any(|(rel, _, _)| rel.starts_with("deploy/helm/"));
            let Some(cluster) = file("cluster.yaml") else {
                assert!(!chart, "{tpl}: ships a chart and no cluster.yaml");
                assert!(
                    !files
                        .iter()
                        .any(|(rel, _, _)| rel.starts_with("artifacts/")),
                    "{tpl}: artifacts/ with no cluster.yaml to read it"
                );
                continue;
            };
            assert!(
                chart,
                "{tpl}: a cluster.yaml with no chart to deploy into it"
            );
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("cluster.yaml"),
                cluster.replace("__NAME__", "app"),
            )
            .unwrap();
            let docs = super::super::manifest::load(&dir.path().join("cluster.yaml"))
                .unwrap_or_else(|e| panic!("{tpl}: cluster.yaml: {e}"));
            let clusters: Vec<_> = docs
                .iter()
                .filter(|d| d.kind == "KubernetesCluster")
                .collect();
            assert_eq!(clusters.len(), 1, "{tpl}: one cluster");
            let spec = &clusters[0].spec;
            assert!(
                spec["k8sVersion"].as_str().is_some(),
                "{tpl}: k8sVersion pinned"
            );
            assert!(
                spec["kind"]["image"]
                    .as_str()
                    .is_some_and(|i| i.contains("@sha256:")),
                "{tpl}: the node image pinned by digest"
            );
            let mut envs: Vec<&str> = Vec::new();
            for env in docs.iter().filter(|d| d.kind == "Environment") {
                envs.push(&env.metadata.name);
                for v in env.spec["values"].as_sequence().into_iter().flatten() {
                    let v = v.as_str().unwrap();
                    assert!(
                        v.starts_with("artifacts/") && file(v).is_some(),
                        "{tpl}: environment '{}' reads {v}, which the template does not ship in artifacts/",
                        env.metadata.name
                    );
                }
            }
            envs.sort_unstable();
            assert_eq!(
                envs,
                ["production", "staging"],
                "{tpl}: the two environments"
            );
        }
    }

    /// Every template declares its stack in a compose.yaml named after the
    /// project (`name: __NAME__`), so `--up`, `compose ps/logs/down` and
    /// `docker compose` all address the same stack wherever the directory is;
    /// and every template that builds its own image ships the Dockerfile that
    /// compose.yaml builds — the edge ones (nginx, httpd, haproxy) included,
    /// whose recipe used to live in a Delonixfile.
    #[test]
    fn every_template_ships_a_compose_file_and_the_dockerfile_it_builds() {
        for (tpl, files) in TEMPLATES {
            let file = |want: &str| {
                files
                    .iter()
                    .find(|(rel, _, _)| *rel == want)
                    .map(|(_, body, _)| *body)
            };
            let compose = file("compose.yaml").unwrap_or_else(|| panic!("{tpl}: no compose.yaml"));
            assert!(
                compose.lines().any(|l| l == "name: __NAME__"),
                "{tpl}: compose.yaml is not named after the project"
            );
            assert!(
                compose.contains("container_name: __NAME__\n"),
                "{tpl}: the main container is not called __NAME__"
            );
            if compose.contains("build:") {
                assert!(
                    file("Dockerfile").is_some(),
                    "{tpl}: builds with no Dockerfile"
                );
                assert!(compose.contains("image: __NAME__:dev"), "{tpl}: build tag");
                // The recipe compose NAMES has to be one the template SHIPS.
                // The templates that split the image in two (a distroless
                // `Dockerfile.prod` that ships, a `Dockerfile` with the
                // toolchain for development) point `compose.yaml` at the
                // former, and a rename that missed one file would otherwise
                // surface as `docker compose up` failing on a path nobody
                // typed.
                for line in compose.lines() {
                    let Some(want) = line.trim().strip_prefix("dockerfile: ") else {
                        continue;
                    };
                    assert!(
                        file(want).is_some(),
                        "{tpl}: compose.yaml builds `{want}`, which the template does not ship"
                    );
                }
            }
        }
        // odoo and wordpress run the official image in development and ship
        // the Dockerfile of their production image beside it.
        for tpl in ["nginx", "httpd", "haproxy", "odoo", "wordpress"] {
            let files = TEMPLATES.iter().find(|(n, _)| *n == tpl).unwrap().1;
            for want in ["Dockerfile", "compose.yaml"] {
                assert!(
                    files.iter().any(|(rel, _, _)| *rel == want),
                    "{tpl}: no {want}"
                );
            }
        }
    }

    /// The eight application templates are born production-configured: a
    /// distroless `Dockerfile.prod` (what ships, what `publish.yml` signs and
    /// what `delonix app deploy` builds), a `Dockerfile` that carries the
    /// toolchain for development, the `compose.dev.yaml` overlay that swaps
    /// one for the other, and a Helm chart under `deploy/helm/__NAME__/`.
    ///
    /// Each half is useless alone, which is why they are asserted together:
    /// a `compose.dev.yaml` with no dev `Dockerfile` builds the production
    /// image with a bind mount over it, and a `publish.yml` that still names
    /// `Dockerfile` would push the image with the shell and the test tools in
    /// it — the failure mode this test exists to prevent.
    #[test]
    fn every_application_template_ships_the_dev_prod_pair_and_a_chart() {
        const APPS: &[&str] = &[
            "django", "fastapi", "go", "rust", "node", "nestjs", "nextjs", "laravel",
        ];
        for tpl in APPS {
            let files = TEMPLATES
                .iter()
                .find(|(n, _)| n == tpl)
                .unwrap_or_else(|| panic!("{tpl}: not a template"))
                .1;
            let has = |want: &str| files.iter().any(|(rel, _, _)| *rel == want);
            let body = |want: &str| {
                files
                    .iter()
                    .find(|(rel, _, _)| *rel == want)
                    .map(|(_, b, _)| *b)
                    .unwrap_or_else(|| panic!("{tpl}: no {want}"))
            };
            for want in [
                "Dockerfile",
                "Dockerfile.prod",
                "compose.dev.yaml",
                "deploy/helm/__NAME__/Chart.yaml",
                "deploy/helm/__NAME__/values.yaml",
                "deploy/helm/__NAME__/templates/deployment.yaml",
                "deploy/helm/__NAME__/templates/service.yaml",
                "deploy/helm/__NAME__/templates/ingress.yaml",
                // The public URL, declared. A template that ships a chart ships
                // the Gateway that publishes it, with cloudflare as the default
                // provider — asked for in those words. A default nobody can see
                // is not a default, so it is a file in the project and not a
                // flag somebody has to know about.
                "gateway.yaml",
            ] {
                assert!(has(want), "{tpl}: no {want}");
            }
            // The Gateway has to publish THIS chart's Service, by the name the
            // chart gives it, through the provider the request named. A
            // `gateway.yaml` that parses but points elsewhere would be worse
            // than none: `app deploy` would report a URL that reaches nothing.
            let gw = body("gateway.yaml");
            for want in [
                "kind: Gateway",
                "provider: cloudflare",
                "name: __NAME__\n",
                "port: 80",
            ] {
                assert!(
                    gw.contains(want),
                    "{tpl}: gateway.yaml does not carry `{}`",
                    want.trim_end()
                );
            }
            assert!(
                !gw.contains("\nspec:\n  localPort:") && !gw.contains("\n  localPort:"),
                "{tpl}: gateway.yaml declares a localPort — with a `service` the engine picks \
                 and remembers one, and a hard-coded port collides on a second project"
            );
            // compose.yaml runs what ships; the overlay runs the other one.
            assert!(
                body("compose.yaml").contains("dockerfile: Dockerfile.prod"),
                "{tpl}: compose.yaml does not build Dockerfile.prod"
            );
            assert!(
                body("compose.dev.yaml").contains("dockerfile: Dockerfile\n"),
                "{tpl}: compose.dev.yaml does not build the dev Dockerfile"
            );
            // The overlay is an overlay: alone it would declare a service with
            // no image to run and no ports.
            let dev = body("compose.dev.yaml");
            assert!(
                dev.contains("image: __NAME__:devbox"),
                "{tpl}: the dev image shares its tag with the one that ships"
            );
            // And the signed publish never names the development recipe.
            let publish = body(".github/workflows/publish.yml");
            assert!(
                publish.contains("file: ./Dockerfile.prod"),
                "{tpl}: publish.yml does not publish Dockerfile.prod"
            );
        }
    }

    /// **No generated project is born deprecated.**
    ///
    /// Measured on `main` at 0d07c4ba: fifteen template files carried a
    /// superseded `apiVersion` — the thirteen `delonix-tunnel.yaml` on
    /// `gateway.delonix.io/v1alpha1`, and django's and laravel's manifests on
    /// `core.delonix.io/v1alpha1`. Every one of them loads, and every one of them
    /// makes `manifest::load` print a conversion warning (ADR-0086 D5). So the
    /// FIRST thing a new project did, on its very first `stack apply`, was warn
    /// the person who had just run `delonix init` about a spelling the generator
    /// had chosen for them.
    ///
    /// The assertion runs through `convert_api_version` and not against a written
    /// list of bad spellings, for the reason this repo keeps relearning: a
    /// hand-kept copy of a rule drifts from the rule. The day another group
    /// collapses, this test fails on whatever template still writes the old
    /// name, without anyone remembering to come back here.
    ///
    /// Files that are not this engine's are untouched by construction: a
    /// `compose.yaml`, a k8s `apps/v1` manifest or an OpenAPI document has no
    /// `.delonix.io/` in its `apiVersion`, so the converter answers `None` for it
    /// — which is the same answer it gives for a spelling that is already current.
    #[test]
    fn no_template_ships_a_superseded_api_version() {
        for tpl in template_names() {
            let (_tmp, dir) = scratch();
            render_template(tpl, &opts(dir.clone(), "my-svc", tpl, None), false)
                .unwrap_or_else(|e| panic!("{tpl}: {e}"));
            let mut files = Vec::new();
            walk_yaml(&dir, &mut files);
            assert!(!files.is_empty(), "{tpl}: rendered no YAML at all");
            for f in files {
                let text = std::fs::read_to_string(&f).unwrap();
                for (n, line) in text.lines().enumerate() {
                    let Some(v) = line.trim().strip_prefix("apiVersion:") else {
                        continue;
                    };
                    let v = v.trim().trim_matches(['"', '\'']);
                    if let Some(canonical) = super::super::manifest::convert_api_version(v) {
                        panic!(
                            "{tpl}: {}:{} writes the superseded `apiVersion: {v}` — the loader \
                             converts it to `{canonical}` and warns on every apply. Write the \
                             canonical spelling in the template.",
                            f.strip_prefix(&dir).unwrap_or(&f).display(),
                            n + 1,
                        );
                    }
                }
            }
        }
    }

    /// With the Delonixfile and the manifest gone, `.delonixignore` is what
    /// marks a generated folder as a Delonix project (a tool choosing the
    /// engine for compose.yaml looks for it), so every template ships one. The
    /// templates without VM support (the edge ones, odoo, wordpress) carry the
    /// exclusions of their `.dockerignore`.
    #[test]
    fn every_template_ships_a_delonixignore() {
        let rules = |text: &str| -> Vec<String> {
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_string)
                .collect()
        };
        for (tpl, files) in TEMPLATES {
            let file = |want: &str| {
                files
                    .iter()
                    .find(|(rel, _, _)| *rel == want)
                    .map(|(_, body, _)| *body)
            };
            let ignore =
                file(".delonixignore").unwrap_or_else(|| panic!("{tpl}: no .delonixignore"));
            if ["nginx", "httpd", "haproxy", "odoo", "wordpress"].contains(tpl) {
                let docker =
                    file(".dockerignore").unwrap_or_else(|| panic!("{tpl}: no .dockerignore"));
                assert_eq!(
                    rules(ignore),
                    rules(docker),
                    "{tpl}: .delonixignore and .dockerignore disagree"
                );
            }
        }
    }

    /// #1117: the wait asks a TLS-only port in TLS, whatever its certificate,
    /// and a plain-HTTP question to that port is not an answer.
    #[test]
    fn the_health_wait_speaks_tls_to_a_tls_port() {
        use std::io::{Read, Write};
        use std::sync::Arc;
        use tokio_rustls::rustls::{self, pki_types};
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let key = pki_types::PrivateKeyDer::Pkcs8(ck.key_pair.serialize_der().into());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![ck.cert.der().clone()], key)
        .unwrap();
        let config = Arc::new(config);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        std::thread::spawn(move || {
            for tcp in listener.incoming().flatten() {
                let conn = rustls::ServerConnection::new(config.clone()).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let mut buf = [0u8; 512];
                if tls.read(&mut buf).is_ok() {
                    let _ = tls.write_all(b"HTTP/1.0 200 OK\r\n\r\nok");
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                }
            }
        });
        assert!(
            http_ok(&port, "/healthz", true),
            "TLS health path not reached"
        );
        assert!(
            !http_ok(&port, "/healthz", false),
            "plain HTTP read as healthy"
        );
    }

    /// A README points only at files its template ships: every relative
    /// markdown link `](path)` and every `` `NAME.md` `` it names (#1121: the
    /// odoo README cited an ARCHITECTURE.md that `init` never wrote).
    #[test]
    fn every_readme_points_at_files_it_ships() {
        fn targets(readme: &str) -> Vec<String> {
            let mut out = Vec::new();
            let mut rest = readme;
            while let Some(at) = rest.find("](") {
                rest = &rest[at + 2..];
                let end = rest.find(')').unwrap_or(rest.len());
                let link = rest[..end].split('#').next().unwrap_or("").trim();
                if !link.is_empty() && !link.contains("://") && !link.starts_with("mailto:") {
                    out.push(link.to_string());
                }
            }
            for (i, piece) in readme.split('`').enumerate() {
                let named = i % 2 == 1
                    && piece.ends_with(".md")
                    && piece
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_./-".contains(c));
                if named {
                    out.push(piece.to_string());
                }
            }
            out
        }
        for (tpl, files) in TEMPLATES {
            let Some((_, readme, _)) = files.iter().find(|(rel, _, _)| *rel == "README.md") else {
                continue;
            };
            for want in targets(readme) {
                let want = want.trim_start_matches("./").trim_end_matches('/');
                let ships = files
                    .iter()
                    .any(|(rel, _, _)| *rel == want || rel.starts_with(&format!("{want}/")));
                assert!(
                    ships,
                    "{tpl}: README.md points at {want}, which the template does not ship"
                );
            }
        }
    }

    /// The limits the Delonix manifests declared live on in compose.yaml:
    /// a memory and CPU ceiling for every service of ours, and a read-only
    /// root filesystem (with a tmpfs /tmp) for the application images.
    #[test]
    fn every_compose_file_declares_the_limits() {
        for (tpl, files) in TEMPLATES {
            let compose = files
                .iter()
                .find(|(rel, _, _)| *rel == "compose.yaml")
                .map(|(_, body, _)| *body)
                .unwrap();
            assert!(compose.contains("    mem_limit: "), "{tpl}: no mem_limit");
            assert!(compose.contains("    cpus: "), "{tpl}: no cpus");
            if files.iter().any(|(rel, _, _)| *rel == "artifacts/VMfile") {
                assert!(
                    compose.contains("    read_only: true\n"),
                    "{tpl}: not read-only"
                );
                assert!(
                    compose.contains("    tmpfs:\n      - /tmp\n"),
                    "{tpl}: no tmpfs /tmp"
                );
            }
        }
    }

    /// The steps printed after a template is generated bring the stack up
    /// from compose.yaml — with Delonix, or the same file with Docker — and
    /// never the old build + `stack apply` pair or the tunnel.
    #[test]
    fn the_next_steps_bring_the_stack_up_with_compose() {
        let plain = template_next_steps("node", &Plan::defaults("node"), "cd app && ", "shop");
        assert!(plain.contains("cd app && delonix compose up "), "{plain}");
        assert!(plain.contains("docker compose up -d --build"), "{plain}");
        assert!(plain.contains("curl localhost:8000/"), "{plain}");
        for gone in ["stack apply", "delonix build"] {
            assert!(!plain.contains(gone), "{plain}");
        }
        // fastapi serves TLS itself on its one port: the health check is
        // HTTPS on the TLS port, with the self-signed certificate accepted.
        let api = template_next_steps("fastapi", &Plan::defaults("fastapi"), "", "shop");
        assert!(api.contains("curl -k https://localhost:8443/"), "{api}");
    }

    /// Every template deploys on this node (ADR-0127 D5), so every one points
    /// at `app deploy`; only one with a chart also points at a Kubernetes
    /// environment — an edge template ships no chart, and `-e staging` would
    /// refuse the directory it just generated.
    #[test]
    fn the_next_steps_point_at_app_deploy_and_at_kubernetes_only_with_a_chart() {
        let app = template_next_steps("django", &Plan::defaults("django"), "cd shop && ", "shop");
        assert!(
            app.contains("cd shop && delonix app deploy --name shop   #"),
            "{app}"
        );
        assert!(
            app.contains("cd shop && delonix app deploy --name shop -e staging"),
            "{app}"
        );
        for tpl in ["nginx", "haproxy", "httpd", "odoo", "wordpress"] {
            let edge = template_next_steps(tpl, &Plan::defaults(tpl), "", "edge");
            assert!(
                edge.contains("delonix app deploy --name edge   #"),
                "{tpl}: {edge}"
            );
            assert!(!edge.contains("-e staging"), "{tpl}: {edge}");
        }
    }

    /// Every embedded template, for every `-v` it declares: renders, leaves
    /// no placeholder, every JSON and YAML file parses, and the version shows
    /// up in what was written. One test for all templates, so a new template
    /// (or a new accepted version) is covered the day it is added.
    #[test]
    fn every_template_renders_valid_files_for_each_declared_version() {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
        /// Is this file a Helm chart template — a Go template that only
        /// becomes YAML once `helm template` has run? True for everything
        /// under a chart's `templates/` directory, and for a `.tpl` anywhere
        /// in the chart.
        fn is_helm_template(f: &Path) -> bool {
            let in_chart = f.components().any(|c| c.as_os_str() == "helm");
            let in_templates = f
                .parent()
                .and_then(|d| d.file_name())
                .is_some_and(|n| n == "templates");
            in_chart && (in_templates || f.extension().is_some_and(|e| e == "tpl"))
        }
        for tpl in template_names() {
            let meta = template_meta(tpl);
            let versions: Vec<&str> = if meta.versions.is_empty() {
                vec![meta.version]
            } else {
                assert!(
                    meta.versions.split(',').any(|v| v.trim() == meta.version),
                    "{tpl}: the default version {} is not in versions={}",
                    meta.version,
                    meta.versions
                );
                meta.versions.split(',').map(str::trim).collect()
            };
            for v in versions {
                let (_tmp, dir) = scratch();
                let v_opt = (!v.is_empty()).then_some(v);
                render_template(tpl, &opts(dir.clone(), "my-svc", tpl, v_opt), false)
                    .unwrap_or_else(|e| panic!("{tpl} -v {v}: {e}"));
                let mut files = Vec::new();
                walk(&dir, &mut files);
                let mut version_seen = v.is_empty();
                for f in &files {
                    let Ok(text) = std::fs::read_to_string(f) else {
                        continue;
                    };
                    // A Helm chart's `templates/` holds GO templates, not
                    // YAML: `{{- if .Values.x }}` on a line of its own is not
                    // a YAML node, and `helm lint`/`helm template` are what
                    // judge those files (the templates workflow runs both on
                    // every generated project). Chart.yaml and values.yaml,
                    // which ARE YAML, stay in the check below.
                    if is_helm_template(f) {
                        continue;
                    }
                    for token in [
                        "__NAME__",
                        "__MODULE__",
                        "__PORT__",
                        "__TEMPLATE_VERSION__",
                        "__DISTROLESS_REGISTRY__",
                    ] {
                        assert!(!text.contains(token), "{tpl} -v {v}: {token} left in {f:?}");
                    }
                    version_seen |= text.contains(v);
                    match f.extension().and_then(|e| e.to_str()) {
                        Some("json") => {
                            serde_json::from_str::<serde_json::Value>(&text)
                                .unwrap_or_else(|e| panic!("{tpl} -v {v}: {f:?}: {e}"));
                        }
                        Some("yaml" | "yml") => {
                            for doc in serde_yaml::Deserializer::from_str(&text) {
                                <serde_yaml::Value as serde::Deserialize>::deserialize(doc)
                                    .unwrap_or_else(|e| panic!("{tpl} -v {v}: {f:?}: {e}"));
                            }
                        }
                        _ => {}
                    }
                }
                assert!(version_seen, "{tpl}: -v {v} appears in no generated file");
            }
            if !meta.versions.is_empty() {
                let (_tmp, dir) = scratch();
                let err =
                    render_template(tpl, &opts(dir.clone(), "my-svc", tpl, Some("0.0.1")), false);
                assert!(
                    err.is_err() && !dir.exists(),
                    "{tpl}: -v 0.0.1 was accepted"
                );
            }
        }
    }

    /// Adoption writes the template's CI into a project that uses the
    /// template's package manager and has no CI of its own.
    #[test]
    fn adoption_writes_the_ci_when_the_project_can_run_it() {
        let (_tmp, dir) = scratch();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::write(dir.join("pnpm-lock.yaml"), "").unwrap();
        render_template("node", &opts(dir.clone(), "app", "node", None), false).unwrap();
        assert!(dir.join(".github/workflows/ci.yml").exists());
        assert!(dir.join(".gitlab-ci.yml").exists());
        assert!(dir.join("CONTRIBUTING.md").exists());
        // The same project with npm's lock instead: glue yes, CI no.
        let (_tmp2, dir2) = scratch();
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(dir2.join("package-lock.json"), "{}").unwrap();
        render_template("node", &opts(dir2.clone(), "app", "node", None), false).unwrap();
        assert!(dir2.join("compose.yaml").exists());
        assert!(!dir2.join(".github/workflows/ci.yml").exists());
    }

    /// Every `.yaml`/`.yml` under a rendered project, recursively.
    fn walk_yaml(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk_yaml(&p, out);
            } else if matches!(
                p.extension().and_then(|x| x.to_str()),
                Some("yaml") | Some("yml")
            ) {
                out.push(p);
            }
        }
    }

    fn edge_opts(dir: &Path, template: &str) -> InitOpts {
        InitOpts {
            dir: dir.to_path_buf(),
            name: "edge".into(),
            image: None,
            force: false,
            template: Some(template.into()),
            template_version: None,
            up: false,
            edge: Default::default(),
        }
    }

    /// Every file the scaffold WROTE. `.git` is skipped: since a generated
    /// project is a repository, that directory is there too — and it holds
    /// binary objects whose bytes differ between two runs of the same
    /// template. It is metadata, never generated content, and every walker
    /// over a project has to agree on that.
    fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.file_name().and_then(|n| n.to_str()) == Some(".git") {
                continue;
            }
            if p.is_dir() {
                all_files(&p, out);
            } else {
                out.push(p);
            }
        }
    }

    /// The three edge templates come up with HTTPS: every token is replaced
    /// (the TLS port included), the manifest publishes both ports and mounts
    /// `./tls`, and the key that was generated is private.
    /// Every edge template offers Let's Encrypt by DNS-01 (the only challenge
    /// that works when port 80 of the public address does not reach the host),
    /// and HAProxy, which has no webroot, says so instead of issuing a local
    /// certificate named after the arguments.
    #[test]
    fn every_declared_lockfile_has_a_command_that_never_installs() {
        // Every `lock=` a template declares is one the generator can produce,
        // and none of the commands runs install scripts or fills node_modules.
        let mut seen = 0;
        for tname in TEMPLATES.iter().map(|(n, _)| *n) {
            let Some(lock) = meta_kv(tname, "lock").filter(|l| !l.is_empty()) else {
                continue;
            };
            let (bin, args) = lock_command(lock).unwrap_or_else(|| panic!("{tname}: {lock}"));
            seen += 1;
            if bin == "pnpm" {
                assert!(args.contains(&"--lockfile-only") && args.contains(&"--ignore-scripts"));
            }
            if bin == "composer" {
                assert!(args.contains(&"--no-install"));
            }
        }
        assert!(seen > 0, "no template declares a lock");
        assert!(lock_command("yarn.lock").is_none());
    }

    #[test]
    fn the_edge_templates_offer_lets_encrypt_by_dns() {
        for tpl in ["nginx", "httpd", "haproxy"] {
            let (_tmp, dir) = scratch();
            let plan = Plan {
                port: "18080".into(),
                tls_port: Some("18443".into()),
                hosts: vec!["localhost".into()],
            };
            render_planned(tpl, &edge_opts(&dir, tpl), false, false, &plan).unwrap();
            let run = |args: &[&str]| {
                std::process::Command::new("sh")
                    .arg("scripts/tls.sh")
                    .args(args)
                    .current_dir(&dir)
                    .output()
                    .unwrap()
            };
            let syntax = std::process::Command::new("sh")
                .args(["-n", "scripts/tls.sh"])
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(syntax.status.success(), "{tpl}: {syntax:?}");
            // One argument short: the usage line, before certbot is looked for.
            let usage = run(&["letsencrypt-dns", "example.org"]);
            assert_eq!(usage.status.code(), Some(2), "{tpl}: {usage:?}");
            assert!(
                String::from_utf8_lossy(&usage.stderr).contains("letsencrypt-dns <domain> <email>"),
                "{tpl}: {usage:?}"
            );
            // A certificate this project already holds from ANOTHER CA (staging
            // first, then production) is replaced: certbot alone answers "not
            // yet due for renewal" and keeps it. A stand-in certbot records
            // the options it was given.
            let bin = dir.join("fakebin");
            std::fs::create_dir_all(&bin).unwrap();
            let fake = bin.join("certbot");
            std::fs::write(&fake, "#!/bin/sh\necho \"$@\" > certbot.args\nexit 1\n").unwrap();
            std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            let path = format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let asked = |staging: bool| {
                let mut cmd = std::process::Command::new("sh");
                cmd.args(["scripts/tls.sh", "letsencrypt-dns", "example.org", "-"])
                    .current_dir(&dir)
                    .env("PATH", &path)
                    .env("DNS_AUTH_HOOK", "true")
                    .env_remove("ACME_SERVER")
                    .env_remove("LETSENCRYPT_STAGING");
                if staging {
                    cmd.env("LETSENCRYPT_STAGING", "1");
                }
                cmd.output().unwrap();
                std::fs::read_to_string(dir.join("certbot.args")).unwrap()
            };
            let first = asked(false);
            assert!(
                first.contains("--server https://acme-v02.api.letsencrypt.org/directory"),
                "{tpl}: {first}"
            );
            assert!(!first.contains("--force-renewal"), "{tpl}: {first}");
            std::fs::create_dir_all(dir.join("letsencrypt/renewal")).unwrap();
            std::fs::write(
                dir.join("letsencrypt/renewal/example.org.conf"),
                "[renewalparams]\nserver = https://acme-staging-v02.api.letsencrypt.org/directory\n",
            )
            .unwrap();
            let same_ca = asked(true);
            assert!(!same_ca.contains("--force-renewal"), "{tpl}: {same_ca}");
            let other_ca = asked(false);
            assert!(other_ca.contains("--force-renewal"), "{tpl}: {other_ca}");
            if tpl == "haproxy" {
                let before = std::fs::read(dir.join("tls/tls.crt")).unwrap();
                let http01 = run(&["letsencrypt", "example.org", "-"]);
                assert_eq!(http01.status.code(), Some(2), "{http01:?}");
                assert!(
                    String::from_utf8_lossy(&http01.stderr).contains("letsencrypt-dns"),
                    "{http01:?}"
                );
                assert_eq!(std::fs::read(dir.join("tls/tls.crt")).unwrap(), before);
            }
        }
    }

    #[test]
    fn the_edge_templates_render_with_tls_and_no_token_left() {
        use std::os::unix::fs::PermissionsExt;
        for tpl in ["nginx", "httpd", "haproxy"] {
            let (_tmp, dir) = scratch();
            let plan = Plan {
                port: "18080".into(),
                tls_port: Some("18443".into()),
                hosts: vec!["localhost".into(), "127.0.0.1".into()],
            };
            let cert = render_planned(tpl, &edge_opts(&dir, tpl), false, false, &plan).unwrap();
            assert_eq!(cert, Some(CertSource::SelfSigned), "{tpl}");
            let mut files = Vec::new();
            all_files(&dir, &mut files);
            for f in &files {
                let text = std::fs::read_to_string(f).unwrap();
                for token in [
                    "__PORT__",
                    "__TLS_PORT__",
                    "__NAME__",
                    "__TEMPLATE_VERSION__",
                    "__DISTROLESS_REGISTRY__",
                ] {
                    assert!(
                        !text.contains(token),
                        "{tpl}: {token} left in {}",
                        f.display()
                    );
                }
            }
            let compose = std::fs::read_to_string(dir.join("compose.yaml")).unwrap();
            assert!(
                compose.contains("\"127.0.0.1:18080:18080\""),
                "{tpl}:\n{compose}"
            );
            assert!(
                compose.contains("\"127.0.0.1:18443:18443\""),
                "{tpl}:\n{compose}"
            );
            assert!(compose.contains("./tls:"), "{tpl}:\n{compose}");
            for private in ["tls/tls.key", "tls/tls.pem"] {
                let mode = std::fs::metadata(dir.join(private))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "{tpl}: {private}");
            }
            // Neither the key nor the certificate may reach the image or git.
            for ignore in [".dockerignore", ".gitignore"] {
                let text = std::fs::read_to_string(dir.join(ignore)).unwrap();
                assert!(text.lines().any(|l| l == "tls/"), "{tpl}: {ignore}");
            }
        }
    }

    /// fastapi terminates TLS inside its own container as the non-root `app`
    /// user, so its private key is written world-readable (`tls_key_mode=0644`):
    /// a rootless bind mount surfaces the host-owned key as `root:root` and
    /// without the read bit uvicorn hit `PermissionError: [Errno 13]` loading
    /// it. The certificate bundle (`tls.pem`, which embeds the key and nothing
    /// mounts) stays private, and the default — the edge templates above — is
    /// still 0600.
    #[test]
    fn the_fastapi_tls_key_is_world_readable_for_the_nonroot_app() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, dir) = scratch();
        let plan = Plan::defaults("fastapi");
        assert_eq!(
            plan.tls_port.as_deref(),
            Some("8443"),
            "fastapi declares tls="
        );
        let cert = render_planned(
            "fastapi",
            &opts(dir.clone(), "demo", "fastapi", None),
            false,
            false,
            &plan,
        )
        .unwrap();
        assert_eq!(cert, Some(CertSource::SelfSigned));
        let mode = |p: &str| std::fs::metadata(dir.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode("tls/tls.key"),
            0o644,
            "the key must be readable by `app`"
        );
        assert_eq!(mode("tls/tls.pem"), 0o600, "the bundle stays private");
    }

    /// `tls=` in a template's meta and the `__TLS_PORT__` token go together:
    /// a template that uses the token without declaring the port would render
    /// an empty port, and one that declares it without using it would get a
    /// certificate nothing mounts.
    #[test]
    fn the_tls_token_and_the_tls_meta_key_go_together() {
        for (name, files) in TEMPLATES {
            let uses = files
                .iter()
                .any(|(_, body, _)| body.contains("__TLS_PORT__"));
            assert_eq!(uses, meta_kv(name, "tls").is_some(), "{name}");
        }
    }

    /// Without mkcert the certificate is self-signed here; a second run keeps
    /// what is there instead of replacing a certificate somebody installed.
    #[test]
    fn a_certificate_is_generated_once_and_then_kept() {
        let (_tmp, dir) = scratch();
        let hosts = vec!["localhost".to_string(), "127.0.0.1".to_string()];
        let first = ensure_tls_with(&dir, &hosts, "mkcert-not-installed", 0o600).unwrap();
        assert_eq!(first, CertSource::SelfSigned);
        let crt = std::fs::read(dir.join("tls/tls.crt")).unwrap();
        let key = std::fs::read(dir.join("tls/tls.key")).unwrap();
        assert!(crt.starts_with(b"-----BEGIN CERTIFICATE-----"));
        let pem = std::fs::read(dir.join("tls/tls.pem")).unwrap();
        assert_eq!(pem, [crt.clone(), key].concat());
        let second = ensure_tls_with(&dir, &hosts, "mkcert-not-installed", 0o600).unwrap();
        assert_eq!(second, CertSource::Kept);
        assert_eq!(std::fs::read(dir.join("tls/tls.crt")).unwrap(), crt);
    }

    /// The names end up on a `mkcert` command line: only host names and
    /// address literals pass.
    #[test]
    fn a_certificate_name_is_a_host_or_an_address() {
        for ok in [
            "localhost",
            "shop.example.org",
            "*.example.org",
            "10.0.0.5",
            "::1",
        ] {
            assert!(valid_cert_host(ok), "{ok}");
        }
        for bad in ["", "-install", "a b", "x;y", "$(id)", "a/b"] {
            assert!(!valid_cert_host(bad), "{bad}");
        }
    }

    /// What `--up` says at the end: an HTTPS address for a template that
    /// serves TLS, and the factory credentials for one that has them.
    #[test]
    fn the_up_summary_names_the_address_and_the_credentials() {
        let nginx = up_summary(
            "nginx",
            "edge",
            Path::new("/srv/edge"),
            &Plan::defaults("nginx"),
            Some(CertSource::SelfSigned),
        )
        .join("\n");
        assert!(nginx.contains("https://localhost:8443/"), "{nginx}");
        assert!(nginx.contains("self-signed"), "{nginx}");
        assert!(!nginx.contains("pass:"), "{nginx}");
        assert!(
            nginx.contains("stop:    delonix compose down -f /srv/edge/compose.yaml"),
            "{nginx}"
        );
        for gone in ["stack destroy", "stack apply", "tunnel"] {
            assert!(!nginx.contains(gone), "{nginx}");
        }

        let odoo = up_summary(
            "odoo",
            "erp",
            Path::new("erp"),
            &Plan::defaults("odoo"),
            None,
        )
        .join("\n");
        assert!(odoo.contains("http://localhost:8069/web"), "{odoo}");
        assert!(odoo.contains("user:    admin"), "{odoo}");
        assert!(odoo.contains("pass:    admin"), "{odoo}");
        assert!(odoo.contains("change them"), "{odoo}");

        // An application that serves TLS on its own port (`tls_redirect=no`) has
        // no plain-HTTP port to redirect, so the summary must not promise one —
        // the address and the health check are both HTTPS.
        let api = up_summary(
            "fastapi",
            "demo",
            Path::new("demo"),
            &Plan::defaults("fastapi"),
            Some(CertSource::Mkcert),
        )
        .join("\n");
        assert!(
            api.contains("open:    https://localhost:8443/api/v1/health/ready"),
            "{api}"
        );
        assert!(
            api.contains("health:  https://localhost:8443/api/v1/health/live"),
            "{api}"
        );
        assert!(!api.contains("redirects there"), "{api}");
        assert!(!api.contains("http://localhost:8000"), "{api}");
    }

    /// Laravel's APP_KEY is generated into `.env` by `delonix init` (the
    /// `{random32}` of `.env.tmpl`), which compose.yaml reads — `--up` no
    /// longer creates a secret in the store for it.
    #[test]
    fn laravel_gets_its_app_key_from_the_generated_env() {
        assert_eq!(meta_kv("laravel", "up_secret"), None);
        let (_tmp, dir) = scratch();
        render_template(
            "laravel",
            &opts(dir.clone(), "shop", "laravel", None),
            false,
        )
        .unwrap();
        let env = std::fs::read_to_string(dir.join(".env")).unwrap();
        let key = env
            .lines()
            .find_map(|l| l.strip_prefix("APP_KEY=base64:"))
            .expect("APP_KEY in .env");
        assert!(key.len() >= 43 && !key.contains('{'), "{key}");
        let compose = std::fs::read_to_string(dir.join("compose.yaml")).unwrap();
        assert!(compose.contains("env_file"), "{compose}");
    }

    /// Adoption no longer merely warns about an unignored `.env`: it writes the line.
    /// Before this, a 0600 file of generated passwords sat untracked in a repository
    /// whose `.gitignore` did not cover it, one `git add -A` away from the history.
    #[test]
    fn adoption_puts_env_into_gitignore_whatever_was_there_before() {
        for before in [
            None,                    // no .gitignore at all — the measured case
            Some(""),                // present but empty
            Some("node_modules/\n"), // ends with a newline
            Some("node_modules/"),   // ...and does not
        ] {
            let (_tmp, dir) = scratch();
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(text) = before {
                std::fs::write(dir.join(".gitignore"), text).unwrap();
            }
            assert!(!gitignore_covers_env(&dir));
            ignore_env(&dir).unwrap();
            assert!(
                gitignore_covers_env(&dir),
                "{before:?}: .env still not ignored"
            );
            let after = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
            // What was already there is kept, byte for byte.
            if let Some(text) = before.filter(|t| !t.is_empty()) {
                assert!(after.starts_with(text.trim_end()), "{after:?}");
            }
            assert!(
                !after.contains("\n\n\n"),
                "no run of blank lines: {after:?}"
            );
        }
    }

    /// Adoption warns when the `.env` it wrote (generated passwords) is not
    /// kept out of git by the project's `.gitignore`.
    #[test]
    fn gitignore_covers_env_reads_the_usual_patterns() {
        let (_tmp, dir) = scratch();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!gitignore_covers_env(&dir), "no .gitignore");
        for (text, covered) in [
            ("node_modules/\n", false),
            (".env.local\n", false),
            ("node_modules/\n.env\n", true),
            ("/.env\n", true),
            ("  .env*  \n", true),
            ("*.env\n", true),
        ] {
            std::fs::write(dir.join(".gitignore"), text).unwrap();
            assert_eq!(gitignore_covers_env(&dir), covered, "{text:?}");
        }
    }

    /// `wait=` is read: Odoo declares 300 s, a template that says nothing gets 120.
    #[test]
    fn the_health_wait_comes_from_the_template() {
        assert_eq!(wait_secs("odoo"), 300);
        assert_eq!(wait_secs("nginx"), 120);
    }

    /// A flag is an answer: it replaces the template's port without a prompt,
    /// and what it cannot mean is refused instead of being dropped.
    #[test]
    fn the_port_and_hostname_flags_settle_the_plan() {
        let edge = EdgeArgs {
            port: Some(18080),
            tls_port: Some(18443),
            hostname: vec!["shop.test".into()],
        };
        let plan = plan_for("nginx", false, &edge).unwrap();
        assert_eq!(plan.port, "18080");
        assert_eq!(plan.tls_port.as_deref(), Some("18443"));
        assert!(plan.hosts.iter().any(|h| h == "shop.test"));
        assert!(plan.hosts.iter().any(|h| h == "localhost"));

        // A template with no TLS takes --port and refuses the other two.
        let only_port = EdgeArgs {
            port: Some(18000),
            ..Default::default()
        };
        assert_eq!(plan_for("go", false, &only_port).unwrap().port, "18000");
        let tls_on_go = EdgeArgs {
            tls_port: Some(18443),
            ..Default::default()
        };
        assert!(plan_for("go", false, &tls_on_go).is_err());
        let host_on_go = EdgeArgs {
            hostname: vec!["a.test".into()],
            ..Default::default()
        };
        assert!(plan_for("go", false, &host_on_go).is_err());

        // The same port twice, and a name that is not one.
        let same = EdgeArgs {
            port: Some(18443),
            tls_port: Some(18443),
            ..Default::default()
        };
        assert!(plan_for("nginx", false, &same).is_err());
        let bad = EdgeArgs {
            hostname: vec!["a b;c".into()],
            ..Default::default()
        };
        assert!(plan_for("nginx", false, &bad).is_err());
    }

    /// What identifies the project a Dockerfile builds. Case and the rest of
    /// the line do not matter; a `FROM` that is only part of a word does not
    /// count.
    #[test]
    fn from_lines_reads_the_base_images_and_nothing_else() {
        assert_eq!(
            from_lines("# c\nFROM nginx:1.30-alpine\nCOPY a b\n"),
            vec!["FROM nginx:1.30-alpine"]
        );
        assert_eq!(
            from_lines("FROM golang:1.25 AS build\nFROM alpine:3.22\n"),
            vec!["FROM golang:1.25 AS build", "FROM alpine:3.22"]
        );
        assert!(from_lines("FROMAGE is not a stage\nCOPY a b\n").is_empty());
        // compose.yaml: what runs as it is, never the tag a build gets.
        assert_eq!(
            compose_images(
                "services:\n  app:\n    build: .\n    image: app:dev\n  db:\n    image: postgres:16   # min\n"
            ),
            vec!["image: postgres:16"]
        );
        assert!(compose_images("not: [compose").is_empty());
        // A line whose byte 5 falls INSIDE a character: `&l[..5]` panics on
        // these two (measured — an em dash happens to land on a boundary and
        // would NOT have caught it), and the file is someone else's.
        assert_eq!(
            from_lines("日本語 nota\nFROM alpine:3.22\n"),
            vec!["FROM alpine:3.22"]
        );
        assert!(from_lines("ãéíóú\n").is_empty());
    }

    /// The production bug: `init -t odoo` over a directory that already holds
    /// an nginx project wrote nothing, said "nothing to do" and then `--up`
    /// built the nginx project. Refused now, naming both base images.
    #[test]
    fn a_directory_holding_another_project_is_refused_and_names_both() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        // As an nginx project really is: compose.yaml builds the project's own
        // tag, and the base image is in the Dockerfile beside it.
        let dfile = dir.join("compose.yaml");
        std::fs::write(
            &dfile,
            "name: demo\nservices:\n  demo:\n    build: .\n    image: demo:dev\n",
        )
        .expect("write");
        std::fs::write(dir.join("Dockerfile"), "FROM nginx:1.30-alpine\n").expect("write");
        let outputs = vec![(
            dfile.clone(),
            "name: demo\nservices:\n  demo:\n    image: odoo:20.0\n  db:\n    image: postgres:16\n"
                .to_string(),
            false,
        )];
        let err = refuse_foreign_project(&outputs, "odoo", dir, false)
            .expect_err("a foreign compose.yaml is a conflict");
        let msg = err.to_string();
        assert!(
            msg.contains("nginx:1.30-alpine"),
            "names what is there: {msg}"
        );
        assert!(msg.contains("odoo:20.0"), "names what was asked: {msg}");
        assert!(
            !msg.contains("demo:dev"),
            "the shared tag says nothing: {msg}"
        );
        assert!(msg.contains("delonix compose up"), "{msg}");
        // `--force` is the answer the refusal offers, so it must go through.
        assert!(refuse_foreign_project(&outputs, "odoo", dir, true).is_ok());
    }

    /// The idempotent second `--up` has to keep working: the same template
    /// with the same flags renders byte-identical glue. And a hand-edited
    /// config is the normal state of a generated project — it is not glue and
    /// must never stop anything.
    #[test]
    fn the_same_project_again_goes_through_and_config_is_not_glue() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let dfile = dir.join("compose.yaml");
        let same = "services:\n  web:\n    image: nginx:1.30-alpine\n".to_string();
        std::fs::write(&dfile, &same).expect("write");
        assert!(refuse_foreign_project(&[(dfile, same, false)], "nginx", dir, false).is_ok());

        // An adopted project's own Dockerfile is its business, not glue.
        let own = dir.join("Dockerfile");
        std::fs::write(&own, "FROM python:3.13\n").expect("write");
        assert!(refuse_foreign_project(
            &[(own, "FROM nginx:1.30-alpine\n".to_string(), false)],
            "nginx",
            dir,
            false
        )
        .is_ok());

        let conf = dir.join("nginx.conf");
        std::fs::write(&conf, "worker_processes 2;\n").expect("write");
        assert!(refuse_foreign_project(
            &[(conf, "worker_processes 8;\n".to_string(), false)],
            "nginx",
            dir,
            false
        )
        .is_ok());
    }

    /// `--up` brings up the project's compose.yaml AS IT IS: one the user
    /// edited (a port, a variable) is not a foreign project, and neither the
    /// refusal nor a rewrite stands between it and `compose up`.
    #[test]
    fn up_brings_up_an_edited_compose_file_as_it_is() {
        let (_tmp, dir) = scratch();
        let o = opts(dir.clone(), "shop", "nginx", None);
        render_planned("nginx", &o, false, false, &Plan::defaults("nginx")).unwrap();
        let file = dir.join("compose.yaml");
        let edited = std::fs::read_to_string(&file)
            .unwrap()
            .replace("127.0.0.1:8080:8080", "127.0.0.1:9080:8080");
        std::fs::write(&file, &edited).unwrap();
        render_planned("nginx", &o, false, true, &Plan::defaults("nginx"))
            .expect("--up over an edited compose.yaml goes through");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            edited,
            "left as it is"
        );
    }

    /// A re-scaffold (`init -t` without `--up`) over a compose.yaml that is not
    /// the template's is still refused, and writes nothing; `--force` is the
    /// way through.
    #[test]
    fn a_rescaffold_over_an_edited_compose_file_is_refused() {
        let (_tmp, dir) = scratch();
        let o = opts(dir.clone(), "shop", "nginx", None);
        render_planned("nginx", &o, false, false, &Plan::defaults("nginx")).unwrap();
        let file = dir.join("compose.yaml");
        let edited = format!("{}# mine\n", std::fs::read_to_string(&file).unwrap());
        std::fs::write(&file, &edited).unwrap();
        std::fs::remove_file(dir.join("Dockerfile")).unwrap();
        let err = render_planned("nginx", &o, false, false, &Plan::defaults("nginx"))
            .expect_err("a re-scaffold over a different compose.yaml is refused");
        assert!(err.to_string().contains("--force"), "{err}");
        assert!(!dir.join("Dockerfile").exists(), "the refusal wrote a file");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), edited);
        let forced = InitOpts {
            force: true,
            ..opts(dir.clone(), "shop", "nginx", None)
        };
        render_planned("nginx", &forced, false, false, &Plan::defaults("nginx")).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains("# mine"));
    }

    /// The remedy names the flag that was actually given — `--tls-port 943`
    /// must not be answered with advice about `--port`.
    #[test]
    fn the_privileged_port_remedy_names_the_flag_that_was_given() {
        let msg = privileged_port_message("--tls-port", "943");
        assert!(msg.contains("--tls-port 943"), "{msg}");
        assert!(msg.contains("--tls-port 8943"), "{msg}");
        assert!(!msg.contains("--port 8943"), "{msg}");
        assert!(msg.contains("--low-ports"), "{msg}");
    }

    /// The contract of ADR-0061, as a gate: a project generated from ANY
    /// template is born with the engineering pieces, not with a promise that
    /// someone will add them. Measured before this test: `nginx`, `httpd`,
    /// `haproxy` and `odoo` had no CI, no SonarQube and no CONTRIBUTING at
    /// all, and `nestjs` had lost its commitlint config while its two
    /// siblings kept theirs — nothing said so.
    #[test]
    fn every_template_is_born_with_the_engineering_contract() {
        for (name, files) in TEMPLATES {
            let has = |rel: &str| files.iter().any(|(r, _, _)| *r == rel);
            let body = |rel: &str| {
                files
                    .iter()
                    .find(|(r, _, _)| *r == rel)
                    .map(|(_, c, _)| *c)
                    .unwrap_or("")
            };
            for rel in [
                ".github/workflows/ci.yml",
                ".gitlab-ci.yml",
                "sonar-project.properties",
                "CONTRIBUTING.md",
                "README.md",
            ] {
                assert!(has(rel), "{name} ships no {rel}");
            }
            // The CI is two CIs, and they have to be the same gate: the
            // GitLab one says so in its first lines.
            assert!(
                body(".gitlab-ci.yml").contains(".github/workflows/ci.yml"),
                "{name}: .gitlab-ci.yml does not say it is the same gate as the GitHub one"
            );
            // Conventional Commits: a config where the ecosystem is Node,
            // documented everywhere — never a tool the project assumes is
            // installed.
            assert!(
                body("CONTRIBUTING.md").contains("conventionalcommits.org"),
                "{name}: CONTRIBUTING.md does not document Conventional Commits"
            );
            // The advisory architecture section: what this project is, where
            // it can go, and what NOT to do yet.
            let readme = body("README.md");
            for needle in [
                "## Architecture: where to take this",
                "### What not to do yet",
            ] {
                assert!(
                    readme.contains(needle),
                    "{name}: README.md has no {needle:?} section"
                );
            }
        }
    }

    /// A Node package gets the commitlint config, and the extension has to
    /// match the package's module system — a bare `.js` in a CommonJS package
    /// A template whose entrypoint runs a launcher SCRIPT, and whose manifest
    /// turns on an IN-PROCESS bootstrap, has to put the app root on `sys.path`
    /// BEFORE that bootstrap — and `os.chdir` does not do it.
    ///
    /// The defect this pins (#1038, found on the published v0.2.0): the django
    /// launcher did `os.chdir("/app")` and nothing else, the entrypoint runs it
    /// as a script (so `sys.path[0]` is `/app/docker`), the image's PYTHONPATH
    /// carried only the venv, and the manifest sets `MIGRATE_ON_START=true` —
    /// so Django could not import `config.settings` and the container exited 1
    /// before binding. `delonix init -t django --up` gave up after 120s.
    ///
    /// It checks the ORDER and not just the presence: a path insert after the
    /// bootstrap is the same defect with the line in the file.
    ///
    /// A plain `docker run` of the image never entered that branch (no
    /// `MIGRATE_ON_START` in the environment), which is exactly why the sweep
    /// that validated the 11 templates passed over it.
    #[test]
    fn a_launcher_script_puts_the_app_root_on_sys_path_before_any_in_process_bootstrap() {
        let mut checked = 0;
        for tpl in template_names() {
            let (_tmp, dir) = scratch();
            render_template(tpl, &opts(dir.clone(), "my-svc", tpl, None), false)
                .unwrap_or_else(|e| panic!("{tpl}: {e}"));
            let launcher = dir.join("docker").join("launch.py");
            if !launcher.exists() {
                continue;
            }
            let compose = std::fs::read_to_string(dir.join("compose.yaml")).unwrap();
            // The only in-process bootstrap these templates have today. A new
            // one adds its marker here, beside this one.
            if !compose.contains("MIGRATE_ON_START: \"true\"") {
                continue;
            }
            let src = std::fs::read_to_string(&launcher).unwrap();
            let boot = src.find("execute_from_command_line").unwrap_or_else(|| {
                panic!("{tpl}: compose.yaml enables a bootstrap this launcher does not run")
            });
            // Either the launcher inserts it, or the image declares it.
            let inserted = src.find("sys.path.insert").filter(|&at| {
                at < boot
                    && src[at..]
                        .lines()
                        .next()
                        .is_some_and(|l| l.contains("\"/app\""))
            });
            let declared = ["Dockerfile"].iter().any(|f| {
                std::fs::read_to_string(dir.join(f))
                    .map(|c| {
                        c.lines().any(|l| {
                            l.contains("PYTHONPATH=")
                                && l.split("PYTHONPATH=").nth(1).is_some_and(|v| {
                                    v.split_whitespace()
                                        .next()
                                        .unwrap_or("")
                                        .split(':')
                                        .any(|p| p == "/app")
                                })
                        })
                    })
                    .unwrap_or(false)
            });
            assert!(
                inserted.is_some() || declared,
                "{tpl}: the entrypoint runs docker/launch.py as a script, so sys.path[0] is \
                 its own directory; compose.yaml then turns on an in-process bootstrap that imports \
                 the app. Insert the app root into sys.path BEFORE it, or put /app on the \
                 image's PYTHONPATH — os.chdir does neither (#1038)"
            );
            checked += 1;
        }
        assert!(
            checked > 0,
            "no template matched the shape this gate exists for — it is measuring nothing"
        );
    }

    /// is parsed as CommonJS and the `export default` inside never loads.
    #[test]
    fn the_node_templates_carry_a_commitlint_config() {
        for name in ["node", "nestjs", "nextjs"] {
            let files = TEMPLATES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, f)| *f)
                .unwrap_or_else(|| panic!("no template {name}"));
            assert!(
                files
                    .iter()
                    .any(|(r, _, _)| r.starts_with("commitlint.config.")),
                "{name} ships no commitlint config"
            );
            // And whatever its extension, the adopt path must treat it as a
            // CI file: otherwise it lands in a project whose CI was skipped.
            let rel = files
                .iter()
                .map(|(r, _, _)| *r)
                .find(|r| r.starts_with("commitlint.config."))
                .unwrap();
            assert!(
                CI_FILES.contains(&rel),
                "{name}: {rel} is not in CI_FILES, so adoption writes it without the CI"
            );
        }
    }

    /// Every application template (go, node, nestjs, nextjs, fastapi, django, laravel)
    /// includes VM support: artifacts/VMfile, vm.yaml, artifacts/cloud-init/user-data, and .delonixignore.
    /// This allows `delonix vm image build` to work out-of-the-box.
    #[test]
    fn every_application_template_supports_vm_build() {
        let vm_templates = [
            "go", "node", "nestjs", "nextjs", "fastapi", "django", "laravel", "rust",
        ];

        for name in &vm_templates {
            let (_, files) = TEMPLATES
                .iter()
                .find(|(n, _)| *n == *name)
                .unwrap_or_else(|| panic!("no template {name}"));

            // Check for VMfile
            assert!(
                files.iter().any(|(p, _, _)| *p == "artifacts/VMfile"),
                "template {name} missing artifacts/VMfile"
            );

            // Check for cloud-init/user-data
            assert!(
                files
                    .iter()
                    .any(|(p, _, _)| *p == "artifacts/cloud-init/user-data"),
                "template {name} missing artifacts/cloud-init/user-data"
            );

            // Check for .delonixignore
            assert!(
                files.iter().any(|(p, _, _)| *p == ".delonixignore"),
                "template {name} missing .delonixignore"
            );

            // Check template.meta has vm_support=yes
            let has_vm_support = TEMPLATE_KV
                .iter()
                .find(|(n, _)| *n == *name)
                .map(|(_, pairs)| pairs.iter().any(|(k, v)| *k == "vm_support" && *v == "yes"))
                .unwrap_or(false);
            assert!(
                has_vm_support,
                "template {name} missing vm_support=yes in template.meta"
            );
        }
    }

    /// An existing repository is the project's own history, not ours to add
    /// to: the helper leaves it alone.
    #[test]
    fn an_existing_repository_is_left_alone() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return; // no git here; the scaffold says so and carries on
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("app");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let ok = std::process::Command::new("git")
            .args([
                "-C",
                &dir.display().to_string(),
                "init",
                "--initial-branch=main",
            ])
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(ok, "git init works here");
        assert_eq!(git_init(&dir), None, "an existing repository is left alone");
    }

    /// A nested repository inside someone else's work tree is a trap that only
    /// shows up when a push lands without the files. The helper refuses it and
    /// says why.
    #[test]
    fn a_monorepo_subdirectory_never_gets_a_nested_repository() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let ok = std::process::Command::new("git")
            .args(["-C", &root.display().to_string(), "init"])
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(ok, "git init works here");
        let sub = root.join("svc");
        std::fs::create_dir_all(&sub).expect("mkdir");
        let why = git_init(&sub).expect("a nested repository is refused");
        assert!(why.contains("already inside"), "{why}");
        assert!(!sub.join(".git").exists(), "nothing was created");
    }

    /// A generated project is a git repository from the moment `init`
    /// finishes, so what a template tells you to keep out of git has to be
    /// ignored by the template itself. Measured before this test: `odoo` was
    /// the only one of the eleven with no `.gitignore` at all, while both its
    /// README and its manifest said to move the database password into
    /// `.secrets.env`, "a file you keep OUT of git" — following that advice
    /// put the password in a file git was already watching. `.dockerignore`
    /// keeps a file out of an IMAGE; it is not the same file and not the same
    /// promise.
    ///
    /// The rule is deliberately concrete — a `.gitignore` for everyone, plus
    /// the two paths this engine KNOWS carry a secret — instead of trying to
    /// parse every promise out of prose. A template that invents a third one
    /// is not caught here, and that is written down rather than pretended.
    #[test]
    fn no_template_tells_you_to_keep_a_secret_in_a_file_git_is_watching() {
        for (name, files) in TEMPLATES {
            let body = |rel: &str| files.iter().find(|(r, _, _)| *r == rel).map(|(_, c, _)| *c);
            let ignore = body(".gitignore").unwrap_or_else(|| {
                panic!("{name} ships no .gitignore, so nothing is kept out of git")
            });
            // The private key of a template that serves TLS.
            if meta_kv(name, "tls").is_some() {
                assert!(
                    ignore.lines().any(|l| l.trim() == "tls/"),
                    "{name}: serves TLS and does not ignore tls/"
                );
            }
            // A secrets file the template's own documents point at.
            let points_at_secrets = [".dockerignore", "README.md", "compose.yaml"]
                .iter()
                .filter_map(|r| body(r))
                .any(|c| c.contains(".secrets.env"));
            if points_at_secrets {
                assert!(
                    ignore.lines().any(|l| l.trim() == ".secrets.env"),
                    "{name}: points at .secrets.env and does not ignore it"
                );
            }
        }
    }

    /// Every relative link a generated project's documentation makes has to
    /// RESOLVE in that project.
    ///
    /// The defect this pins (#1121): the `odoo` README said «See also the local
    /// `ARCHITECTURE.md` for this project's current rules» and no such file was
    /// generated. Found alongside, same class: seven READMEs linked
    /// `.env.example` and `laravel`'s gave `cp .env.example .env` as a command,
    /// while nothing produced that file either.
    ///
    /// The denominator is the project as GENERATED, not the template as stored:
    /// `.env.tmpl` is the source of `.env` and is never written itself, and
    /// `tls/` appears for a template that serves TLS.
    ///
    /// Ported from the release line (#1172) in the main→develop sync: this line
    /// fixed the same family of defects (#1170) without a gate for it.
    #[test]
    fn every_relative_link_in_a_generated_project_resolves() {
        let mut checked = 0usize;
        for (name, files) in TEMPLATES {
            let mut have: std::collections::BTreeSet<String> = Default::default();
            for (rel, _, _) in files.iter() {
                if *rel == ".env.tmpl" {
                    // The SOURCE of `.env`; never written itself. `.env.example`
                    // is a curated template file of its own, not derived here.
                    have.insert(".env".into());
                } else {
                    have.insert((*rel).to_string());
                }
                let mut parent = std::path::Path::new(rel).parent();
                while let Some(d) = parent.filter(|d| !d.as_os_str().is_empty()) {
                    have.insert(d.display().to_string());
                    parent = d.parent();
                }
            }
            if !template_meta(name).tls_port.is_empty() {
                for f in ["tls", "tls/tls.crt", "tls/tls.key", "tls/tls.pem"] {
                    have.insert(f.into());
                }
            }
            for (rel, body, _) in files.iter().filter(|(r, _, _)| r.ends_with(".md")) {
                for target in markdown_link_targets(body) {
                    checked += 1;
                    assert!(
                        have.contains(&target),
                        "{name}: {rel} links {target:?}, which a generated project does not have"
                    );
                }
            }
        }
        assert!(checked > 0, "the gate checked no link at all");
    }

    /// The relative link targets of a markdown document: `[text](target)` with
    /// a target that is neither a URL nor a bare anchor. Normalised the way a
    /// reader resolves it — `./x` and `x#frag` both mean `x`.
    fn markdown_link_targets(body: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = body;
        while let Some(i) = rest.find("](") {
            rest = &rest[i + 2..];
            let Some(j) = rest.find(')') else { break };
            let raw = &rest[..j];
            rest = &rest[j + 1..];
            let target = raw.split('#').next().unwrap_or("").trim();
            let target = target.strip_prefix("./").unwrap_or(target);
            if target.is_empty()
                || target.contains("://")
                || target.starts_with("mailto:")
                || target.starts_with('#')
                || target.contains(' ')
            {
                continue;
            }
            out.push(target.to_string());
        }
        out
    }

    /// A `CONTRIBUTING.md` that tells the reader to branch FROM something has
    /// to name a branch the generator actually creates.
    ///
    /// The defect this pins (#1105): twelve of the thirteen templates document
    /// a git-flow whose integration branch is `develop`, and whose first
    /// command is literally `git checkout -b feature/my-thing develop`.
    /// `git_init` created `main` only, so that command answered `fatal:
    /// 'develop' is not a commit` (rc=128) in a repository one minute old. The
    /// gate that existed required the document to EXIST and to cite
    /// conventionalcommits.org; nothing required the flow to be practicable.
    #[test]
    fn a_contributing_that_names_a_base_branch_names_one_the_generator_creates() {
        let mut found = 0usize;
        for (name, files) in TEMPLATES {
            let Some((_, body, _)) = files.iter().find(|(r, _, _)| *r == "CONTRIBUTING.md") else {
                continue;
            };
            // `git checkout -b <new> <base>`: the base is the 5th word.
            for line in body.lines() {
                let Some(at) = line.find("git checkout -b ") else {
                    continue;
                };
                let mut w = line[at..].split_whitespace().skip(4);
                let Some(base) = w.next() else { continue };
                let base = base.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                if base.is_empty() {
                    continue;
                }
                found += 1;
                assert!(
                    GENERATED_BRANCHES.contains(&base),
                    "{name}: CONTRIBUTING.md says to branch from {base:?}, which `delonix init` \
                     does not create (it creates {GENERATED_BRANCHES:?})"
                );
            }
        }
        assert!(found > 0, "the gate found no `git checkout -b` to judge");
    }

    /// `git_init` leaves a repository on `main` with BOTH documented lines.
    /// Skips where `git` is unusable or has no author configured.
    #[test]
    fn git_init_creates_every_documented_branch() {
        let (_tmp, dir) = scratch();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("README.md"), "x").unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(["-C", &dir.display().to_string()])
                .args(args)
                .output()
        };
        if git_init(&dir).is_some() {
            return; // no git, or no author: nothing to judge here.
        }
        let out = git(&["branch", "--format=%(refname:short)"]).unwrap();
        let branches: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .collect();
        for want in GENERATED_BRANCHES {
            assert!(
                branches.iter().any(|b| b == want),
                "`git init` left {branches:?}, without {want:?}"
            );
        }
        let head = git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&head.stdout).trim(),
            "main",
            "the checked-out branch must stay `main`"
        );
    }

    /// No template may tell the reader that Delonix does not expand `${VAR}`.
    ///
    /// The defect this pins (#1120): every template's `compose.yaml` header
    /// said «no `${VAR}` interpolation (Delonix does not expand shell
    /// variables)», and `cmd/compose.rs` has implemented Compose-Spec
    /// interpolation since before v0.2.1 — the comment told users something the
    /// engine does do.
    #[test]
    fn no_template_claims_the_engine_does_not_interpolate() {
        for (name, files) in TEMPLATES {
            for (rel, body, _) in files.iter() {
                assert!(
                    !body.contains("does not expand shell variables"),
                    "{name}: {rel} still claims Delonix does not expand `${{VAR}}`"
                );
            }
        }
    }
}
