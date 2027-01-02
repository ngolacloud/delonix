//! `delonix` — the open-source CLI of the Delonix Runtime: a daemonless,
//! rootless-first, kernel-native container and microVM engine. Homologous to
//! Docker. It knows no consumer: see «Identidade e fronteira do motor» in
//! `AGENTS.md`.
//!
//! Commands grouped semantically (instead of a flat list): `container`
//! (run/ps/stop/rm/exec/logs), `image` (pull/ls/remove/export), `build`
//! (Dockerfile/Delonixfile → image), `vm` (declarative microVMs), `volume`
//! (named volumes), `network` (user networks) and `stack` (applies a whole
//! `delonix-manifest.yaml`). Each group with `apply` also accepts a per-Kind
//! manifest (`delonix <group> apply [-f file]`) — see `cmd::manifest`. Each
//! group lives in `src/cmd/<name>.rs`.

mod cmd;

use clap::{Parser, Subcommand, ValueEnum};
use delonix_model::Result;

/// Shells supported by `delonix completion`.
#[derive(Clone, Copy, ValueEnum)]
enum CompShell {
    Bash,
    Zsh,
    Fish,
    Elvish,
    Powershell,
}

/// Editors `delonix syntax` can hand a VMfile grammar to.
#[derive(Clone, Copy, ValueEnum)]
enum SyntaxEditor {
    Vim,
    Vscode,
}

#[derive(Parser)]
#[command(
    name = "delonix",
    version,
    long_version = long_version_text(),
    about = "Delonix Engine — a daemonless, rootless-first container & microVM engine (kernel-native, Rust). The open-source engine that powers Delonix."
)]
struct Cli {
    /// Output language: `en` (default) or `pt` (Portuguese, pt_AO). Also settable
    /// via `$DELONIX_L18N`. Use with `--help` or `<command> --help` to get help in the chosen language.
    // `global` so the flag PARSES after a subcommand — the help above promises
    // `<command> --help`, and `po::peek_lang` has always honoured `--l18n`
    // anywhere in the argv, so only the declared schema disagreed.
    //
    // `hide` because cb047291 dropped `global = true` for a good reason
    // ("prevent --l18n appearing in all commands"): a global arg joins the
    // `--help` of all 232 subcommands, and `docs/gen.py` embeds that verbatim
    // into every generated page. `hide` is a help-rendering flag and changes no
    // parsing, so the flag is accepted everywhere and listed nowhere, leaving
    // the generated site byte-identical.
    //
    // The cost is that `delonix --help` stops listing it too — `hide` is not
    // selective, and clap copies the root arg into each subcommand as-is, so
    // "visible here, hidden there" is not expressible. Discoverability stays
    // where it already is: the `system info` manual examples, the cheatsheet,
    // and the network guide page, which both call the flag global already.
    #[arg(long = "l18n", value_name = "en|pt", global = true, hide = true)]
    l18n: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

// `Vm` carries `VmCmd`, which has a large `Create` variant (many optional
// flags) — same justification as the `#[allow]` in `cmd::vm::VmCmd`: a CLI enum
// parsed once per invocation, not a hot path.
#[allow(clippy::large_enum_variant)]
/// The two things a program can be told about this CLI: how to complete its
/// commands, and how to colour its files.
#[derive(Subcommand)]
enum CompletionCmd {
    /// Print the shell autocompletion script (bash/zsh/fish/...).
    Shell {
        /// Target shell.
        shell: CompShell,
    },
    /// VMfile syntax highlighting for an editor (vim/vscode).
    Editor {
        /// Target editor.
        editor: SyntaxEditor,
        /// Write the editor's files into this directory instead of printing one to stdout.
        #[arg(value_hint = clap::ValueHint::DirPath, long)]
        dir: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
// Subcommand structs vary wildly in size by design (Container carries the
// biggest arg surface in the CLI) — boxing them would ripple through every
// match arm that destructures `action` by value, for no runtime benefit.
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Start the right project for THIS directory.
    ///
    /// Detects and dispatches to `stack init`/`vm init` with the matching
    /// template, saying what it detected and why.
    ///
    /// ADOPTS an existing, non-empty project instead of scaffolding: only the
    /// build/CI glue (Dockerfile, compose.yaml, CI/CD, SonarQube,
    /// CONTRIBUTING.md) is written, the project's own code is never touched —
    /// a warning follows, since the Dockerfile and compose.yaml still assume
    /// the template's own file layout and need a look before `compose up`.
    ///
    /// The project is left as a git repository on `main`, with one commit
    /// holding everything it was just given — so the next step is adding a
    /// remote and pushing, not four commands of setup. Skipped inside an
    /// existing work tree (a monorepo subdirectory), over an existing
    /// `.git`, and when adopting a project that already has a history.
    Init {
        /// Project directory (default: the current one).
        #[arg(value_hint = clap::ValueHint::DirPath)]
        dir: Option<std::path::PathBuf>,
        /// Project name (default: the directory's name). Lowercase letters, digits and
        /// inner hyphens, because it becomes a container name, an image tag and a
        /// package name.
        #[arg(long)]
        name: Option<String>,
        /// Force a template instead of the detected one (`stack init -t list` shows them).
        #[arg(short = 't', long, add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::templates))]
        template: Option<String>,
        /// Version parameter some templates read — an image tag, a framework
        /// version, or a toolchain version, depending on the template; the
        /// exact accepted form is documented in that template's own README.
        /// Refused with a clear error on a template that has none.
        #[arg(short = 'v', long = "template-version")]
        template_version: Option<String>,
        /// Overwrite files that already exist.
        #[arg(long)]
        force: bool,
        /// After generating a template, brings its compose.yaml up (`delonix compose up`) and waits until it is healthy.
        #[arg(long)]
        up: bool,
        #[command(flatten)]
        edge: cmd::scaffold::EdgeArgs,
    },
    // A subcommand as well as a flag because `<tool> version` is what people type first —
    // git, docker, kubectl and podman all answer to it. It prints the flag's text VERBATIM
    // (`long_version_text`), so the two can never drift into saying different things.
    //
    // Plain `//`, not `///`: clap turns a doc comment into the user's `--help`, and design
    // rationale has no business there. Caught by the i18n guard, which demanded a
    // translation for three paragraphs nobody should have been reading in a help screen.
    /// Print the version (same output as `--version`).
    Version,
    /// Containers: run/ps/stop/rm/exec/logs/update/describe.
    Container {
        #[command(subcommand)]
        action: cmd::container::ContainerCmd,
    },
    // ---- Docker/Podman root verbs ----
    // The everyday container/image verbs, reachable at the ROOT so a Docker or
    // Podman user runs their habitual flows changing only the executable name
    // (`docker run …` → `delonix run …`). These are NOT reimplementations: each
    // carries the SAME clap `Args` struct as its `container <verb>` / `image
    // <verb>` counterpart and dispatches into the SAME handler — a second code
    // path would be the divergence this reuse exists to prevent. The doc strings
    // are copied VERBATIM from those variants so the i18n catalog entry is shared
    // (see `help_i18n_tests`), never a second string to translate.
    //
    // Scope: #930 landed the most frequent flows (run, create, ps, logs,
    // exec, stop, start, restart, rm, pull). This pass completes the
    // Docker/Podman table — the container verbs kill/attach/stats and the
    // image verbs images/rmi/tag/save/load/push — plus the one collision the
    // table forces: `wait`, which this engine already spells at the root for a
    // MANIFEST. `wait` is handled below as a single polymorphic verb, not here,
    // because it is not a plain alias. `login`/`logout` stay group-only (not in
    // the table); `inspect`/`diff` stay type-scoped by documented policy (see
    // `docs/cli-stability.md`): no generic root resolver guesses the Kind.
    /// Run a container from an image (pulls it if missing).
    Run(cmd::container::RunArgs),
    /// Create a container from an image WITHOUT starting it — the engine's `docker create`.
    ///
    /// The record is registered in `Created` state and the rootfs prepared, but no process runs; `container start <id>` launches it later from the same record. Takes every flag `run` does, and pulls the image if missing.
    Create(cmd::container::RunArgs),
    /// List containers.
    #[command(visible_alias = "ls")]
    Ps(cmd::container::PsArgs),
    /// (Re)start stopped/crashed containers. Always detached.
    ///
    /// Reuses the persistent rootfs (writes made inside the container
    /// survive, like in docker) and the same network/ports/volumes as the
    /// original `run`.
    Start(cmd::container::StartArgs),
    /// Stop one or more containers (SIGTERM, then SIGKILL).
    Stop(cmd::container::StopArgs),
    /// Stop then start one or more containers.
    ///
    /// Reuses the persistent rootfs and the original run configuration, like
    /// `start`.
    Restart(cmd::container::RestartArgs),
    /// Remove one or more containers.
    Rm(cmd::container::RmArgs),
    /// Execute a command inside a running container.
    ///
    /// With no command, tries `bash` and falls back to `sh` (which exists in any image) — `container exec -it <id>` is the interactive shell, same as `container exec -it <id> bash` would give if `bash` is there.
    Exec(cmd::container::ExecArgs),
    /// Show the logs (detached containers).
    Logs(cmd::container::LogsArgs),
    /// Send a signal to one or more containers (default SIGKILL).
    ///
    /// Unlike `stop`, does not wait or force a `Stopped` status: the real
    /// outcome (e.g. `Crashed` for a `KILL`) is picked up on the next
    /// observation.
    Kill(cmd::container::KillArgs),
    /// Re-attach to a running container's output stream (output only).
    ///
    /// Same log file `logs -f` reads. Unlike `docker attach`, this is
    /// OUTPUT-ONLY: a detached container's stdin has nowhere to go (this
    /// engine keeps no live conduit to it once started, unlike a persistent
    /// per-container shim) — `-i`/`--stdin` is refused with a clear error
    /// instead of silently doing nothing.
    Attach(cmd::container::AttachArgs),
    /// Resource usage (CPU/memory/PIDs) of the running containers.
    ///
    /// One sample and exits (no stream). With no IDs, shows all running ones.
    Stats(cmd::container::StatsArgs),
    /// Pull an image from a registry.
    Pull(cmd::image::PullArgs),
    /// List local images.
    Images(cmd::image::LsArgs),
    /// Remove a local image.
    Rmi(cmd::image::RemoveArgs),
    /// Give another name/tag to a local image (copies nothing — it's just a new
    /// name for the same content).
    Tag(cmd::image::TagArgs),
    /// Save an image to a portable archive (`docker save`'s counterpart).
    ///
    /// The way to move an image to another machine with no registry. The
    /// archive is an OCI layout WITH the legacy `manifest.json`, so `delonix
    /// image load`, `docker load`, `podman load` and `ctr images import` all
    /// read it.
    Save(cmd::image::SaveArgs),
    /// Load an image from an archive (the counterpart of `save`).
    ///
    /// Reads archives produced by `delonix image save`, `docker save` or
    /// `podman save`.
    Load(cmd::image::LoadArgs),
    /// Publish a local image to an OCI registry.
    ///
    /// Without `target`, publishes under the image's own reference.
    Push(cmd::image::PushArgs),
    // The remaining Docker/Podman ROOT verbs the CLI-parity review found
    // rejected at the parser while their group form already worked: `docker cp`,
    // `docker port`, `docker login`/`logout`, `docker info`/`events`. Added as
    // true aliases — the SAME inline shape and the SAME group handler, docs
    // copied VERBATIM so the i18n catalog entry is shared (never a second string
    // to translate). `inspect` stays type-scoped and `diff` stays the
    // declarative verb, both by documented policy (see `docs/cli-stability.md`):
    // no generic root resolver guesses the Kind.
    /// Copy files between the host and a container.
    ///
    /// Exactly one side is `container:/path` (e.g. `delonix container cp
    /// web:/etc/nginx.conf .`).
    Cp { src: String, dst: String },
    /// Published ports of a container (`hostPort/proto -> containerPort`).
    Port {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::containers))]
        id: String,
    },
    /// Suspend a container's processes (cgroup v2 freezer).
    ///
    /// The state stays in memory, unlike `stop`. Resume with `unpause`.
    Pause {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::containers))]
        ids: Vec<String>,
    },
    /// Resume a container suspended with `pause`.
    Unpause {
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::containers))]
        ids: Vec<String>,
    },
    /// Create an image from a container's CURRENT rootfs state
    /// (whatever was written inside becomes a new layer).
    Commit {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::containers))]
        id: String,
        /// Tag for the new image (e.g. `app:v2`).
        tag: String,
    },
    /// Processes running inside a container (read from `cgroup.procs`).
    Top {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::containers))]
        id: String,
    },
    /// Give a container a new name.
    Rename {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::containers))]
        id: String,
        new_name: String,
    },
    /// Layers of an image (digest + size), from base to top.
    History {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::images))]
        image: String,
    },
    /// Remove one name/tag from an image without deleting its content (`podman untag`).
    Untag {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::images))]
        name: String,
    },
    /// Export a container's filesystem as a tar archive (`docker export`).
    ///
    /// The whole rootfs as an UNCOMPRESSED tar; `/proc`, `/sys` and `/dev`
    /// travel as empty mount points. Unlike `image save`, this carries no image
    /// metadata — just the files, as the container sees their owners.
    Export {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::containers))]
        id: String,
        /// Write to this file instead of stdout (`docker export -o`).
        #[arg(short = 'o', long = "output", value_name = "PATH")]
        output: Option<std::path::PathBuf>,
    },
    /// Create an image from a rootfs tarball (`docker import`).
    ///
    /// The counterpart of `export`: a filesystem tar (plain or gzip) becomes a
    /// single-layer image. Unlike `load`, the tar carries no image metadata, so
    /// the new image has an empty config (no CMD/ENV) — set those at `run` time.
    Import {
        /// The rootfs tar (plain or gzip). `-` reads from stdin.
        input: String,
        /// Name/tag for the new image (e.g. `app:imported`). Optional, like Docker.
        reference: Option<String>,
    },
    /// Search Docker Hub for images (`docker search`).
    ///
    /// Queries the public Docker Hub catalog (docker.io) and prints the
    /// matches: name, stars, official, and a short description.
    Search {
        /// The term to search for (e.g. `nginx`).
        term: String,
        /// Cap the number of results (`docker search --limit`). Default 25.
        #[arg(long, default_value_t = 25, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=100))]
        limit: usize,
    },
    /// Authenticate to an OCI registry.
    ///
    /// Stores the credentials in `<root>/auth.json`, docker/podman format.
    /// The password ALWAYS comes from stdin — never from an argument (it
    /// would end up in the shell history and in /proc).
    Login {
        /// Registry (e.g. `ghcr.io`, `docker.io`).
        registry: String,
        #[arg(short = 'u', long = "username")]
        username: String,
        /// Read the password/token from stdin (the only supported way).
        #[arg(long = "password-stdin")]
        password_stdin: bool,
    },
    /// Remove the stored credentials of a registry.
    Logout {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::registries))]
        registry: String,
    },
    /// Engine state: rootless?, cgroup delegation, network infra, counts.
    Info,
    /// Engine events (create/start/die/remove/…), from oldest to most recent.
    ///
    /// With no daemon, the log is a shared append-only file — each command
    /// appends its own line (see `delonix_node::events`).
    Events {
        /// Follow continuously (Ctrl-C to exit).
        #[arg(short, long, visible_short_alias = 'w')]
        follow: bool,
        /// Show only the last N (default: all).
        #[arg(short = 'n', long)]
        tail: Option<usize>,
        /// Output format: `table` (default) or `json` (ADR-0005). With `-f`, `json` streams ONE OBJECT PER LINE (JSONL) — a JSON array would never close on a stream
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: cmd::output::OutputFormat,
    },
    /// Real multi-container pods (N containers sharing a netns): create/logs/exec/cp/attach/port-forward.
    ///
    /// `describe`/`rm` moved to the generic per-Kind verbs — `delonix describe
    /// pod <name>` / `delonix delete pod <name>`.
    Pod {
        #[command(subcommand)]
        action: cmd::pod::PodCmd,
    },
    /// OCI images: pull/ls/remove/export. `vm image <cmd>` for golden VM images.
    Image {
        #[command(subcommand)]
        action: cmd::image::ImageCmd,
    },
    /// OCI runtime (runc-compatible CLI): create/start/state/kill/delete a
    /// container from a bundle.
    ///
    /// The engine's own init behind the runc contract, so it can sit where
    /// runc/crun do (ADR-0080).
    #[command(name = "oci-runtime")]
    OciRuntime(cmd::oci_runtime::OciRuntimeArgs),
    /// Build an image from a Dockerfile or Delonixfile.
    Build(cmd::build::BuildArgs),
    /// Declarative microVMs: create/ls/start/stop/console.
    ///
    /// `describe`/`rm` moved to the generic per-Kind verbs — `delonix
    /// describe vm <name>` / `delonix delete vm <name>`.
    Vm {
        #[command(subcommand)]
        action: cmd::vm::VmCmd,
    },
    /// System containers on a remote provider: snapshots and other one-off operations.
    ///
    /// Create, change and delete one with `kind: SystemContainer`; this group
    /// holds what a manifest cannot say.
    #[command(name = "systemcontainer")]
    Systemcontainer {
        #[command(subcommand)]
        action: cmd::system_container::SystemContainerCmd,
    },
    /// Unified compute layer over containers AND VMs: ls/stop/rm (ADR-0002).
    ///
    /// Creation stays declarative — see `kind: Workload` (`stack apply`).
    Workload {
        #[command(subcommand)]
        action: cmd::workload::WorkloadCmd,
    },
    /// Named volumes and bind mounts: create/ls/rm/inspect.
    Volume {
        #[command(subcommand)]
        action: cmd::volume::VolumeCmd,
    },
    /// S3-compatible object stores (buckets): ls/inspect/rm.
    Bucket {
        #[command(subcommand)]
        action: cmd::objectstorage::ObjectStorageCmd,
    },
    /// The networks and routes you declare: ls/create/rm/inspect/route.
    ///
    /// For the firewall, the proxy and the live dataplane — the plumbing that
    /// carries these networks — see `delonix net` (ADR-0023).
    Network {
        #[command(subcommand)]
        action: cmd::network::NetworkCmd,
    },
    /// Encrypted-at-rest secret vault — the producer of `run --secret`.
    Secret {
        #[command(subcommand)]
        action: cmd::secret::SecretCmd,
    },
    /// The node's admission ceiling (`kind: RuntimePolicy` / `<root>/policy.json`).
    ///
    /// `stack apply` can raise or tighten it like any other converging Kind —
    /// see `get runtimepolicies`/`describe runtimepolicy`. Lowering it is
    /// never automatic (`stack destroy`/`--prune` never touch it): `policy
    /// unset` is the only way it comes down.
    Policy {
        #[command(subcommand)]
        action: cmd::policy::PolicyCmd,
    },
    /// Kinds a third party adds to this engine: signed schemas, never code.
    ///
    /// With a plugin installed, `validate`, `explain` and `api-resources` know its
    /// Kinds. No command creates them on this node (ADR-0159).
    Plugin {
        #[command(subcommand)]
        action: cmd::plugin::PluginCmd,
    },
    /// Field reference for a Kind, `kubectl explain` style.
    ///
    /// From the SAME generated schema, so it cannot drift from the code.
    ///
    /// `delonix explain Container` · `delonix explain Container.ports` ·
    /// `delonix explain Pod.containers.image`
    ///
    /// A numbered code is explained too: `delonix explain DX-4501` says what it
    /// means and what to do, and `delonix explain codes` lists the dictionary.
    Explain {
        /// `<Kind>[.field[.field…]]`, a code (`DX-4501`), or `codes`.
        path: String,
        /// Which version of a plugin's Kind to show, when it has more than one.
        #[arg(long, value_name = "GROUP/VERSION")]
        api_version: Option<String>,
        /// With a code or `codes`: print JSON, in the chosen language.
        #[arg(long)]
        json: bool,
    },
    /// Every Kind this engine serves: plural, shortnames, apiVersion and form.
    ///
    /// Read from the same registry the parser, the schema and the reconciler
    /// read — there is no second table to disagree with them. It answers «what
    /// can I write in a manifest, and what do I type after `explain`».
    ///
    /// `FORM` is the column that cannot be guessed: it says whether a document
    /// of that Kind survives the load under its own name, which is why a
    /// `kind: Egress` never appears in a plan as `Egress`.
    #[command(name = "api-resources")]
    ApiResources {
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: cmd::output::OutputFormat,
    },
    /// Converge a manifest — the canonical spelling of `stack apply`.
    ///
    /// Promoted to the top because the verb belongs to the MANIFEST, not to one
    /// group: a file with a Network, a Volume and a Pod in it is not a «stack»
    /// operation any more than it is a «network» one.
    Apply {
        #[arg(short = 'f', long = "file", value_hint = clap::ValueHint::FilePath)]
        file: Option<std::path::PathBuf>,
        /// Stack name to own the resources with (`delonix.io/stack`).
        #[arg(long)]
        name: Option<String>,
        /// Print what would be applied, and apply nothing — exiting as the apply
        /// would refuse (5 for a resource another stack owns, DX-5601).
        #[arg(long)]
        dry_run: bool,
        /// Authorize the recreate of a resource whose cold field changed.
        #[arg(long, value_name = "Kind/name")]
        replace: Vec<String>,
        /// Allow stopping and starting a resource whose change converges only across a reboot, keeping its disk (`Kind/name`, or `all`).
        #[arg(long, value_name = "Kind/name")]
        reboot: Vec<String>,
        /// Remove what this stack owns and the manifest no longer declares.
        #[arg(long)]
        prune: bool,
        /// Apply only if this is still the plan: a `planDigest` from `stack
        /// plan -o json` (repeatable, one per network document). A network
        /// document whose digest, recomputed now, is not among them is a
        /// stale plan — refused before anything is written.
        #[arg(long = "plan-digest", value_name = "DIGEST")]
        plan_digest: Vec<String>,
        /// Apply a saved plan from `stack plan -o json`: its change digests gate the apply exactly as `--plan-digest` (ADR-0088 A5). `-f` stays the input.
        #[arg(long = "plan", value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
        plan: Option<std::path::PathBuf>,
    },
    /// Show what an apply would change, and change nothing.
    Plan {
        #[arg(short = 'f', long = "file", value_hint = clap::ValueHint::FilePath)]
        file: Option<std::path::PathBuf>,
        #[arg(long)]
        name: Option<String>,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: cmd::output::OutputFormat,
        /// 0 = no changes, 2 = there are changes, 5 = a conflict the apply would refuse, 1 = error (`terraform plan`).
        #[arg(long)]
        detailed_exitcode: bool,
        /// Plan what `apply --prune` would do; without it, what the manifest no longer declares is listed as kept.
        #[arg(long)]
        prune: bool,
        /// Print WHICH fields the plan compares, per Kind, and exit.
        #[arg(long)]
        fields: bool,
    },
    /// Wait for containers to exit (`docker wait <id>…`), or for a manifest's resources to be ready.
    ///
    /// ONE verb, two forms, selected by GRAMMAR — never by guessing. One or
    /// more positional CONTAINER operands select the container form (blocks
    /// until each exits, prints its exit code, like `container wait`). Zero
    /// operands select the manifest form (blocks until the manifest's resources
    /// are ready). The two grammars are disjoint; mixing them — a container
    /// operand together with `-f`/`--timeout`, which belong only to the manifest
    /// form — is refused, not silently resolved.
    Wait {
        /// Containers to wait on (the `docker wait` form). With none, the
        /// manifest form runs instead.
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::containers))]
        ids: Vec<String>,
        /// Manifest file (manifest form only).
        #[arg(short = 'f', long = "file", value_hint = clap::ValueHint::FilePath)]
        file: Option<std::path::PathBuf>,
        /// Seconds to wait before giving up (exit 124). Manifest form only.
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Work on a manifest without touching the host.
    Manifest {
        #[command(subcommand)]
        action: cmd::manifestcmd::ManifestCmd,
    },
    /// List resources of a Kind — the generic form of ten `ls` commands.
    ///
    /// The Kind is resolved through the same registry `api-resources` prints,
    /// so `pods`, `pod` and `po` are the same question, and a Kind renamed in
    /// v0.64.0 still answers to the name it had.
    Get {
        /// Kind, plural or short name: `pods`, `pod`, `po`.
        kind: String,
        /// Name a resource to get its detail instead of the list.
        names: Vec<String>,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: cmd::output::OutputFormat,
        /// Show only this isolation namespace — only Kinds that HAVE one accept it (refused otherwise, never silently ignored).
        #[arg(short = 'n', long)]
        namespace: Option<String>,
    },
    /// Detail of one resource, in blocks — the generic form of ten `describe`s.
    Describe {
        /// Kind, plural or short name.
        kind: String,
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Remove resources by Kind and name.
    ///
    /// With no name it REFUSES rather than removing every resource of the Kind:
    /// a missing argument is a typo far more often than an intention, and this
    /// verb does not get a second chance to ask.
    Delete {
        /// Kind, plural or short name.
        kind: String,
        names: Vec<String>,
        #[arg(short, long)]
        force: bool,
    },
    /// The manifest, last-applied, and observed values for one resource — side by side.
    ///
    /// `stack plan` already computes this internally for every resource — it
    /// only ever prints the VERDICT (Create/Update/Replace/NoOp). This prints
    /// the three underlying VALUES, for one named resource, side by side.
    Diff {
        /// Kind, plural or short name: `containers`, `container`, `c`.
        kind: String,
        name: String,
        /// Manifest to read (default: `./delonix-manifest.yaml`).
        #[arg(short = 'f', long = "file")]
        file: Option<std::path::PathBuf>,
        /// Exit 2 if DESIRED and OBSERVED differ on any field, 0 otherwise —
        /// same contract as `stack plan --detailed-exitcode`.
        #[arg(long)]
        detailed_exitcode: bool,
    },
    /// What the MACHINE changed since the last apply — the whole stack, no target named.
    ///
    /// `stack plan` answers "what would an apply do", which mixes the edits
    /// someone just made to the FILE with the edits someone made to the NODE.
    /// This drops the manifest from the comparison and keeps the two faces that
    /// belong to the node: the spec stamped on each resource when it was last
    /// applied, and what it looks like now. Whatever differs happened outside
    /// the declarative path.
    ///
    /// The manifest is OPTIONAL: on a node without the repo this still answers,
    /// and says out loud which Kinds it could not enumerate without the file.
    Drift {
        /// Manifest to read (default: `./delonix-manifest.yaml` if present).
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<std::path::PathBuf>,
        /// Only this stack's resources (default: every stack on this node).
        #[arg(long)]
        stack: Option<String>,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: cmd::output::OutputFormat,
        /// Exit 2 when there IS drift (0 = none, 1 = error) — the
        /// `terraform plan -detailed-exitcode` contract, for a CI drift gate.
        #[arg(long)]
        detailed_exitcode: bool,
        /// Re-apply the manifest to reconcile the drift away, instead of only reporting it (needs a manifest).
        #[arg(long)]
        correct: bool,
    },
    /// Score what you already have against what this engine serves.
    ///
    /// `migrate assess -f docker-compose.yml` reads a compose file you have
    /// today and reports EVERY key it uses — served, refused with a written
    /// reason, or not implemented (with this engine's equivalent command where
    /// there is one). Nothing is created, pulled or run.
    Migrate {
        #[command(subcommand)]
        action: cmd::migrate::MigrateCmd,
    },
    /// A small, local preference — never a remote context.
    ///
    /// Only `output` (`table`|`json`) today. The specification's `endpoint`/
    /// `identity`/`tls` context stays out on purpose: ADR-0010 recused the
    /// remote management API, and nobody has named a concrete consumer for
    /// reopening it.
    Config {
        #[command(subcommand)]
        action: cmd::config::ConfigCmd,
    },
    /// Apply a whole manifest (`delonix-manifest.yaml`) — every Kind, in dependency order.
    Stack {
        #[command(subcommand)]
        action: cmd::stack::StackCmd,
    },
    /// Native `docker-compose.yml` support.
    Compose {
        #[command(subcommand)]
        action: cmd::compose::ComposeCmd,
    },
    /// The engine itself: events, state and disk usage.
    System {
        #[command(subcommand)]
        action: cmd::system::SystemCmd,
    },
    /// The build cache: reclaim it without touching anything else.
    ///
    /// `system prune` sweeps the cache too, but only together with every
    /// stopped container and unused image. This group is the cache alone,
    /// spelled as `docker builder prune` spells it.
    Builder {
        #[command(subcommand)]
        action: cmd::builder::BuilderCmd,
    },
    /// Archives of ONE resource (container/pod/vm/stack): create, ls, inspect, restore, schedule, remove.
    ///
    /// The archive carries the record and the DATA of the volumes it uses — not
    /// the image and not the rootfs, which `backup restore` derives by pulling.
    /// A VM is the exception: its overlay disk IS its state, so that one travels.
    ///
    /// For the whole node — registries, secrets, cluster PKI, the event log —
    /// the command is `delonix system snapshot create`, which is a different
    /// scope and not a second door to this one.
    Backup {
        #[command(subcommand)]
        action: cmd::rbackup::BackupCmd,
    },
    /// Pull sources: one reconcile pass, status, suspend and resume (ADR-0021).
    ///
    /// A source is declared with `kind: GitOpsSource` and `stack apply`; this
    /// group acts on one that already exists. Nothing here runs in the
    /// background: a pass fetches, verifies, plans and applies, and exits.
    Gitops {
        #[command(subcommand)]
        action: cmd::gitops::GitopsCmd,
    },
    /// Pipelines: run one now, status, suspend and resume (ADR-0137).
    ///
    /// A pipeline is declared with `kind: Pipeline` and `stack apply`, which
    /// arms a systemd timer that asks its ref every `interval`; `pipeline run`
    /// checks the source out, runs its steps as Jobs in `needs` order on an
    /// ephemeral workspace, records the run and exits. Nothing stays running
    /// between runs. It never applies: what it produces is proposed to a
    /// GitOpsSource, and that pass applies.
    Pipeline {
        #[command(subcommand)]
        action: cmd::pipeline::PipelineCmd,
    },
    /// A catalogued appliance, up and ready to use, in one command (ADR-0144).
    ///
    /// `delonix appliance --image glpi` resolves the product, preflights the
    /// host, pulls by digest, boots it through `vm create` and prints the URL
    /// and the login. It holds no table of products: everything it knows about
    /// one is read from that image's own manifest (ADR-0145), so a new
    /// appliance needs a registry push and no new release of this binary.
    /// `appliance ls` lists what is published. NOT stable: see
    /// `docs/cli-stability.md`.
    // `args_conflicts_with_subcommands`: `--image` and the `ls` subcommand are
    // two different requests, and clap must not try to read both (ADR-0144 A1).
    #[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
    Appliance {
        #[command(flatten)]
        args: cmd::appliance::ApplianceArgs,
        #[command(subcommand)]
        action: Option<cmd::appliance::ApplianceCmd>,
    },
    /// Telemetry: what a `kind: Telemetry` document renders to (ADR-0124).
    ///
    /// The document says what is collected and where it goes; the engine
    /// renders it into the configuration of one OpenTelemetry Collector per
    /// node and never reimplements a telemetry stack. `telemetry config`
    /// prints that configuration, so the abstraction hides nothing.
    Telemetry {
        #[command(subcommand)]
        action: cmd::telemetry::TelemetryCmd,
    },
    /// Applications: generated from a template, registered on this node, deployed.
    ///
    /// `app new` writes a project and records it under its name; `app ls`,
    /// `app get` and `app rm` read and forget the record; `app deploy` builds
    /// the production image, gets it into a cluster whose control-plane
    /// answers, installs the project's own Helm chart and publishes the result.
    App {
        #[command(subcommand)]
        action: cmd::appdeploy::AppCmd,
    },
    /// Kubernetes clusters: `kubeadm` bootstrap, VM provisioning, manifest generation.
    ///
    /// Idempotent `kubeadm` bootstrap over SSH (`kind: KubernetesCluster`), full VM
    /// provisioning, or generating a k8s manifest from a running
    /// container/pod (`cluster kube generate`).
    ///
    /// `delonix cluster --name <cluster> <kubectl…>` runs `kubectl` against
    /// that cluster: `delonix cluster --name dev get pods -A`.
    // `args_conflicts_with_subcommands`: once `--name` is given, the words
    // after it are kubectl's even when one of them is also a `cluster`
    // subcommand (`apply`, `drain`, `uncordon`). Measured with clap 4.6.8.
    #[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
    Cluster {
        /// Run kubectl against this cluster; everything after it goes to kubectl.
        #[arg(long, value_name = "CLUSTER", add = clap_complete::engine::ArgValueCandidates::new(cmd::complete::clusters))]
        name: Option<String>,
        /// The kubectl command and its arguments (with `--name`).
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "KUBECTL"
        )]
        kubectl: Vec<String>,
        #[command(subcommand)]
        action: Option<cmd::cluster::ClusterCmd>,
    },
    /// The plumbing that carries the networks: firewall, proxy, tunnels, namespaces.
    ///
    /// To declare a network or a route, see `delonix network` (ADR-0023). The
    /// line is RESOURCE versus PLUMBING: everything under `delonix network` has
    /// a `kind:` and a registry record, everything here is a verb against the
    /// live dataplane.
    Net {
        #[command(subcommand)]
        action: cmd::net::NetCmd,
    },
    /// What this engine covers of another tool's surface.
    ///
    /// Served, refused with a reason, and never a silent gap. NOT stable: see
    /// `docs/cli-stability.md`.
    Compatibility {
        #[command(subcommand)]
        action: cmd::compatibility::CompatibilityCmd,
    },
    /// What each provider can do, measured on this host against the capability catalog (ADR-0050).
    ///
    /// Providers: libvirt, cloud-hypervisor, proxmox, linux (compute, network and storage).
    /// Supported with evidence, partial with a written limit, unsupported by
    /// the provider, needs an external component, not implemented, or
    /// unavailable on THIS host. NOT stable: see `docs/cli-stability.md`.
    Provider {
        #[command(subcommand)]
        action: cmd::provider::ProviderCmd,
    },
    /// Serve a protocol endpoint on a unix socket, grouped: cri/api/docker-api.
    Serve {
        #[command(subcommand)]
        action: cmd::serve::ServeCmd,
    },
    /// Manage the node CA that signs fleet-member certificates (ADR-0097).
    ///
    /// `node-ca init` creates the CA whose cert is the node API's
    /// `--tls-client-ca` trust anchor and whose key stays with the enrollment
    /// authority (`serve node-enroll`); `node-ca revoke` lists a certificate's
    /// serial in a CRL (`--tls-client-crl`). NOT stable: see `docs/cli-stability.md`.
    NodeCa {
        #[command(subcommand)]
        action: cmd::node_enroll::NodeCaCmd,
    },
    /// Enroll this host as a fleet member: one-time token → CSR → short client cert.
    ///
    /// Generates a key pair and a CSR, exchanges a one-time token at an
    /// enrollment authority (`serve node-enroll`) pinned to the node CA, and
    /// writes the short-lived client certificate the node API (ADR-0096) then
    /// accepts (ADR-0097). NOT stable: see `docs/cli-stability.md`.
    NodeEnroll(cmd::node_enroll::NodeEnrollArgs),
    /// Read a REMOTE node over its own contract (`delonix.node.v1`).
    ///
    /// ADR-0116: what the node is, whether it is healthy, what room it has and which
    /// providers it carries. Needs the client certificate `node-enroll` wrote. Reads
    /// only — a remote mutation is not built, and is refused by name.
    NodeApi {
        #[command(subcommand)]
        action: cmd::node_api::NodeApiCmd,
    },
    /// Model Context Protocol server — a LOCAL, tenancy-free AI control surface.
    ///
    /// ADR-0025. NOT stable: see `docs/cli-stability.md`.
    Mcp {
        #[command(subcommand)]
        action: cmd::mcp::McpCmd,
    },
    /// The service names of exposed containers in the operator's `/etc/hosts`.
    ///
    /// ADR-0048. NOT stable: see `docs/cli-stability.md`.
    Hosts {
        #[command(subcommand)]
        action: cmd::hosts::HostsCmd,
    },
    /// Runtime summary/KPI dashboard (interactive htop-style TUI).
    ///
    /// Global by default, or focused with `--scope`. Renamed from `dash` (§22):
    /// the group is declared NOT stable, and an old spelling that keeps working
    /// is one nobody migrates away from — `delonix dash` now fails loudly
    /// instead of quietly staying the habit. The five per-group `<group> dash`
    /// verbs (`container dash`, `vm dash`, ...) folded into `--scope` for the
    /// same reason: this dashboard was never a Docker/Podman/kubectl verb with
    /// a familiar per-group shape worth preserving five times over.
    Dashboard {
        /// Focus on one kind of resource instead of the global summary.
        #[arg(long, value_enum)]
        scope: Option<cmd::dash::DashScope>,
        /// Print ONE text snapshot and exit (no TUI) — for scripts/CI; the default when stdout is not a terminal.
        #[arg(long)]
        once: bool,
        /// Print ONE snapshot as JSON and exit (no TUI, no ANSI) — for scripts/Grafana JSON datasource.
        #[arg(long)]
        json: bool,
    },
    /// What another program needs to understand this CLI and its files.
    ///
    /// `syntax` folded in here (§21): both arms answer the same question — what
    /// a shell or an editor has to be told — and having them under two roofs
    /// meant nobody looking for one ever found the other.
    Completion {
        #[command(subcommand)]
        action: CompletionCmd,
    },
    /// Manual pages in roff, generated from this binary — one per command.
    Man(cmd::man::ManArgs),
    /// (internal) TCP-connect to a list of ports and print the ones that answer.
    /// NOT for manual use — `vm ls --ports` launches it inside the ingress
    /// holder's netns, which is the only place a cloud-hypervisor VM's address
    /// is routable (see `cmd::vm::fmt_open_ports`).
    #[command(hide = true)]
    ProbePorts {
        /// The address to connect to.
        #[arg(long)]
        ip: String,
        /// Ports to try, comma-separated.
        #[arg(long)]
        ports: String,
        /// Per-port connect timeout.
        #[arg(long = "timeout-ms", default_value = "300")]
        timeout_ms: u64,
    },
    // Why the netns and not the host: a destination named by the engine's own
    // DNS (`http://loki:3100`) resolves ONLY on the network it serves. The CLI
    // on the host is not on that network — the same reason the canary needed a
    // published port. Measured on 2026-12-19: by IP the host reached Loki, by
    // name it answered `error sending request`, because `join_argv` enters with
    // `-m` and the child reads the holder's `resolv.conf`. Same shape as
    // `probe-ports`, one layer up — see `cmd::telemetry::read_back_in_netns`.
    /// (internal) HTTP GET a URL and print the status line and the body.
    /// NOT for manual use — `telemetry probe` launches it inside the collector's
    /// netns, the only place the destination's own name resolves.
    #[command(hide = true)]
    ProbeGet {
        /// The URL to GET.
        #[arg(long)]
        url: String,
        /// Request timeout.
        #[arg(long = "timeout-ms", default_value = "5000")]
        timeout_ms: u64,
    },
    /// (internal) The relay that forwards a libvirt nat VM's published ports
    /// (ADR-0130 D2). NOT for manual use — the libvirt backend's `boot` starts it
    /// on the host and its `stop` ends it (see `port_forward` in that provider).
    #[command(hide = true)]
    VmPortForward {
        /// JSON file with the VM and its canonical published ports.
        #[arg(value_hint = clap::ValueHint::FilePath, long)]
        config: std::path::PathBuf,
    },
    /// (internal) The embedded L7 reverse-proxy that serves the `kind: HTTPRoute`.
    /// NOT for manual use — `stack apply` launches it inside the holder's netns
    /// (see `cmd::httproute`/`cmd::ingress_proxy`).
    #[command(hide = true)]
    IngressProxy {
        /// JSON file with the `ProxyConfig` (listeners + already-resolved routes).
        #[arg(value_hint = clap::ValueHint::FilePath, long)]
        config: std::path::PathBuf,
    },
    // ---- Docker/Podman compatibility shims (hidden) ----
    // Verbs for a daemon, an orchestrator or a VM manager this engine does not
    // run. HIDDEN so they never advertise a feature that is not here, but still
    // reachable so a ported `docker swarm …`/`podman machine …` script meets an
    // ACTIONABLE error (pointing at `serve docker-api`) instead of the bare
    // `unrecognized subcommand`. Each swallows its trailing args.
    /// Docker/Podman daemon/orchestration feature not run by this daemonless engine — see `serve docker-api`.
    #[command(hide = true)]
    Swarm {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Docker/Podman daemon/orchestration feature not run by this daemonless engine — see `serve docker-api`.
    #[command(hide = true)]
    Node {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Docker/Podman daemon/orchestration feature not run by this daemonless engine — see `serve docker-api`.
    #[command(hide = true)]
    Service {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Docker/Podman daemon/orchestration feature not run by this daemonless engine — see `serve docker-api`.
    #[command(hide = true)]
    Machine {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Docker/Podman daemon/orchestration feature not run by this daemonless engine — see `serve docker-api`.
    #[command(hide = true)]
    Context {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    // ---- BuildKit front-end shims (hidden) ----
    // `buildx`/`builder`/`bake` are Docker's BuildKit CLIs; this engine builds
    // with its own `build`/`compose build`, not BuildKit. Hidden, but reachable
    // so a ported `docker buildx …` meets an actionable pointer, not
    // `unrecognized subcommand`.
    /// Docker BuildKit front-end not implemented — use `delonix build`.
    #[command(hide = true)]
    Buildx {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Docker BuildKit front-end not implemented — use `delonix build`.
    #[command(hide = true)]
    Bake {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    // ---- CRIU checkpoint/restore shims (hidden) ----
    // `checkpoint`/`restore` need CRIU, which this engine does not integrate yet.
    // Hidden, but reachable so a ported script meets an actionable error.
    /// Checkpoint/restore needs CRIU, which this engine does not integrate yet.
    #[command(hide = true)]
    Checkpoint {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

/// The `--version` business card (the `-V` keeps the short, stable line for
/// scripts): build identity + what to do next. It's the first thing a new user
/// runs — it deserves to point the way.
fn long_version_text() -> &'static str {
    use cmd::po::t;
    // Deliberate, one-off leak: the clap builder requires &'static str (without
    // the "string" feature), and this runs once per process — not an
    // accumulating leak. clap prints "<name> <long_version>" — the text does
    // NOT repeat the name.
    Box::leak(
        format!(
            "{v}\n\
         {tag}\n\
         commit: {hash}{since} · built: {date} · {lic}\n\
         \n\
         {try_}:\n\
         \x20 delonix container run -d -p 8080:80 nginx   # {c1}\n\
         \x20 delonix vm create dev                       # {c2}\n\
         \x20 delonix cluster create                      # {c3}\n\
         \x20 delonix stack init && delonix stack apply   # {c4}\n\
         \x20 delonix dashboard                           # {c5}\n\
         \n\
         {docs}: https://ngolacloud.github.io/delonix/ · delonix <group> --help",
            v = env!("CARGO_PKG_VERSION"),
            tag = t("daemonless, rootless-first container & microVM engine (kernel-native, Rust)"),
            hash = env!("DELONIX_GIT_HASH"),
            since = match env!("DELONIX_GIT_SINCE").split_once('|') {
                Some((n, tag)) => format!(
                    " ({})",
                    cmd::po::tf("+{n} commits since {tag}", &[("n", n), ("tag", tag)])
                ),
                None => String::new(),
            },
            date = env!("DELONIX_BUILD_DATE"),
            lic = "Apache-2.0",
            try_ = t("get started"),
            c1 = t("a web service in seconds"),
            c2 = t("declarative microVMs"),
            c3 = t("local Kubernetes (kind mode, no Docker)"),
            c4 = t("a complete declarative project"),
            c5 = t("htop-style dashboard"),
            docs = t("docs"),
        )
        .into_boxed_str(),
    )
}

/// The fully-dressed `Command`: parsed from the derive, translated if the
/// session is Portuguese, then given the manual.
///
/// Extracted from `run` because `delonix man` renders the SAME tree to roff.
/// Building it a second time by hand there is how a manpage ends up describing
/// a CLI that no longer exists — the whole reason the pages are generated.
pub fn build_command() -> clap::Command {
    let mut command = <Cli as clap::CommandFactory>::command();
    if cmd::output::is_pt() {
        // Help source in EN; in pt, rewrite about/help via the pt.po catalog.
        command = cmd::po::translate_help(command);
    }
    // The manual (COMMAND MAP / EXAMPLES / SEE ALSO) goes on AFTER the
    // translation, not before: the map's category labels are built here, and a
    // pass that rewrote help strings afterwards would have to know to leave
    // this tail alone. Order is the cheap way to make that impossible.
    let command = cmd::manual::apply(command);
    // Docker-style flag sections for `run`/`create` (the shared `RunArgs`). Only
    // sets `help_heading`, so it composes with the translation above (which only
    // rewrites help text) in either order.
    cmd::help::with_flag_headings(command)
}

/// The `init`s whose FLAGS are filtered once a template is named. They do NOT
/// take the same flags: `EdgeArgs` (`--port`/`--tls-port`/`--hostname`) is
/// flattened into `init` and `stack init`, while `vm init` takes only
/// `--template-version`. Hence `hide_if_present` below rather than a per-path
/// list of which flag lives where — `mut_arg` on an arg a command does not
/// have PANICS, and panicking here would do it in the middle of the user's
/// command line, on every TAB.
///
/// NOT every `init` that takes `-t`: `container init` takes one too and is
/// deliberately absent, so its `--tls-port` keeps being offered even on a
/// template that refuses it. That is a narrower list than
/// `template_value_completion_tests::TEMPLATE_INIT_PATHS_WITH_T`, which is the
/// four — the two lists are two different facts now, and the comment above each
/// says which. Completing the template VALUE is independent of this filter and
/// covers `container init`.
const TEMPLATE_INIT_PATHS: &[&[&str]] = &[&["init"], &["stack", "init"], &["vm", "init"]];

/// The template already named on the line being completed (`-t go`, `-t=go`,
/// `--template go`, `--template=go`), if any.
///
/// Reading the raw argv is not a shortcut here: `CompleteEnv` is handed the
/// words to complete and the tree has to be shaped BEFORE clap parses them,
/// which is the same ordering problem `po::peek_lang` solves for the language.
fn peek_template() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "-t" || a == "--template" {
            return args.next().filter(|v| !v.starts_with('-'));
        }
        for p in ["--template=", "-t="] {
            if let Some(v) = a.strip_prefix(p) {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// The tree `clap_complete` completes against: the real one, minus the flags
/// the named template cannot honour.
///
/// `delonix init -t go --<TAB>` used to offer `--tls-port` and `--hostname` on
/// a template that does not serve TLS, and `-v` on one with no version
/// parameter — suggestions whose only outcome is the refusal in
/// `scaffold::settle_plan` ("template 'go' does not serve TLS") or in the
/// version check. The refusals stay: this hides the flag at TAB time, it does
/// not police it, and completing is the one moment where we know the template
/// before the command runs.
///
/// Only completion uses this. `build_command` is deliberately untouched, so
/// `--help` and the generated manpages keep describing every flag the command
/// accepts regardless of template.
fn completion_tree() -> clap::Command {
    let cmd = expand_completion_aliases(<Cli as clap::CommandFactory>::command());
    match peek_template() {
        Some(t) => hide_flags_the_template_refuses(cmd, &t),
        None => cmd,
    }
}

/// The completion engine groups a command and its aliases under one candidate ID.
/// Give each visible spelling its own ID in the completion tree so an empty
/// prefix offers both `ps` and `ls`, with the same flags and description.
fn expand_completion_aliases(cmd: clap::Command) -> clap::Command {
    let mut extra = Vec::new();
    let cmd = cmd.mut_subcommands(|child| {
        let child = expand_completion_aliases(child);
        let visible: Vec<_> = child.get_visible_aliases().map(str::to_owned).collect();
        if visible.is_empty() {
            return child;
        }
        let hidden: Vec<_> = child.get_aliases().map(str::to_owned).collect();
        let canonical = child.alias(None);
        for name in visible {
            extra.push(canonical.clone().name(name));
        }
        canonical.aliases(hidden)
    });
    cmd.subcommands(extra)
}

/// Split from `completion_tree` so it can be tested: the tree is the testable
/// part, `peek_template`'s argv is not.
fn hide_flags_the_template_refuses(cmd: clap::Command, template: &str) -> clap::Command {
    if !cmd::scaffold::template_is_known(template) {
        return cmd;
    }
    let hide_tls = !cmd::scaffold::template_supports_tls(template);
    let hide_version = !cmd::scaffold::template_has_version(template);
    if !hide_tls && !hide_version {
        return cmd;
    }
    // `hide` rather than removal: clap_complete skips hidden args, and an arg
    // that is still THERE keeps parsing (and refusing) exactly as before.
    let hide_if_present = |c: clap::Command, id: &str| -> clap::Command {
        if c.get_arguments().any(|a| a.get_id() == id) {
            c.mut_arg(id, |a| a.hide(true))
        } else {
            c
        }
    };
    let strip = |c: clap::Command| -> clap::Command {
        let mut c = c;
        if hide_tls {
            c = hide_if_present(c, "tls_port");
            c = hide_if_present(c, "hostname");
        }
        if hide_version {
            c = hide_if_present(c, "template_version");
        }
        c
    };
    TEMPLATE_INIT_PATHS
        .iter()
        .fold(cmd, |acc, path| mut_at(acc, path, &strip))
}

/// What `delonix init -t <template> --<TAB>` offers.
///
/// The accessors these tests cover shipped in `cb047291` with doc comments
/// saying «used by autocomplete to filter unsupported flags» and NO caller, so
/// `clippy -D warnings` failed on two `dead_code`s and the filtering never
/// happened. Testing the tree, not the shell, is the point: the shell protocol
/// is `clap_complete`'s to keep working, the per-template shape is ours.
#[cfg(test)]
mod completion_filter_tests {

    #[test]
    fn tab_lists_each_visible_spelling_with_its_description() {
        for (group, name, alias) in [
            (None, "ps", "ls"),
            (Some("container"), "ps", "ls"),
            (Some("image"), "remove", "rm"),
        ] {
            let words: Vec<_> = std::iter::once("delonix")
                .chain(group)
                .chain([""])
                .map(std::ffi::OsString::from)
                .collect();
            let index = words.len() - 1;
            let candidates =
                clap_complete::engine::complete(&mut super::completion_tree(), words, index, None)
                    .unwrap();
            let description = |spelling: &str| {
                candidates
                    .iter()
                    .find(|c| c.get_value() == std::ffi::OsStr::new(spelling))
                    .and_then(|c| c.get_help())
                    .map(ToString::to_string)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| panic!("missing TAB description for {group:?} {spelling}"))
            };
            assert_eq!(description(name), description(alias));
        }
    }
    use clap::CommandFactory;

    /// Whether `arg` is hidden (i.e. not offered) under `path`, for `template`.
    fn hidden(template: &str, path: &[&str], arg: &str) -> bool {
        let tree = super::hide_flags_the_template_refuses(super::Cli::command(), template);
        let mut cur = &tree;
        for seg in path {
            cur = cur
                .get_subcommands()
                .find(|s| s.get_name() == *seg)
                .unwrap_or_else(|| panic!("no subcommand {seg}"));
        }
        let is_hidden = cur
            .get_arguments()
            .find(|a| a.get_id() == arg)
            .unwrap_or_else(|| panic!("no arg {arg} under {}", path.join(" ")))
            .is_hide_set();
        is_hidden
    }

    /// `go` declares `version=` and no `tls=`: the TLS pair goes, `-v` stays.
    #[test]
    fn a_template_without_tls_stops_offering_the_tls_pair() {
        for path in [&["init"][..], &["stack", "init"][..]] {
            assert!(hidden("go", path, "tls_port"), "{path:?}");
            assert!(hidden("go", path, "hostname"), "{path:?}");
            assert!(
                !hidden("go", path, "template_version"),
                "go has version=1.26, so -v must still be offered: {path:?}"
            );
        }
    }

    /// `nginx` declares both, so nothing is hidden anywhere.
    #[test]
    fn a_template_with_tls_and_a_version_hides_nothing() {
        for arg in ["tls_port", "hostname", "template_version"] {
            assert!(!hidden("nginx", &["init"], arg), "{arg}");
        }
    }

    /// An unknown name — which under TAB is mostly a HALF-TYPED one — must hide
    /// nothing. `template_meta` answers for it with its own no-version/no-TLS
    /// defaults, so the tempting `template_supports_tls` alone would quietly
    /// hide every flag while the operator is still typing `ngi`.
    #[test]
    fn an_unknown_or_half_typed_template_hides_nothing() {
        for name in ["nonsense", "", "ngi"] {
            for arg in ["tls_port", "hostname", "template_version"] {
                assert!(!hidden(name, &["init"], arg), "{name}/{arg}");
            }
        }
    }

    /// `python` is an alias of `fastapi` (`TEMPLATE_ALIASES`). An alias has to
    /// answer like its target, or `-t python` filters as if it were unknown.
    #[test]
    fn an_alias_filters_like_the_template_it_resolves_to() {
        for arg in ["tls_port", "hostname"] {
            assert_eq!(
                hidden("python", &["init"], arg),
                hidden("fastapi", &["init"], arg),
                "{arg}"
            );
        }
    }

    /// `vm init` takes `-t` and `--template-version` but NOT the flattened
    /// `EdgeArgs`. `mut_arg` panics on an argument a command does not have, and
    /// a completer panics in the middle of the operator's command line — this
    /// is the regression that made `delonix init -t go --<TAB>` print a
    /// backtrace instead of suggestions.
    #[test]
    fn an_init_without_the_edge_args_is_left_alone_instead_of_panicking() {
        let tree = super::hide_flags_the_template_refuses(super::Cli::command(), "go");
        let vm_init = tree
            .get_subcommands()
            .find(|s| s.get_name() == "vm")
            .and_then(|vm| {
                vm.get_subcommands()
                    .find(|s| s.get_name() == "init")
                    .cloned()
            })
            .expect("vm init");
        assert!(
            vm_init.get_arguments().all(|a| a.get_id() != "tls_port"),
            "precondition: vm init has no --tls-port, which is why hide_if_present exists"
        );
        assert!(!hidden("go", &["vm", "init"], "template_version"));
    }

    /// `--help` and the generated manpages describe the command, not one
    /// template's subset of it, so the real tree keeps every flag visible.
    #[test]
    fn the_help_tree_is_not_filtered() {
        let help = super::build_command();
        let init = help
            .get_subcommands()
            .find(|s| s.get_name() == "init")
            .expect("init");
        for arg in ["tls_port", "hostname", "template_version"] {
            assert!(
                !init
                    .get_arguments()
                    .find(|a| a.get_id() == arg)
                    .expect(arg)
                    .is_hide_set(),
                "{arg} must stay in --help"
            );
        }
    }
}

/// The Docker/Podman `-i`/`-t`/`-it` spelling must PARSE on `run` and `create`.
/// Rejecting `-it` broke every interactive script on the first line
/// (`error: unexpected argument '-i' found`), measured against docker 29.9.2
/// and podman 4.9.3 in `tests/cli-parity/differential/flow1_interactive.py`.
/// The flags are accepted for parity; the daemonless foreground run already
/// inherits the operator's TTY, so behaviour was never the gap — recognition
/// was. A clap parse test, no engine needed.
/// The boot units' `ExecStart`/`ExecStop` are argv for THIS parser, so a test
/// of the unit's text alone proves nothing: it is how `start -n <ns> <name>`, a
/// flag `container start`/`vm start` do not have, shipped and kept every
/// namespaced workload down after a reboot (2026-12-02 production review, H1).
#[cfg(test)]
mod boot_unit_argv_tests {
    use clap::Parser;

    fn exec_argvs(unit: &str) -> Vec<Vec<String>> {
        unit.lines()
            .filter_map(|l| {
                l.strip_prefix("ExecStart=")
                    .or_else(|| l.strip_prefix("ExecStop="))
            })
            .map(|cmd| {
                let mut v: Vec<String> = cmd.split_whitespace().map(str::to_owned).collect();
                v[0] = "delonix".into();
                v
            })
            .collect()
    }

    #[test]
    fn every_boot_unit_command_parses() {
        for ns in ["default", "teamA"] {
            let units = [
                crate::cmd::boot::container_unit(
                    ns,
                    "db",
                    "always",
                    "/r",
                    "/b",
                    "default.target",
                    None,
                ),
                crate::cmd::boot::vm_unit(ns, "db", "always", "/r", "/b", "default.target"),
            ];
            for u in &units {
                let argvs = exec_argvs(u);
                assert_eq!(argvs.len(), 2, "{u}");
                for argv in argvs {
                    if let Err(e) = super::Cli::try_parse_from(&argv) {
                        panic!("{argv:?} does not parse: {e}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod run_interactive_flag_parity_tests {
    use clap::Parser;

    fn parses(argv: &[&str]) -> bool {
        super::Cli::try_parse_from(argv).is_ok()
    }

    #[test]
    fn run_accepts_the_docker_interactive_spellings() {
        // The combined form scripts actually type, then each half.
        assert!(parses(&["delonix", "run", "--rm", "-it", "busybox", "sh"]));
        assert!(parses(&["delonix", "run", "-i", "busybox", "sh"]));
        assert!(parses(&["delonix", "run", "-t", "busybox", "sh"]));
        assert!(parses(&["delonix", "run", "-dit", "busybox", "sh"]));
        // Long forms too.
        assert!(parses(&[
            "delonix",
            "run",
            "--interactive",
            "--tty",
            "busybox"
        ]));
    }

    #[test]
    fn create_accepts_them_too() {
        // `create` shares `RunArgs`, so `docker create -it` must parse as well.
        assert!(parses(&["delonix", "create", "-it", "busybox", "sh"]));
    }

    #[test]
    fn run_accepts_platform() {
        assert!(parses(&[
            "delonix",
            "run",
            "--platform",
            "linux/amd64",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--platform",
            "linux/arm64",
            "busybox"
        ]));
    }

    #[test]
    fn run_accepts_umask_and_cgroupns() {
        assert!(parses(&["delonix", "run", "--umask", "0077", "busybox"]));
        assert!(parses(&[
            "delonix",
            "run",
            "--cgroupns",
            "private",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--cgroupns",
            "host",
            "busybox"
        ]));
    }

    #[test]
    fn run_accepts_the_docker_pull_policy() {
        for p in ["missing", "always", "never"] {
            assert!(parses(&["delonix", "run", "--pull", p, "busybox"]), "{p}");
            assert!(
                parses(&["delonix", "create", "--pull", p, "busybox"]),
                "{p}"
            );
        }
        // An unknown policy is refused by the parser, never silently ignored.
        assert!(!parses(&[
            "delonix",
            "run",
            "--pull",
            "sometimes",
            "busybox"
        ]));
    }

    #[test]
    fn run_accepts_the_docker_network_and_cpuset_spellings() {
        // `--network`/`--cpuset-cpus` are the Docker spellings aliased onto
        // `--net`/`--cpuset`.
        assert!(parses(&["delonix", "run", "--network", "mynet", "busybox"]));
        assert!(parses(&[
            "delonix",
            "run",
            "--cpuset-cpus",
            "0-1",
            "busybox"
        ]));
    }

    #[test]
    fn run_accepts_cidfile_and_shm_size() {
        assert!(parses(&[
            "delonix",
            "run",
            "--cidfile",
            "/tmp/x.cid",
            "busybox"
        ]));
        assert!(parses(&["delonix", "run", "--shm-size", "128m", "busybox"]));
        assert!(parses(&[
            "delonix",
            "create",
            "--cidfile",
            "/tmp/y.cid",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--shm-size",
            "1g",
            "busybox"
        ]));
    }

    #[test]
    fn run_accepts_the_docker_cgroup_flags() {
        assert!(parses(&[
            "delonix",
            "run",
            "--pids-limit",
            "100",
            "busybox"
        ]));
        assert!(parses(&["delonix", "run", "--pids-limit", "-1", "busybox"]));
        assert!(parses(&[
            "delonix",
            "run",
            "--memory-reservation",
            "256m",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--memory-swap",
            "1g",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--memory-swap",
            "-1",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--pids-limit",
            "100",
            "busybox"
        ]));
    }

    #[test]
    fn run_accepts_the_docker_cpu_shares_blkio_and_oom_flags() {
        // `--cpu-shares` (2..=262144), `--blkio-weight` (10..=1000) and the now
        // visible `--oom-score-adj` (-1000..=1000) must parse on run AND create.
        assert!(parses(&[
            "delonix",
            "run",
            "--cpu-shares",
            "512",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--blkio-weight",
            "500",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--oom-score-adj",
            "-500",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--cpu-shares",
            "1024",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--blkio-weight",
            "10",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--oom-score-adj",
            "1000",
            "busybox"
        ]));
        // Out-of-range values are refused at parse, never clamped silently.
        assert!(!parses(&["delonix", "run", "--cpu-shares", "1", "busybox"]));
        assert!(!parses(&[
            "delonix",
            "run",
            "--cpu-shares",
            "262145",
            "busybox"
        ]));
        assert!(!parses(&[
            "delonix",
            "run",
            "--blkio-weight",
            "9",
            "busybox"
        ]));
        assert!(!parses(&[
            "delonix",
            "run",
            "--blkio-weight",
            "1001",
            "busybox"
        ]));
        assert!(!parses(&[
            "delonix",
            "run",
            "--oom-score-adj",
            "-1001",
            "busybox"
        ]));
        assert!(!parses(&[
            "delonix",
            "run",
            "--oom-score-adj",
            "1001",
            "busybox"
        ]));
    }

    #[test]
    fn run_accepts_the_docker_ipc_and_pid_modes() {
        assert!(parses(&["delonix", "run", "--pid", "host", "busybox"]));
        assert!(parses(&["delonix", "run", "--ipc", "host", "busybox"]));
        assert!(parses(&["delonix", "run", "--pid", "private", "busybox"]));
        assert!(parses(&["delonix", "run", "--ipc", "private", "busybox"]));
        assert!(parses(&["delonix", "run", "--uts", "host", "busybox"]));
        assert!(parses(&["delonix", "run", "--uts", "private", "busybox"]));
    }

    #[test]
    fn run_accepts_mount_syntax() {
        assert!(parses(&[
            "delonix",
            "run",
            "--mount",
            "type=bind,source=/etc,target=/x,readonly",
            "busybox",
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--mount",
            "type=volume,source=data,target=/d",
            "busybox",
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--mount",
            "type=tmpfs,target=/t,tmpfs-size=16m",
            "busybox",
        ]));
    }

    #[test]
    fn docker_shim_verbs_parse_into_their_variant() {
        use clap::Parser;
        // Hidden shims: a ported `docker swarm …`/`podman machine …` must PARSE
        // (so the dispatch can give the actionable refusal), never fail at clap
        // with "unrecognized subcommand". The trailing args are swallowed.
        let parse = |v: &str| {
            super::Cli::try_parse_from(["delonix", v, "init", "--flag", "x"])
                .unwrap_or_else(|e| panic!("`{v}` must parse as a shim, not error at clap: {e}"))
                .cmd
        };
        assert!(matches!(parse("swarm"), super::Cmd::Swarm { .. }));
        assert!(matches!(parse("node"), super::Cmd::Node { .. }));
        assert!(matches!(parse("service"), super::Cmd::Service { .. }));
        assert!(matches!(parse("machine"), super::Cmd::Machine { .. }));
        assert!(matches!(parse("context"), super::Cmd::Context { .. }));
        assert!(matches!(parse("buildx"), super::Cmd::Buildx { .. }));
        // `builder` is no longer a shim: it is a real group with a working
        // `prune` (see `cmd::builder`). The BuildKit pointer is still there,
        // but it now lives in the unknown subcommand rather than in the group,
        // so a ported `docker builder build …` still meets it.
        assert!(matches!(
            super::Cli::try_parse_from(["delonix", "builder", "build", "."])
                .expect("`builder <unknown>` must parse, so the shim can answer")
                .cmd,
            super::Cmd::Builder { .. }
        ));
        assert!(matches!(parse("bake"), super::Cmd::Bake { .. }));
        assert!(matches!(parse("checkpoint"), super::Cmd::Checkpoint { .. }));
    }

    #[test]
    fn run_accepts_init() {
        assert!(parses(&["delonix", "run", "--init", "busybox", "sh"]));
        assert!(parses(&["delonix", "create", "--init", "busybox"]));
    }

    #[test]
    fn run_accepts_label_file_and_annotation() {
        assert!(parses(&[
            "delonix",
            "run",
            "--label-file",
            "/tmp/x.labels",
            "busybox",
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--annotation",
            "a.b/c=1",
            "busybox",
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--label-file",
            "/tmp/a.labels",
            "--label-file",
            "/tmp/b.labels",
            "--annotation",
            "x=1",
            "--annotation",
            "y=2",
            "busybox",
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--label-file",
            "/tmp/y.labels",
            "busybox",
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--annotation",
            "k=v",
            "busybox",
        ]));
    }

    #[test]
    fn run_accepts_volumes_from() {
        assert!(parses(&[
            "delonix",
            "run",
            "--volumes-from",
            "data",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--volumes-from",
            "data:ro",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "run",
            "--volumes-from",
            "a",
            "--volumes-from",
            "b:ro",
            "busybox",
        ]));
    }

    #[test]
    fn run_accepts_publish_all() {
        assert!(parses(&["delonix", "run", "-P", "busybox"]));
        assert!(parses(&["delonix", "run", "--publish-all", "busybox"]));
        assert!(parses(&["delonix", "create", "--publish-all", "busybox"]));
    }

    #[test]
    fn run_accepts_no_healthcheck() {
        assert!(parses(&["delonix", "run", "--no-healthcheck", "busybox"]));
        assert!(parses(&[
            "delonix",
            "create",
            "--no-healthcheck",
            "busybox"
        ]));
    }

    #[test]
    fn run_accepts_stop_signal_and_timeout() {
        assert!(parses(&[
            "delonix",
            "run",
            "--stop-signal",
            "SIGINT",
            "busybox"
        ]));
        assert!(parses(&["delonix", "run", "--stop-signal", "2", "busybox"]));
        assert!(parses(&[
            "delonix",
            "run",
            "--stop-timeout",
            "30",
            "busybox"
        ]));
        assert!(parses(&[
            "delonix",
            "create",
            "--stop-signal",
            "SIGQUIT",
            "busybox"
        ]));
        // `stop -t` is now optional (per-container default honored otherwise).
        assert!(parses(&["delonix", "stop", "web"]));
        assert!(parses(&["delonix", "stop", "-t", "5", "web"]));
    }

    #[test]
    fn trailing_command_after_it_still_reaches_run() {
        // `-it` before the image must not derail the parse into another verb —
        // a regression guard for the `trailing_var_arg` interaction. The live
        // differential proves the image/command survive end to end
        // (`run -it busybox sh -c 'exit 37'` → exit 37).
        let cli =
            super::Cli::try_parse_from(["delonix", "run", "-it", "busybox", "sh", "-c", "exit 37"])
                .expect("must parse");
        assert!(matches!(cli.cmd, super::Cmd::Run(_)), "expected Run");
    }
}

/// What `delonix init -t <TAB>` offers — the template VALUE, as opposed to
/// `completion_filter_tests` above, which is about which FLAGS survive once a
/// template is named.
///
/// Driven through `clap_complete::engine::complete`, the same entry point
/// `CompleteEnv` calls after parsing `COMPLETE`/`_CLAP_COMPLETE_INDEX`, so
/// these cover the wiring (`add = ArgValueCandidates::new(…)`) and not just
/// `complete::templates()` in isolation — the completer existing and all four
/// `-t` declarations reaching it are separate facts, and it was the second one
/// that was missing.
#[cfg(test)]
mod template_value_completion_tests {
    use super::cmd;
    use clap::CommandFactory;
    use std::ffi::OsString;

    /// Candidates for `delonix <path…> -t <TAB>`, via the real engine.
    ///
    /// `arg_index` points at the empty word the shell is completing, which is
    /// `delonix` + the path + `-t` — the same count the live protocol passes in
    /// `_CLAP_COMPLETE_INDEX`.
    fn candidates_for(path: &[&str]) -> Vec<String> {
        let mut args: Vec<OsString> = vec!["delonix".into()];
        args.extend(path.iter().map(OsString::from));
        args.push("-t".into());
        args.push("".into());
        let arg_index = args.len() - 1;
        clap_complete::engine::complete(&mut super::Cli::command(), args, arg_index, None)
            .expect("the engine must answer")
            .into_iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect()
    }

    /// Every `init` that takes `-t`. A list of its own, NOT
    /// `super::TEMPLATE_INIT_PATHS`: that one is the three whose FLAGS get
    /// filtered, and `container init` is deliberately out of it. Completing the
    /// template VALUE applies to all four, so the two facts need two lists —
    /// `the_two_lists_differ_only_by_container_init` below pins the gap so it
    /// stays a decision rather than becoming a typo someone "fixes".
    pub(super) const TEMPLATE_INIT_PATHS_WITH_T: &[&[&str]] = &[
        &["init"],
        &["stack", "init"],
        &["vm", "init"],
        &["container", "init"],
    ];

    /// Every `-t` the CLI has offers every template — one assertion per path,
    /// so a fifth `init` added to the list above is a fifth `init` tested here.
    #[test]
    fn every_template_init_completes_the_catalog() {
        for path in TEMPLATE_INIT_PATHS_WITH_T {
            let offered = candidates_for(path);
            assert!(
                !offered.is_empty(),
                "`delonix {} -t <TAB>` offered nothing",
                path.join(" ")
            );
            for name in cmd::scaffold::template_names() {
                assert!(
                    offered.iter().any(|o| o == name),
                    "`delonix {} -t <TAB>` did not offer {name:?}; offered {offered:?}",
                    path.join(" ")
                );
            }
        }
    }

    /// An alias still PARSES (`-t python` builds the FastAPI project), and is
    /// still not offered: TAB is how the catalog gets read now, and teaching it
    /// the superseded name is how the rename never finishes. `template_names()`
    /// owns that exclusion — this pins that `complete::templates` did not grow
    /// a list of its own on the way.
    #[test]
    fn an_alias_is_not_offered() {
        let offered = candidates_for(&["init"]);
        assert!(
            !offered.iter().any(|o| o == "python"),
            "`python` is an alias of `fastapi`, not a template: {offered:?}"
        );
    }

    /// A prefix narrows, which is the engine's job and not ours:
    /// `complete::templates` returns the whole catalog on every TAB and clap
    /// filters it. Asserted because the alternative — filtering by hand in the
    /// completer — is the tempting shape, and it silently breaks the `-t=go`
    /// form the engine handles for us.
    #[test]
    fn a_typed_prefix_narrows_the_catalog() {
        let args: Vec<OsString> = vec!["delonix".into(), "init".into(), "-t".into(), "ngi".into()];
        let offered: Vec<String> =
            clap_complete::engine::complete(&mut super::Cli::command(), args, 3, None)
                .expect("the engine must answer")
                .into_iter()
                .map(|c| c.get_value().to_string_lossy().into_owned())
                .collect();
        assert_eq!(offered, vec!["nginx".to_string()], "offered {offered:?}");
    }

    /// The two lists diverge by exactly one entry, and `container init` is it.
    ///
    /// Two lists of "inits that take `-t`" is the shape this file's own rules
    /// argue against, so the divergence has to be asserted or it reads as the
    /// drift it would otherwise be: someone adds a fifth `init`, puts it in one
    /// list, and the gap becomes two accidents that look like one decision.
    ///
    /// Pinning the exact difference rather than just "they differ" means
    /// re-adding `container init` to the filter fails HERE, with this comment,
    /// instead of silently reinstating the behaviour that was reverted.
    #[test]
    fn the_two_lists_differ_only_by_container_init() {
        let filtered: Vec<Vec<&str>> = super::TEMPLATE_INIT_PATHS
            .iter()
            .map(|p| p.to_vec())
            .collect();
        let with_t: Vec<Vec<&str>> = TEMPLATE_INIT_PATHS_WITH_T
            .iter()
            .map(|p| p.to_vec())
            .collect();
        let only_in_with_t: Vec<&Vec<&str>> =
            with_t.iter().filter(|p| !filtered.contains(p)).collect();
        assert_eq!(
            only_in_with_t,
            vec![&vec!["container", "init"]],
            "the value list must exceed the flag-filter list by `container init` alone"
        );
        let only_filtered: Vec<&Vec<&str>> =
            filtered.iter().filter(|p| !with_t.contains(p)).collect();
        assert!(
            only_filtered.is_empty(),
            "a flag-filtered `init` that takes no `-t` makes no sense: {only_filtered:?}"
        );
    }

    /// The reverted behaviour, asserted in the direction it was reverted TO:
    /// `container init -t go` keeps offering `--tls-port`, even though `go`
    /// refuses it at run time. Deliberate — #861 narrowed the flag filter back
    /// to the three paths #857 shipped — and the run-time refusal still stands.
    #[test]
    fn container_init_keeps_offering_the_flags_the_template_refuses() {
        let tree = super::hide_flags_the_template_refuses(super::Cli::command(), "go");
        let init = tree
            .get_subcommands()
            .find(|s| s.get_name() == "container")
            .and_then(|c| c.get_subcommands().find(|s| s.get_name() == "init"))
            .expect("container init");
        for arg in ["tls_port", "hostname"] {
            assert!(
                !init
                    .get_arguments()
                    .find(|a| a.get_id() == arg)
                    .expect(arg)
                    .is_hide_set(),
                "{arg} must stay offered under `container init` — it is outside the filter"
            );
        }
    }
}

/// Applies `f` to the subcommand at `path`, however deep it sits.
fn mut_at(
    cmd: clap::Command,
    path: &[&str],
    f: &dyn Fn(clap::Command) -> clap::Command,
) -> clap::Command {
    match path {
        [] => f(cmd),
        [head, tail @ ..] => cmd.mut_subcommand(head, |s| mut_at(s, tail, f)),
    }
}

/// A mistyped flag that the trailing operand of `run`/`create`/`exec` swallowed
/// (`run --no-such-flag IMG`), as the usage error it is.
///
/// Those operands carry `allow_hyphen_values` (the container's own command may
/// look like a flag), so clap accepts the token and only the handler refused it,
/// through `Error::Invalid`: exit 1, the class of a failed piece of work, where
/// an unknown flag on any other command exits 2 (`exitcode.rs`: 2 is invalid
/// usage). Same exit, same `error:`/`Usage:` report, from the same place clap
/// reports its own — and before any work, so no pull is attempted either.
fn flag_taken_as_operand(
    command: &mut clap::Command,
    matches: &clap::ArgMatches,
) -> Option<clap::Error> {
    use cmd::container::{leading_dash_message, Operand};
    let mut path: Vec<&str> = Vec::new();
    let mut leaf = matches;
    while let Some((name, sub)) = leaf.subcommand() {
        path.push(name);
        leaf = sub;
    }
    let first = |id: &str| {
        leaf.try_get_many::<String>(id)
            .ok()
            .flatten()
            .and_then(|mut v| v.next().cloned())
    };
    let message = match (first("image_command"), first("id_command")) {
        (Some(t), _) => leading_dash_message(Operand::Image, &t),
        (None, Some(t)) => leading_dash_message(Operand::Container, &t),
        (None, None) => None,
    }?;
    let mut cmd = command;
    for name in path {
        cmd = cmd.find_subcommand_mut(name)?;
    }
    Some(clap::Error::raw(clap::error::ErrorKind::UnknownArgument, message).format(cmd))
}

fn run() -> Result<()> {
    // Language BEFORE the clap parse: the help is generated DURING the parse,
    // so the decision has to come from a peek at the argv/environment (`--l18n`
    // takes precedence over `$DELONIX_L18N`; with neither, English — the public
    // repo's default).
    if let Some(l) = cmd::po::peek_lang() {
        cmd::output::set_lang(&l);
    }
    let mut command = build_command();
    let argv: Vec<String> = std::env::args().collect();
    // Docker-style grouped help. clap cannot group subcommands into sections, so
    // we render them ourselves (see `cmd::help`). The top level
    // (`delonix`/`help`/`--help`/`-h`) is intercepted before the parse; a GROUP's
    // help (`delonix <group> --help`, `delonix help <group>`) is intercepted on
    // clap's own `DisplayHelp` so we regroup clap's exact rendering. A LEAF's
    // `--help` and every other path fall through to clap unchanged.
    if cmd::help::wants_top_help(&argv) {
        print!("{}", cmd::help::render(command));
        return Ok(());
    }
    let matches = match command.try_get_matches_from_mut(argv.iter().map(String::as_str)) {
        Ok(m) => m,
        Err(e) => {
            if e.kind() == clap::error::ErrorKind::DisplayHelp {
                if let Some(path) = cmd::help::group_help_path(&argv, &command) {
                    print!(
                        "{}",
                        cmd::help::render_group(&e.render().to_string(), &path, &command)
                    );
                    return Ok(());
                }
            }
            e.exit();
        }
    };
    if let Some(e) = flag_taken_as_operand(&mut command, &matches) {
        e.exit();
    }
    let cli = match <Cli as clap::FromArgMatches>::from_arg_matches(&matches) {
        Ok(v) => v,
        Err(e) => e.exit(),
    };
    let _ = cli.l18n; // already consumed by the peek (kept in the schema for the help)
                      // A remote VM backend has to be in the registry BEFORE the engine is
                      // asked for one: `create_with` resolves the backend itself and never
                      // receives a target. Free when unconfigured, and it does no I/O even
                      // when it is — the node is contacted on first use (ADR-0008).
                      // The node's providers file (ADR-0054): its default provider reaches the
                      // engine before anything asks the engine to pick one, and the Proxmox
                      // target in it is what the two registrations below read.
    cmd::providers_config::install_default();
    cmd::vmbackends::register_configured();
    // Same target, a second port: `kind: NetworkZone` never names a
    // provider itself, so this is the only place a Proxmox target becomes
    // reachable from it (ADR-0049 addendum).
    cmd::network_zone_providers::register_configured();
    // Same reasoning, one layer over: a remote GatewayProvider (OPNsense) has to be
    // registered before anything selects it by name (ADR-0051).
    cmd::gatewayproviders::register_configured();
    // The storage pool drivers of this build (ADR-0067). No I/O: a driver's
    // probe runs when a pool is used or listed.
    cmd::storage_pool::register_drivers();
    // The VM engine attaches a Cloud Hypervisor guest through this port instead of
    // reaching into the SDN itself (ADR-0040 P3).
    delonix_vm::set_network(Box::new(delonix_sdn::vm_network::HostVmNetwork {
        state_root: cmd::util::state_root(),
    }));
    // Same port shape for the cgroup leaf a Cloud Hypervisor VMM starts in: the
    // provider may not reach the cgroup adapter, so the composition root hands
    // it over. Without it, every Cloud Hypervisor VM would be refused (DX-6515).
    delonix_vm::set_process_leaves(Box::new(delonix_linux::HostProcessLeaves));
    delonix_compute::vm_registry::set_port_relay(Box::new(cmd::vm_publish::PortRelay));
    match cli.cmd {
        Cmd::Container { action } => cmd::container::run(action),
        // Docker/Podman root verbs — forward into the SAME group handler with
        // the SAME parsed args struct (no second dispatch path).
        Cmd::Run(a) => cmd::container::run(cmd::container::ContainerCmd::Run(a)),
        Cmd::Create(a) => cmd::container::run(cmd::container::ContainerCmd::Create(a)),
        Cmd::Ps(a) => cmd::container::run(cmd::container::ContainerCmd::Ps(a)),
        Cmd::Start(a) => cmd::container::run(cmd::container::ContainerCmd::Start(a)),
        Cmd::Stop(a) => cmd::container::run(cmd::container::ContainerCmd::Stop(a)),
        Cmd::Restart(a) => cmd::container::run(cmd::container::ContainerCmd::Restart(a)),
        Cmd::Rm(a) => cmd::container::run(cmd::container::ContainerCmd::Rm(a)),
        Cmd::Exec(a) => cmd::container::run(cmd::container::ContainerCmd::Exec(a)),
        Cmd::Logs(a) => cmd::container::run(cmd::container::ContainerCmd::Logs(a)),
        Cmd::Kill(a) => cmd::container::run(cmd::container::ContainerCmd::Kill(a)),
        Cmd::Attach(a) => cmd::container::run(cmd::container::ContainerCmd::Attach(a)),
        Cmd::Stats(a) => cmd::container::run(cmd::container::ContainerCmd::Stats(a)),
        Cmd::Pull(a) => cmd::image::run(cmd::image::ImageCmd::Pull(a)),
        Cmd::Images(a) => cmd::image::run(cmd::image::ImageCmd::Ls(a)),
        Cmd::Rmi(a) => cmd::image::run(cmd::image::ImageCmd::Remove(a)),
        Cmd::Tag(a) => cmd::image::run(cmd::image::ImageCmd::Tag(a)),
        Cmd::Save(a) => cmd::image::run(cmd::image::ImageCmd::Save(a)),
        Cmd::Load(a) => cmd::image::run(cmd::image::ImageCmd::Load(a)),
        Cmd::Push(a) => cmd::image::run(cmd::image::ImageCmd::Push(a)),
        // The remaining root aliases — same group handler, no second path.
        Cmd::Cp { src, dst } => cmd::container::run(cmd::container::ContainerCmd::Cp { src, dst }),
        Cmd::Port { id } => cmd::container::run(cmd::container::ContainerCmd::Port { id }),
        Cmd::Pause { ids } => cmd::container::run(cmd::container::ContainerCmd::Pause { ids }),
        Cmd::Unpause { ids } => cmd::container::run(cmd::container::ContainerCmd::Unpause { ids }),
        Cmd::Commit { id, tag } => {
            cmd::container::run(cmd::container::ContainerCmd::Commit { id, tag })
        }
        Cmd::Top { id } => cmd::container::run(cmd::container::ContainerCmd::Top { id }),
        Cmd::Rename { id, new_name } => {
            cmd::container::run(cmd::container::ContainerCmd::Rename { id, new_name })
        }
        Cmd::History { image } => cmd::image::run(cmd::image::ImageCmd::History { image }),
        Cmd::Untag { name } => cmd::image::run(cmd::image::ImageCmd::Untag { name }),
        Cmd::Export { id, output } => {
            cmd::container::run(cmd::container::ContainerCmd::Export { id, output })
        }
        Cmd::Import { input, reference } => {
            cmd::image::run(cmd::image::ImageCmd::Import { input, reference })
        }
        Cmd::Search { term, limit } => {
            cmd::image::run(cmd::image::ImageCmd::Search { term, limit })
        }
        Cmd::Login {
            registry,
            username,
            password_stdin,
        } => cmd::image::run(cmd::image::ImageCmd::Login {
            registry,
            username,
            password_stdin,
        }),
        Cmd::Logout { registry } => cmd::image::run(cmd::image::ImageCmd::Logout { registry }),
        Cmd::Info => cmd::system::run(cmd::system::SystemCmd::Info),
        Cmd::Events {
            follow,
            tail,
            output,
        } => cmd::system::run(cmd::system::SystemCmd::Events {
            follow,
            tail,
            output,
        }),
        Cmd::Pod { action } => cmd::pod::run(action),
        Cmd::Image { action } => cmd::image::run(action),
        Cmd::OciRuntime(args) => cmd::oci_runtime::run(args),
        Cmd::Build(args) => cmd::build::run(args),
        Cmd::Vm { action } => cmd::vm::run(action),
        Cmd::Systemcontainer { action } => cmd::system_container::run(action),
        Cmd::Workload { action } => cmd::workload::run(action),
        Cmd::Volume { action } => cmd::volume::run(action),
        Cmd::Bucket { action } => cmd::objectstorage::run(action),
        Cmd::Network { action } => cmd::network::run(action),
        Cmd::Secret { action } => cmd::secret::run(action),
        Cmd::Policy { action } => cmd::policy::run(action),
        Cmd::Plugin { action } => cmd::plugin::run(action),
        Cmd::Explain {
            path,
            api_version,
            json,
        } => cmd::schema::explain(&path, api_version.as_deref(), json),
        Cmd::ApiResources { output } => cmd::resource::api_resources(output),
        Cmd::Apply {
            file,
            name,
            dry_run,
            replace,
            reboot,
            prune,
            plan_digest,
            plan,
        } => cmd::stack::run(cmd::stack::StackCmd::Apply {
            name,
            file,
            dry_run,
            replace,
            reboot,
            prune,
            plan_digest,
            plan,
        }),
        Cmd::Plan {
            file,
            name,
            output,
            detailed_exitcode,
            prune,
            fields,
        } => cmd::stack::run(cmd::stack::StackCmd::Plan {
            file,
            name,
            output,
            detailed_exitcode,
            prune,
            fields,
        }),
        // `wait` is the one root verb the Docker/Podman table forces to share a
        // name with a verb this engine already had (the MANIFEST wait). Resolved
        // by GRAMMAR, never by guessing: positional container operands ⇒ the
        // `docker wait` form (same handler as `container wait`); no operands ⇒
        // the manifest form. Mixing them is refused, so no flag is ever read in
        // a sense the caller did not intend. See `docs/cli-stability.md`.
        Cmd::Wait { ids, file, timeout } => {
            if ids.is_empty() {
                cmd::stack::run(cmd::stack::StackCmd::Wait {
                    file,
                    timeout: timeout.unwrap_or(300),
                })
            } else if file.is_some() || timeout.is_some() {
                Err(delonix_model::Error::Invalid(cmd::po::t(
                    "`delonix wait <container>…` is the container form (docker wait); `-f`/`--timeout` belong to the manifest form `delonix wait -f <file>`. Use one or the other, not both.",
                ).to_string()))
            } else {
                cmd::container::run(cmd::container::ContainerCmd::Wait(
                    cmd::container::WaitArgs { ids },
                ))
            }
        }
        Cmd::Manifest { action } => cmd::manifestcmd::run(action),
        Cmd::Get {
            kind,
            names,
            output,
            namespace,
        } => cmd::verbs::get(&kind, &names, output, namespace),
        Cmd::Describe { kind, names } => cmd::verbs::describe(&kind, &names),
        Cmd::Delete { kind, names, force } => cmd::verbs::delete(&kind, &names, force),
        Cmd::Diff {
            kind,
            name,
            file,
            detailed_exitcode,
        } => cmd::diff::cmd_diff(&kind, &name, file, detailed_exitcode),
        Cmd::Drift {
            file,
            stack,
            output,
            detailed_exitcode,
            correct,
        } => cmd::drift::cmd_drift(file, stack, output, detailed_exitcode, correct),
        Cmd::Migrate { action } => cmd::migrate::run(action),
        Cmd::Config { action } => cmd::config::run(action),
        Cmd::Stack { action } => cmd::stack::run(action),
        Cmd::Compose { action } => cmd::compose::run(action),
        // clap prints "<name> <long_version>"; reproduced here so `delonix version` and
        // `delonix --version` are byte-for-byte identical.
        Cmd::Init {
            dir,
            name,
            template,
            template_version,
            force,
            up,
            edge,
        } => cmd::init::run(dir, name, template, template_version, force, up, edge),
        Cmd::Version => {
            // CARGO_BIN_NAME, not CARGO_PKG_NAME: the package is `delonix-bin`
            // and the binary clap names is `delonix`. Caught by diffing the two outputs —
            // "byte-for-byte" is the requirement precisely because this misses by one word.
            println!("{} {}", env!("CARGO_BIN_NAME"), long_version_text());
            Ok(())
        }
        Cmd::System { action } => cmd::system::run(action),
        Cmd::Builder { action } => cmd::builder::run(action),
        Cmd::Backup { action } => cmd::rbackup::cmd_backup(action),
        Cmd::Gitops { action } => cmd::gitops::run(action),
        Cmd::Pipeline { action } => cmd::pipeline::run(action),
        Cmd::Appliance { args, action } => cmd::appliance::run(args, action),
        Cmd::Telemetry { action } => cmd::telemetry::run(action),
        Cmd::App { action } => cmd::appdeploy::run(action),
        Cmd::Cluster {
            name,
            kubectl,
            action,
        } => match (name, action) {
            (Some(name), _) => cmd::cluster::run_named(&name, &kubectl),
            (None, Some(action)) => cmd::cluster::run(action),
            (None, None) => Err(cmd::cluster::refuse_positional(&kubectl)),
        },
        Cmd::Net { action } => cmd::net::run(action),
        Cmd::Compatibility { action } => cmd::compatibility::run(action),
        Cmd::Provider { action } => cmd::provider::run(action),
        Cmd::Serve { action } => cmd::serve::run(action),
        Cmd::NodeCa { action } => cmd::node_enroll::run_node_ca(action),
        Cmd::NodeEnroll(args) => cmd::node_enroll::run_node_enroll(args),
        Cmd::NodeApi { action } => cmd::node_api::run(action),
        Cmd::Mcp { action } => cmd::mcp::run(action),
        Cmd::Hosts { action } => cmd::hosts::run(action),
        Cmd::ProbePorts {
            ip,
            ports,
            timeout_ms,
        } => cmd::vm::run_probe_ports(&ip, &ports, timeout_ms),
        Cmd::ProbeGet { url, timeout_ms } => cmd::telemetry::run_probe_get(&url, timeout_ms),
        Cmd::IngressProxy { config } => cmd::ingress_proxy::run(&config),
        Cmd::VmPortForward { config } => cmd::vm_publish::run_port_forward(&config),
        Cmd::Swarm { .. } => docker_api_shim("swarm"),
        Cmd::Node { .. } => docker_api_shim("node"),
        Cmd::Service { .. } => docker_api_shim("service"),
        Cmd::Machine { .. } => docker_api_shim("machine"),
        Cmd::Context { .. } => docker_api_shim("context"),
        Cmd::Buildx { .. } => buildkit_shim("buildx"),
        Cmd::Bake { .. } => buildkit_shim("bake"),
        Cmd::Checkpoint { .. } => criu_shim("checkpoint"),
        Cmd::Dashboard { scope, once, json } => {
            cmd::dash::run(scope.unwrap_or(cmd::dash::DashScope::Global), once, json)
        }
        Cmd::Completion { action } => match action {
            CompletionCmd::Shell { shell } => cmd_completion(shell),
            CompletionCmd::Editor { editor, dir } => cmd_syntax(editor, dir.as_deref()),
        },
        Cmd::Man(args) => cmd::man::run(args),
    }
}

/// `delonix completion <shell>` — prints the autocompletion **registration
/// script**. Uses clap's dynamic engine: the script calls
/// `COMPLETE=<shell> delonix -- …` to get command/subcommand/flag suggestions
/// in real time, from the SAME `Cli` definition used for parsing — it never
/// goes out of date by hand.
/// The Docker/Podman compatibility-shim verbs (`swarm`/`node`/`service`/
/// `machine`/`context`): features of a daemon, an orchestrator or a VM
/// manager this engine does not run. Refuse with the actionable path — the real
/// `docker` CLI can drive delonix through `serve docker-api` — instead of the
/// bare `unrecognized subcommand` a ported script would otherwise hit.
fn docker_api_shim(verb: &str) -> Result<()> {
    Err(delonix_model::Error::Invalid(format!(
        "`{verb}` is a Docker/Podman cluster/daemon/VM feature this engine does not implement — \
         it is daemonless and rootless, with no Swarm, no machine manager and no remote context \
         (ADR-0010). The Docker API shim does NOT serve `{verb}` either. For the CONTAINER and \
         IMAGE surface, `delonix serve docker-api` + DOCKER_HOST lets the real `docker` CLI drive \
         the engine. See docs/cli-stability.md."
    )))
}

fn buildkit_shim(verb: &str) -> Result<()> {
    Err(delonix_model::Error::Invalid(format!(
        "`{verb}` is a Docker BuildKit front-end this engine does not implement — it builds with \
         its own engine. Use `delonix build` for a Dockerfile/Delonixfile (a compose file's \
         `build:` sections are built by `delonix compose up`). See docs/cli-stability.md."
    )))
}

fn criu_shim(verb: &str) -> Result<()> {
    Err(delonix_model::Error::Invalid(format!(
        "`{verb}` needs CRIU (checkpoint/restore of a running container), which this engine does \
         not integrate yet. The per-container form `container {verb}` reports the same. See \
         docs/cli-stability.md."
    )))
}

fn cmd_completion(shell: CompShell) -> Result<()> {
    use clap_complete::env::{Bash, Elvish, EnvCompleter, Fish, Powershell, Zsh};
    use std::io::Write;
    let completer: &dyn EnvCompleter = match shell {
        CompShell::Bash => &Bash,
        CompShell::Zsh => &Zsh,
        CompShell::Fish => &Fish,
        CompShell::Elvish => &Elvish,
        CompShell::Powershell => &Powershell,
    };
    let mut buf = Vec::new();
    completer.write_registration("COMPLETE", "delonix", "delonix", "delonix", &mut buf)?;
    let _ = std::io::stdout().write_all(&buf);
    Ok(())
}

/// `delonix syntax <editor>` — the VMfile grammar, from the binary that owns
/// the format.
///
/// Carried inside the binary (`include_str!`) for the same two reasons the
/// completions are generated rather than shipped as files: the documented
/// install is `curl … | bash`, which has no repository to copy from, and a
/// grammar kept anywhere else drifts from the parser it is supposed to
/// describe. The files under `editors/` are the source of both.
///
/// With `--dir` it writes every file that editor needs (vim also needs the
/// `ftdetect` half, or the syntax is never applied to anything); without it,
/// it prints the one file that IS the highlighting, so
/// `delonix syntax vim > ~/.vim/syntax/vmfile.vim` does what it reads like.
fn cmd_syntax(editor: SyntaxEditor, dir: Option<&std::path::Path>) -> Result<()> {
    const VIM_SYNTAX: &str = include_str!("../../../editors/vim/syntax/vmfile.vim");
    const VIM_FTDETECT: &str = include_str!("../../../editors/vim/ftdetect/vmfile.vim");
    const VSCODE_GRAMMAR: &str =
        include_str!("../../../editors/vscode/syntaxes/vmfile.tmLanguage.json");
    const VSCODE_PACKAGE: &str = include_str!("../../../editors/vscode/package.json");
    const VSCODE_LANGCFG: &str =
        include_str!("../../../editors/vscode/language-configuration.json");

    let files: &[(&str, &str)] = match editor {
        SyntaxEditor::Vim => &[
            ("syntax/vmfile.vim", VIM_SYNTAX),
            ("ftdetect/vmfile.vim", VIM_FTDETECT),
        ],
        SyntaxEditor::Vscode => &[
            ("syntaxes/vmfile.tmLanguage.json", VSCODE_GRAMMAR),
            ("package.json", VSCODE_PACKAGE),
            ("language-configuration.json", VSCODE_LANGCFG),
        ],
    };
    let Some(dir) = dir else {
        print!("{}", files[0].1);
        return Ok(());
    };
    for (rel, body) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, body)?;
        // stdout stays clean for a caller that redirects it; the list of what
        // was written is progress, not output.
        eprintln!("{}", path.display());
    }
    Ok(())
}

/// `path` with the `sbin` directories it lacks at the end, so nothing it already
/// finds changes. `None` when it has them all.
fn path_with_sbin(path: &str) -> Option<String> {
    let has = |d: &&str| path.split(':').any(|p| p.trim_end_matches('/') == *d);
    let sbin = ["/usr/local/sbin", "/usr/sbin", "/sbin"].into_iter();
    let missing: Vec<&str> = sbin.filter(|d| !has(d)).collect();
    (!missing.is_empty()).then(|| {
        let old = std::iter::once(path).filter(|p| !p.is_empty());
        old.chain(missing).collect::<Vec<_>>().join(":")
    })
}

#[cfg(test)]
mod path_tests {
    #[test]
    fn the_sbin_directories_go_last_and_only_when_missing() {
        let debian = "/usr/local/bin:/usr/bin:/bin";
        assert_eq!(
            super::path_with_sbin(debian).unwrap(),
            format!("{debian}:/usr/local/sbin:/usr/sbin:/sbin")
        );
        assert_eq!(
            super::path_with_sbin("/usr/sbin/:/bin").unwrap(),
            "/usr/sbin/:/bin:/usr/local/sbin:/sbin"
        );
        assert_eq!(
            super::path_with_sbin("/usr/local/sbin:/usr/sbin:/sbin"),
            None
        );
    }
}

fn main() {
    // `delonix image ls | head` used to end in a Rust PANIC — "failed printing to
    // stdout: Broken pipe (os error 32)" plus a backtrace note — because Rust's
    // runtime sets SIGPIPE to ignore, so a write to a closed pipe returns EPIPE
    // and `println!` unwraps it. Piping into `head`/`grep -q`/`less` is completely
    // ordinary CLI use, and every one of those turned into a crash trace in the
    // logs of whatever was calling us. Restoring the default disposition makes the
    // kernel end the process quietly on SIGPIPE, exactly like every other UNIX
    // tool in a pipeline.
    //
    // But SIG_DFL kills on EVERY EPIPE, and a socket gives one too: a registry
    // that closes the connection in the middle of a `vm push` upload made the
    // next `writev` on the socket raise SIGPIPE, and the push died with 141
    // and not one word — no retry, no error line (seen 2026-09-28 against
    // ghcr.io; reproduced with a local registry that closes mid-PUT). So
    // the handler below keeps the quiet death for what it was meant for — a
    // closed stdout/stderr — and lets any other EPIPE come back as an error
    // the caller reports.
    //
    // SAFETY: `sigaction(2)` has no preconditions; done first, before any
    // thread exists, so no other thread can be mid-write.
    unsafe {
        install_sigpipe_handler();
    }
    // Debian leaves `sbin` out of a normal user's PATH, and `nft`, `ip` and `tc` are
    // there (#1833). Done once, before any thread exists; children inherit it.
    if let Some(path) = path_with_sbin(&std::env::var("PATH").unwrap_or_default()) {
        std::env::set_var("PATH", path);
    }
    // An image's owners become a layer every rootless container of it stacks
    // (ADR-0125); building one needs this binary's mapped user namespace, and
    // the layer's key needs the id map that namespace gets. A process without
    // them (the CRI, the node API), or a single-id map, keeps the init's pass.
    delonix_oci::owners_layer::set_builder(
        cmd::mapped::owners_layer_op,
        delonix_linux::userns_map_identity,
    );
    // The PIN: owns the userns/netns/mountns and does nothing else, for the whole
    // life of the infra. The CONTROL runs inside it and is restartable — that
    // split is what stops a control-plane restart from destroying every wire on
    // the node (see `infra::pin_main`). Intercepted before the telemetry is set
    // up: the pin creates its user namespace itself, and `unshare(CLONE_NEWUSER)`
    // refuses a process that already has a second thread (an OTLP exporter).
    let raw: Vec<String> = std::env::args().collect();
    if raw.len() == 3 && raw[1] == "netns" && raw[2] == "pin" {
        delonix_sdn::infra::pin_main(); // never returns
    }
    delonix_telemetry::telemetry::init();
    // Hidden re-exec of the netns holder (`delonix netns holder`, invoked by
    // `delonix-sdn::infra::start_holder` itself via `unshare` — never by the
    // user). It has to be intercepted BEFORE clap parses (it's not a public
    // subcommand) — without this, `--net <custom-network>` always fails with
    // "timeout waiting for the netns holder" (the re-exec falls into the normal
    // parser and is rejected as an unknown subcommand).
    if raw.len() == 3 && raw[1] == "netns" && raw[2] == "control" {
        delonix_sdn::infra::control_main(); // never returns
    }
    // A parked warm-plane runner (`delonix __poolrunner <fd> [hint]`, ADR-0095).
    // Intercepted HERE, before `telemetry::init()`, for the same reason `netns
    // pin` is: it must stay single-threaded, because the start it serves reaches
    // the supervisor's `fork`, whose safety argument is "single-threaded caller"
    // — exactly the invariant the cold `__apirun` re-exec exists to hold. The fd
    // is the control socket the pool duped onto `RUNNER_FD`; the optional hint is
    // the image to pre-resolve before announcing READY. Never a public subcommand.
    if (raw.len() == 3 || raw.len() == 4) && raw[1] == "__poolrunner" {
        let fd: std::os::unix::io::RawFd = raw[2].parse().unwrap_or(delonix_warm::RUNNER_FD);
        let hint = raw.get(3).map(String::as_str).unwrap_or("");
        cmd::warmpool::poolrunner(fd, hint); // never returns
    }
    // Hidden re-exec of the 2nd step of `--net <network>` (see
    // `container::reexec_into_netns`): we already run INSIDE the holder's
    // userns+netns; the container spec comes in a file. Intercepted BEFORE clap
    // — it's not a public subcommand.
    if raw.len() == 4 && raw[1] == "netns" && raw[2] == "run" {
        if let Err(e) = cmd::container::run_from_spec(std::path::Path::new(&raw[3])) {
            eprintln!("delonix: {}", cmd::po::t_dyn(&e.to_string()));
            // Same classification as the normal path below. It matters most for
            // `netns run` — the 2nd pass of `--net <custom-network>`, which IS
            // the process that resolves the image and creates the container, so
            // its failure class is the one a caller would want to read.
            std::process::exit(cmd::exitcode::for_error(&e));
        }
        std::process::exit(0);
    }
    // Hidden MAPPED re-execs (`__rmtree`, `__volsnap`): we already run as root
    // in a user namespace with the subuids mapped (the parent used `newuidmap` —
    // see `delonix_linux::{remove_tree_mapped, reexec_mapped}`), so we are the
    // effective owners of the files the container wrote.
    //
    // **These halves were missing in this binary** and only existed in
    // another program's CLI: the library re-executed
    // `delonix __rmtree` and the public `delonix` replied "unrecognized
    // subcommand" (rc=2) — with `remove_tree_mapped` not even looking at the
    // exit status, the tree stayed undeleted in SILENCE. The public engine has
    // to stand on its own. Intercepted before clap, like the `netns` above.
    if raw.len() == 3 && raw[1] == "__rmtree" {
        if let Err(e) = cmd::mapped::rmtree(std::path::Path::new(&raw[2])) {
            eprintln!("delonix: {}", cmd::po::t_dyn(&e.to_string()));
            // Same classification as the normal path below. It matters most for
            // `netns run` — the 2nd pass of `--net <custom-network>`, which IS
            // the process that resolves the image and creates the container, so
            // its failure class is the one a caller would want to read.
            std::process::exit(cmd::exitcode::for_error(&e));
        }
        std::process::exit(0);
    }
    if raw.len() == 5 && raw[1] == "__volsnap" {
        if let Err(e) = cmd::mapped::volsnap(
            &raw[2],
            std::path::Path::new(&raw[3]),
            std::path::Path::new(&raw[4]),
        ) {
            eprintln!("delonix: {}", cmd::po::t_dyn(&e.to_string()));
            // Same classification as the normal path below. It matters most for
            // `netns run` — the 2nd pass of `--net <custom-network>`, which IS
            // the process that resolves the image and creates the container, so
            // its failure class is the one a caller would want to read.
            std::process::exit(cmd::exitcode::for_error(&e));
        }
        std::process::exit(0);
    }
    if raw.len() == 3 && raw[1] == "__ovlmigrate" {
        if let Err(e) = cmd::mapped::ovlmigrate(std::path::Path::new(&raw[2])) {
            eprintln!("delonix: {}", cmd::po::t_dyn(&e.to_string()));
            std::process::exit(cmd::exitcode::for_error(&e));
        }
        std::process::exit(0);
    }
    if raw.len() == 3 && raw[1] == "__ovlhold" {
        if let Err(e) = cmd::mapped::ovlhold(std::path::Path::new(&raw[2])) {
            eprintln!("delonix: {}", cmd::po::t_dyn(&e.to_string()));
            std::process::exit(cmd::exitcode::for_error(&e));
        }
        std::process::exit(0);
    }
    if raw.len() == 4 && (raw[1] == "__cptree" || raw[1] == "__chownidx") {
        let (a, b) = (std::path::Path::new(&raw[2]), std::path::Path::new(&raw[3]));
        let done = if raw[1] == "__cptree" {
            cmd::mapped::cptree(a, b)
        } else {
            cmd::mapped::chownidx(a, b)
        };
        if let Err(e) = done {
            eprintln!("delonix: {}", cmd::po::t_dyn(&e.to_string()));
            std::process::exit(cmd::exitcode::for_error(&e));
        }
        std::process::exit(0);
    }
    // The retry of a build `COPY` inside the mapped user namespace. Silent:
    // the caller already holds the error of the first attempt and reports it.
    if raw.len() == 10 && raw[1] == "__copyin" {
        let context = std::path::Path::new(&raw[2]);
        let ignore =
            (raw[7] == "1").then(|| delonix_oci::dockerignore::DockerIgnore::load(context));
        // `--chmod`/`--chown`, as serialized by `copy_into_rootfs`: an octal
        // mode and the verbatim owner spec, each empty when the instruction
        // did not carry the flag. The mode is re-parsed from base 8 — the
        // same base it was written in — so a round trip cannot change it.
        let chmod = u32::from_str_radix(&raw[8], 8).ok();
        let chown = (!raw[9].is_empty()).then_some(raw[9].as_str());
        let done = cmd::build::copy_into_rootfs_here(
            context,
            &raw[3],
            &raw[4],
            &raw[5],
            &raw[6],
            ignore.as_ref(),
            cmd::build::CopyAttrs { chmod, chown },
        );
        std::process::exit(i32::from(done.is_err()));
    }
    if raw.len() == 4 && raw[1] == "__duusage" {
        if let Err(e) =
            cmd::mapped::duusage(std::path::Path::new(&raw[2]), std::path::Path::new(&raw[3]))
        {
            eprintln!("delonix: {}", cmd::po::t_dyn(&e.to_string()));
            // Same classification as the normal path below. It matters most for
            // `netns run` — the 2nd pass of `--net <custom-network>`, which IS
            // the process that resolves the image and creates the container, so
            // its failure class is the one a caller would want to read.
            std::process::exit(cmd::exitcode::for_error(&e));
        }
        std::process::exit(0);
    }
    // The rootless build's tree operations, over overlays the child mounts
    // first (ADR-0122). Its error goes to a file the parent reads.
    if raw.len() >= 5 && raw[1] == "__ovlrun" {
        std::process::exit(cmd::mapped::ovlrun(&raw[2..]));
    }
    // `serve docker-api` starting a container: the API server is a MULTI-THREADED
    // tokio runtime, and `spawn()` reaches `clone()`, whose safety argument is
    // "single-threaded". `clone()` does NOT run the `pthread_atfork` handlers
    // (unlike `fork()`), so the child inherits the glibc malloc arena lock exactly
    // as it stood at clone time — if another worker thread held it (parsing the
    // next request's JSON, say), the child's first allocation in `container_init`
    // deadlocks forever. Re-exec ourselves so the `clone()` happens in a fresh,
    // single-threaded process, which is what the CRI already does for the same
    // reason. Intercepted before clap, like the four above.
    if raw.len() == 3 && raw[1] == "__apirun" {
        cmd::dockerapi::run_from_spec_file(std::path::Path::new(&raw[2]));
    }
    // The warm-plane measurement bench (`delonix __poolbench <image> <runs>
    // <size>`, ADR-0095): a persistent process that starts identical containers
    // cold (a fresh `__apirun` per run) and warm (a pooled `__poolrunner`), and
    // emits the per-run wall to `DELONIX_PROFILE_SPAWN` so the pre_spawn drop can
    // be read against `reports/spawn-profile-2026-11-18/`. Not a public subcommand;
    // it orchestrates children but never forks a container itself.
    if (raw.len() == 5 || raw.len() == 6) && raw[1] == "__poolbench" {
        let runs = raw[3].parse().unwrap_or(20);
        let size = raw[4].parse().unwrap_or(4);
        // Optional 5th token: the network the benched containers run on. Absent
        // ⇒ `host` (the original behaviour); a name ⇒ the ISOLATED path.
        let net = raw.get(5).map(String::as_str).unwrap_or("host");
        cmd::warmpool::poolbench(&raw[2], runs, size, net); // never returns
    }
    // Hidden verb for `pod port-forward` (see `cmd::pod::port_forward`): run
    // INSIDE the pod's netns via `join_argv`, with the accepted host-side
    // socket wired as our stdin+stdout. Not a public subcommand, same idiom as
    // `netns run`/`__rmtree` above.
    if raw.len() == 3 && raw[1] == "__netnsconnect" {
        if let Err(e) = cmd::pod::netnsconnect(&raw[2]) {
            eprintln!("delonix: {}", cmd::po::t_dyn(&e.to_string()));
            std::process::exit(cmd::exitcode::for_error(&e));
        }
        std::process::exit(0);
    }

    // Dynamic autocompletion: if the shell asked for suggestions (env
    // COMPLETE), handle that and exit; otherwise, follow the normal flow.
    clap_complete::CompleteEnv::with_factory(completion_tree).complete();

    if let Err(e) = run() {
        // Gap closed: the 4 hidden re-exec paths above already ran their errors
        // through `po::t_dyn` (exact-text lookup against `pt.po` — see its doc
        // comment: engine crates can't depend on this catalog, so translation
        // happens here, at output), but THIS is the error path virtually every
        // normal user-facing command failure actually takes — it was printing
        // the raw (often untranslated, sometimes PT/EN-mixed historically)
        // engine-crate message verbatim even under `--l18n=pt`. A message
        // without a matching `pt.po` entry still degrades to the original text
        // (same graceful fallback `t_dyn` already guarantees everywhere else).
        cmd::output::engine_error(&e);
        // The class of the failure, not just "it failed" (see `cmd::exitcode`):
        // «no such resource» (4) and «exists but is not running» (3) used to be
        // the same 1 as a syscall dying halfway through, so the only way to tell
        // them apart was to grep the message — which is TRANSLATED, so the grep
        // stops working under `--l18n=pt`. Mapped in ONE place, from the error
        // TYPE: a second decision site is how two answers to the same question
        // start disagreeing.
        std::process::exit(cmd::exitcode::for_error(&e));
    }
}

/// SIGPIPE: die like SIG_DFL when stdout or stderr is the broken pipe, and
/// return otherwise, so the write that raised it fails with EPIPE.
///
/// The signal does not say which descriptor raised it, so the handler asks
/// fds 1 and 2 directly: a pipe whose reader is gone polls `POLLERR`, a
/// socket whose peer went away `POLLHUP`. Anything else — the upload socket
/// of a push — is left to the `EPIPE` the interrupted `write` returns.
///
/// Only async-signal-safe calls inside (`poll`, `signal`, `raise`). A caught
/// signal is reset to SIG_DFL across `execve`, so the programs this one
/// starts see exactly the disposition they saw before.
unsafe fn install_sigpipe_handler() {
    extern "C" fn on_sigpipe(_: libc::c_int) {
        let mut fds = [
            libc::pollfd {
                fd: 1,
                events: 0,
                revents: 0,
            },
            libc::pollfd {
                fd: 2,
                events: 0,
                revents: 0,
            },
        ];
        // SAFETY: `fds` is a live array of 2 `pollfd`; timeout 0 never blocks.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, 0) };
        let broken = n > 0
            && fds
                .iter()
                .any(|f| f.revents & (libc::POLLERR | libc::POLLHUP) != 0);
        if broken {
            // SAFETY: both are async-signal-safe. SIGPIPE is blocked while this
            // handler runs, so the raised one is delivered — with the default
            // action, killing the process — the moment it returns.
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::raise(libc::SIGPIPE);
            }
        }
    }
    // SAFETY: a zeroed `sigaction` is valid; the handler is an `extern "C"`
    // function that lives for the whole program.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sigpipe as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGPIPE, &sa, std::ptr::null_mut());
    }
}

/// The advisory names flags. They have to be flags that exist.
///
/// Written after shipping four that did not: `--memory-swap`, `--pids-limit`,
/// `--cpuset-mems` and `--io-max` are Docker's spellings, and `system resources`
/// was printing them at operators as things to stop using on an engine whose
/// flag is `--cpuset` and whose I/O ceilings are the `--device-*-bps` family.
/// Nothing could tell: they are string literals in another crate, and the
/// compiler has no opinion about the inside of a string.
#[cfg(test)]
mod advisory_flag_tests {
    use clap::CommandFactory;

    /// Every long flag `container run` accepts.
    fn container_run_flags() -> std::collections::BTreeSet<String> {
        let cmd = <super::Cli as CommandFactory>::command();
        let container = cmd
            .get_subcommands()
            .find(|c| c.get_name() == "container")
            .expect("the `container` group exists");
        let run = container
            .get_subcommands()
            .find(|c| c.get_name() == "run")
            .expect("`container run` exists");
        run.get_arguments()
            .filter_map(|a| a.get_long().map(|l| format!("--{l}")))
            .collect()
    }

    #[test]
    fn named_flags_all_exist() {
        let real = container_run_flags();
        let mut missing = Vec::new();
        for c in delonix_linux::RESOURCE_CONTROLLERS {
            for f in delonix_linux::flags_of_controller(c) {
                if !real.contains(*f) {
                    missing.push(format!("{c}: {f}"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "`flags_of_controller` names flags that `container run` does not have: {missing:?}\n\
             The real ones are: {real:?}"
        );
    }

    /// The four that were wrong, named, so nobody reintroduces them by copying
    /// from Docker's documentation.
    #[test]
    fn the_docker_spellings_are_not_ours() {
        let real = container_run_flags();
        // `--pids-limit` and `--memory-reservation` DID land (CLI-parity review)
        // and were added to `flags_of_controller` in the same change; the rest
        // stay Docker-only spellings this engine does not ship.
        for f in ["--cpuset-mems", "--io-max"] {
            assert!(
                !real.contains(f),
                "{f} started to exist — if it really is ours, add it to \
                 `flags_of_controller` in the same commit"
            );
        }
    }

    /// DEF-001 regression: the free-text ADVISORY strings in `system.rs`
    /// (`system doctor` / `system resources`) must never advertise a Docker
    /// spelling as if it were our flag. The compiler cannot see inside a string
    /// literal (the class of bug `main.rs::advisory_flag_tests` exists for), and
    /// `system doctor` used to print `cgroup2 delegation (--memory/--cpus/--pids-limit)`
    /// — a `--pids-limit` flag that deliberately does not exist.
    #[test]
    fn delegation_labels_name_only_real_flags() {
        use crate::cmd::system::{
            DELEGATION_CHECK_LABEL, DELEGATION_LIMITS_APPLY, DELEGATION_LIMITS_REFUSED,
        };
        for label in [
            DELEGATION_CHECK_LABEL,
            DELEGATION_LIMITS_APPLY,
            DELEGATION_LIMITS_REFUSED,
        ] {
            for f in ["--cpuset-mems", "--io-max"] {
                assert!(
                    !label.contains(f),
                    "advisory label {label:?} names {f}, a flag `container run` does not have"
                );
            }
        }
        // Without delegation `container run` REFUSES `-m`/`--cpus`
        // (`preflight_resource_limits`): the label said «accepted and ignored»
        // in a session where `run -m` exited 69 (found validating #1222).
        assert!(!DELEGATION_LIMITS_REFUSED.contains("ignored"));
        assert!(DELEGATION_LIMITS_REFUSED.contains("DELONIX_ALLOW_UNENFORCED_LIMITS"));
    }
}

/// Every user-facing help string has to have a Portuguese translation, and the
/// only honest way to know is to walk the built `Command` and ask the catalog.
///
/// Measured before this test existed: **103 of the 232 subcommands printed
/// their help in English under `--l18n=pt`** — the `container` group, the
/// everyday surface, was 28 of them. The mechanism was never broken (see
/// `po::translate_help`); what was missing were the catalog entries, and
/// nothing was watching.
#[cfg(test)]
mod help_i18n_tests {
    use clap::CommandFactory;

    /// Flag descriptions still waiting for a translation. This is a RATCHET, not
    /// a tolerance: the test fails when the number goes UP (a regression) *and*
    /// when it goes DOWN (translate some, lower the number in the same commit).
    /// A plain `<=` would let the debt sit here forever while still reading as
    /// green.
    ///
    /// Measured after the `container` group was translated: 206 → 120.
    const ARG_HELP_PENDING: usize = 0;

    /// Walks about/long_about of the whole command tree, collecting whatever the
    /// catalog does not translate.
    fn untranslated(
        cmd: &clap::Command,
        path: &str,
        out: &mut Vec<String>,
        args: &mut Vec<String>,
    ) {
        for (what, text) in [
            ("about", cmd.get_about().map(|s| s.to_string())),
            ("long_about", cmd.get_long_about().map(|s| s.to_string())),
        ] {
            let Some(text) = text else { continue };
            // A string that is the SAME in both languages (`Containers:
            // run/ps/stop/...`) is not a gap — asking for a translation that
            // would be identical is how a catalog grows noise.
            if !crate::cmd::po::has_pt_translation(&text) && !is_same_in_both(&text) {
                out.push(format!("{path} ({what}): {text}"));
            }
        }
        for arg in cmd.get_arguments() {
            for (what, text) in [
                ("help", arg.get_help().map(|s| s.to_string())),
                ("long_help", arg.get_long_help().map(|s| s.to_string())),
            ] {
                let Some(text) = text else { continue };
                if !crate::cmd::po::has_pt_translation(&text) && !is_same_in_both(&text) {
                    args.push(format!("{path} --{} ({what}): {text}", arg.get_id()));
                }
            }
        }
        for sub in cmd.get_subcommands() {
            if sub.get_name() == "help" {
                continue;
            }
            untranslated(sub, &format!("{path} {}", sub.get_name()), out, args);
        }
    }

    /// The short list of strings that read identically in EN and pt_AO — a
    /// command-name enumeration is the same text in both.
    fn is_same_in_both(s: &str) -> bool {
        s.starts_with("Containers: run/ps/stop")
    }

    /// The command descriptions — what `--help` shows at the top and what the
    /// parent lists next to each subcommand. Strict: zero tolerated.
    #[test]
    fn every_command_help_has_a_pt_translation() {
        let (mut missing, mut args) = (Vec::new(), Vec::new());
        untranslated(&super::Cli::command(), "delonix", &mut missing, &mut args);
        assert!(
            missing.is_empty(),
            "{} command description(s) with no entry in pt.po:\n  {}",
            missing.len(),
            missing.join("\n  ")
        );
    }

    /// The manual's example comments are user text like any other: under
    /// `--l18n=pt` an EXAMPLES block in English would be the only thing left
    /// untranslated on screen. The COMMAND LINES do not count — `delonix
    /// container run -d` is written the same in every language, and asking for a
    /// translation of them is how a catalog gains noise.
    #[test]
    fn every_example_comment_has_a_pt_translation() {
        let mut missing: Vec<String> = Vec::new();
        for e in crate::cmd::manual::ENTRIES {
            for (comment, _) in e.examples {
                if !crate::cmd::po::has_pt_translation(comment) {
                    missing.push(format!("{}: {comment}", e.path));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "{} example comment(s) with no entry in pt.po:\n  {}",
            missing.len(),
            missing.join("\n  ")
        );
    }

    #[test]
    fn arg_help_can_only_shrink() {
        let (mut missing, mut args) = (Vec::new(), Vec::new());
        untranslated(&super::Cli::command(), "delonix", &mut missing, &mut args);
        assert_eq!(
            args.len(),
            ARG_HELP_PENDING,
            "arg help left untranslated: {} (expected {ARG_HELP_PENDING}). \
             If it went up, it is a new flag with no entry in pt.po; if it went down, \
             lower the constant in the same commit.\n  {}",
            args.len(),
            args.join("\n  ")
        );
    }
}

/// `docs/cli-stability.md` classifies every root command group as either
/// "Stable" or "NOT stable" — but nothing checked that classification was
/// EXHAUSTIVE. Measured before this test existed: of 33 real root groups,
/// only `container`/`image` (+ `build`, folded into the same promise) and the
/// 9 named in "NOT stable" had any status at all — 21 groups (`apply`,
/// `compose`, `volume`, `network`, `secret`, `stack`, … ) were simply never
/// mentioned by either list. A group with no status is a group nobody has to
/// think about before breaking, which is worse than one explicitly marked
/// unstable.
///
/// This mirrors the doc's own two lists in Rust and checks them against the
/// REAL `clap` tree, not a hand-copied module count (that count — 58 of 71
/// `pub mod` — was itself wrong: most of those modules are internal
/// implementation files, not CLI groups a user ever types).
#[cfg(test)]
mod cli_stability_classification_tests {
    use clap::CommandFactory;

    /// Groups `docs/cli-stability.md`'s "Stable" section covers: the name,
    /// positional order, listed flags and exit codes don't change without a
    /// major. `build` is included here even though it is its own root
    /// command — the doc's fenced block names it in the same breath as
    /// `image`, as the promise for `delonix build`.
    ///
    /// The Docker/Podman root verbs (`run`/`ps`/`stop`/…) are STABLE too, and
    /// for free: each is a true alias that forwards into the SAME handler as its
    /// `container <verb>`/`image <verb>` counterpart, so it inherits that
    /// surface's promise by construction — there is no second contract to break.
    ///
    /// `wait` is deliberately NOT here: it is the one table entry that collides
    /// with a verb this engine already had (the manifest wait), so it is a
    /// polymorphic root verb, not a plain alias — classified under
    /// NOT_STABLE_GROUPS with the rest of the manifest surface. Its container
    /// path is still promised, through the `container` group.
    const STABLE_GROUPS: &[&str] = &[
        "container",
        "image",
        "build", // groups + build
        // Docker/Podman root verbs (aliases of container/image — see above).
        "run",
        "create",
        "ps",
        "start",
        "stop",
        "restart",
        "rm",
        "exec",
        "logs",
        "kill",
        "attach",
        "stats",
        "pull",
        "images",
        "rmi",
        "tag",
        "save",
        "load",
        "push",
        // Added in the CLI-parity review: the remaining Docker/Podman root
        // verbs, true aliases of their group form.
        "cp",
        "port",
        "login",
        "logout",
        "info",
        "events",
        // CLI-parity second wave: the remaining Docker/Podman root verbs that
        // alias a `container <verb>` handler 1:1.
        "pause",
        "unpause",
        "commit",
        "top",
        "rename",
        "history",
        "untag",
        "export",
        "import",
        "search",
    ];

    /// Every other real top-level group, mirroring "NOT stable" 1:1. A group
    /// added to `Cmd` has to land in ONE of these two lists (and in
    /// `docs/cli-stability.md`) in the same commit — that's what
    /// `every_root_group_is_classified_exactly_once` enforces.
    const NOT_STABLE_GROUPS: &[&str] = &[
        "api-resources",
        "app",
        "appliance",
        "apply",
        "backup",
        "bucket",
        "builder",
        "cluster",
        "compatibility",
        "compose",
        "completion",
        "config",
        "dashboard",
        "delete",
        "describe",
        "diff",
        "drift",
        "explain",
        "get",
        "gitops",
        "hosts",
        "init",
        "man",
        "manifest",
        "migrate",
        "mcp",
        "net",
        "network",
        "node-api",
        "node-ca",
        "node-enroll",
        "oci-runtime",
        "pipeline",
        "plan",
        "plugin",
        "pod",
        "policy",
        "provider",
        "secret",
        "serve",
        "stack",
        "system",
        "systemcontainer",
        "telemetry",
        "version",
        "vm",
        "volume",
        "wait",
        "workload",
    ];

    /// `help` is `clap`-synthesized; no version has ever promised anything
    /// about it. `ingress-proxy`, `probe-ports` and `probe-get` are
    /// `#[command(hide = true)]` — real in the tree (so `get_subcommands()` sees
    /// it) but not a public surface a user ever types; `stack apply`, `vm ls
    /// --ports` and `telemetry probe` launch them by argv, inside a netns. None
    /// belongs in either stability list.
    // The hidden Docker/Podman compatibility shims are neither stable nor
    // unstable PUBLIC surface — they exist only to turn a ported `docker
    // swarm`/`podman machine` into an actionable error. Excluded like the other
    // non-group entries.
    const NOT_A_GROUP: &[&str] = &[
        "help",
        "ingress-proxy",
        "probe-ports",
        "probe-get",
        "vm-port-forward",
        "swarm",
        "node",
        "service",
        "machine",
        "context",
        "buildx",
        "builder",
        "bake",
        "checkpoint",
    ];

    #[test]
    fn every_root_group_is_classified_exactly_once() {
        let cmd = super::Cli::command();
        let mut unclassified = Vec::new();
        let mut double_classified = Vec::new();
        for sub in cmd.get_subcommands() {
            let name = sub.get_name();
            if NOT_A_GROUP.contains(&name) {
                continue;
            }
            let stable = STABLE_GROUPS.contains(&name);
            let not_stable = NOT_STABLE_GROUPS.contains(&name);
            if stable && not_stable {
                double_classified.push(name.to_string());
            } else if !stable && !not_stable {
                unclassified.push(name.to_string());
            }
        }
        assert!(
            unclassified.is_empty(),
            "top-level group(s) with no stability classification — add to \
             STABLE_GROUPS or NOT_STABLE_GROUPS (and to docs/cli-stability.md) in the \
             SAME commit that introduced them: {unclassified:?}"
        );
        assert!(
            double_classified.is_empty(),
            "group(s) in the stability promise AND in the not-stable list \
             at the same time — it may only be in one: {double_classified:?}"
        );
    }

    /// The inverse of the guard above: a name in either list that is no
    /// longer a real group is a promise (or a disclaimer) about something
    /// that stopped existing. That's exactly what happened to
    /// `storage`/`sharevolume` after #216 — they stayed in "NOT stable" long
    /// after `delonix storage`/`delonix sharevolume` already answered
    /// "unrecognized subcommand".
    #[test]
    fn no_classified_name_outlives_its_group() {
        let cmd = super::Cli::command();
        let real: Vec<&str> = cmd.get_subcommands().map(|s| s.get_name()).collect();
        let stale: Vec<&str> = STABLE_GROUPS
            .iter()
            .chain(NOT_STABLE_GROUPS.iter())
            .filter(|name| !real.contains(name))
            .copied()
            .collect();
        assert!(
            stale.is_empty(),
            "classified name(s) that are no longer a real command group \
             — update STABLE_GROUPS/NOT_STABLE_GROUPS and docs/cli-stability.md \
             in the same commit that removed them: {stale:?}",
        );
    }
}

/// The actual promise for `container`/`image`, checked against the real
/// `clap` tree instead of trusted on the page. There was no such check
/// before this — the doc could drift from the code (as it already had:
/// `-i`/`-t` were listed as if they belonged to `run`, when they have only
/// ever existed on `exec`) and nothing would notice until an operator's
/// script broke on an upgrade.
#[cfg(test)]
mod container_image_contract_tests {
    use clap::CommandFactory;
    use std::collections::BTreeSet;

    fn verb<'a>(cmd: &'a clap::Command, group: &str, verb: &str) -> &'a clap::Command {
        cmd.get_subcommands()
            .find(|c| c.get_name() == group)
            .unwrap_or_else(|| panic!("`delonix {group}` disappeared"))
            .get_subcommands()
            .find(|c| c.get_name() == verb)
            .unwrap_or_else(|| panic!("`delonix {group} {verb}` disappeared"))
    }

    fn subcommand_names(cmd: &clap::Command, group: &str) -> BTreeSet<String> {
        cmd.get_subcommands()
            .find(|c| c.get_name() == group)
            .unwrap_or_else(|| panic!("`delonix {group}` disappeared"))
            .get_subcommands()
            .map(|s| s.get_name().to_string())
            .collect()
    }

    #[test]
    fn container_keeps_every_promised_verb() {
        let cmd = super::Cli::command();
        let real = subcommand_names(&cmd, "container");
        for name in [
            "run", "ps", "stop", "start", "restart", "kill", "rm", "exec", "logs", "wait",
            "inspect", "port", "rename", "pause", "unpause",
        ] {
            assert!(
                real.contains(name),
                "`container {name}` disappeared — docs/cli-stability.md promises \
                 it does not break without a major"
            );
        }
    }

    #[test]
    fn image_keeps_every_promised_verb() {
        let cmd = super::Cli::command();
        let real = subcommand_names(&cmd, "image");
        for name in ["pull", "ls", "remove"] {
            assert!(
                real.contains(name),
                "`image {name}` disappeared — docs/cli-stability.md promises \
                 it does not break without a major"
            );
        }
    }

    #[test]
    fn container_run_keeps_every_promised_flag() {
        let cmd = super::Cli::command();
        let run = verb(&cmd, "container", "run");
        let long: BTreeSet<String> = run
            .get_arguments()
            .filter_map(|a| a.get_long().map(|l| format!("--{l}")))
            .collect();
        for f in [
            "--name",
            "--rm",
            "--net",
            "--pull",
            "--platform",
            "--umask",
            "--cgroupns",
            "--restart",
            "--memory",
            "--memory-reservation",
            "--memory-swap",
            "--pids-limit",
            "--cpus",
            "--cpu-shares",
            "--blkio-weight",
            "--oom-score-adj",
            "--entrypoint",
            "--add-host",
            "--wait",
            "--publish-all",
            "--no-healthcheck",
            "--label-file",
            "--annotation",
        ] {
            assert!(long.contains(f), "`container run {f}` disappeared");
        }
        assert!(
            long.iter().any(|f| f.starts_with("--health-")),
            "`container run --health-*` disappeared"
        );
        let short: BTreeSet<char> = run.get_arguments().filter_map(|a| a.get_short()).collect();
        // `-i`/`-t` joined the set so `run -it` parses like docker/podman — the
        // gap flow 1 of the CLI-parity review hit on its very first line.
        for f in ['d', 'i', 't', 'p', 'P', 'v', 'e', 'w', 'u'] {
            assert!(short.contains(&f), "`container run -{f}` disappeared");
        }
    }

    #[test]
    fn container_exec_keeps_every_promised_flag() {
        let cmd = super::Cli::command();
        let exec = verb(&cmd, "container", "exec");
        let short: BTreeSet<char> = exec.get_arguments().filter_map(|a| a.get_short()).collect();
        for f in ['d', 'i', 't', 'e', 'w', 'u'] {
            assert!(short.contains(&f), "`container exec -{f}` disappeared");
        }
    }
}

/// Every command this CLI names in its own text has to EXIST in this CLI.
///
/// This replaces the old command-citation test, which was written for the same class
/// and could not see any of it. That test compared only the FIRST word after
/// the tool name against the TOP-LEVEL subcommand names, over a hand-written
/// list of twelve files. So a reference to `pod ls` passed — `pod` is real, and
/// the second word was never read — and with it every one of these, live in
/// v3.0.0:
///
/// * the top-level `--help` advertised three verbs that answer `unrecognized
///   subcommand` (`backup … list`, `pod … ls`, `vm … status`), plus `net
///   httproute … ls` and an `image vm … etc`;
/// * ten messages told the operator to run one — four `pod ls`, a `pod
///   describe`, a `pod rm -f`, a `vm rm`, an `image inspect`, and, worst of the
///   set, a `vm status` printed in the "next steps" block right after a
///   SUCCESSFUL `vm create`, which is exactly where somebody new goes next.
///
/// Two shapes go stale when a command is removed, so there are two tests, both
/// against the live `clap` tree and never a second list to forget:
/// [`no_group_summary_advertises_a_verb_that_does_not_exist`] and
/// [`no_string_in_the_sources_tells_the_operator_to_run_a_dead_command`].
///
/// The origin story of the old test is worth keeping: it came from using the
/// product, when `net boot status` said «run `delonix boot enable`» — a
/// recovery instruction pointing at a command removed 19 versions earlier.
#[cfg(test)]
mod dead_command_reference_tests {
    use clap::CommandFactory;
    use std::collections::{BTreeMap, BTreeSet};

    /// path (`["net", "ingress"]`) → the names AND aliases of its subcommands.
    /// A command absent from this map is a leaf: whatever follows it on a
    /// command line is an argument, and arguments are none of our business.
    fn tree(
        cmd: &clap::Command,
        path: Vec<String>,
        out: &mut BTreeMap<Vec<String>, BTreeSet<String>>,
    ) {
        let kids: BTreeSet<String> = cmd
            .get_subcommands()
            .flat_map(|s| {
                std::iter::once(s.get_name().to_string())
                    .chain(s.get_all_aliases().map(|a| a.to_string()))
            })
            .collect();
        if kids.is_empty() {
            return;
        }
        for sub in cmd.get_subcommands() {
            let mut p = path.clone();
            p.push(sub.get_name().to_string());
            tree(sub, p, out);
        }
        out.insert(path, kids);
    }

    /// Trailing punctuation is the norm here, not the exception: these
    /// references live inside backticks, parentheses and sentences (``(see
    /// `delonix get pods`)``). Without this the token would be ``pods`)`` and
    /// would never be checked — a silent hole exactly where the real bugs were.
    fn clean(tok: &str) -> &str {
        tok.trim_matches(|c: char| "`'\".,;:)(!?".contains(c))
    }

    fn is_word(tok: &str) -> bool {
        !tok.is_empty()
            && tok.starts_with(|c: char| c.is_ascii_lowercase())
            && tok
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    }

    fn subcommand_at<'a>(root: &'a clap::Command, path: &[String]) -> Option<&'a clap::Command> {
        let mut cur = root;
        for seg in path {
            cur = cur.get_subcommands().find(|s| s.get_name() == seg)?;
        }
        Some(cur)
    }

    /// Slash runs anywhere in the summary, plus the comma list after a colon.
    fn candidate_lists(about: &str) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        for chunk in about.split_whitespace() {
            if chunk.contains('/') {
                out.push(chunk.split('/').map(str::to_string).collect());
            }
        }
        if let Some((_, tail)) = about.split_once(": ") {
            out.push(tail.split(',').map(|s| s.trim().to_string()).collect());
        }
        out
    }

    /// A group's summary lists its own verbs (`create/logs/exec/cp/attach`).
    ///
    /// **The majority rule is what makes this usable.** The same punctuation
    /// carries prose that only LOOKS like a verb list — `Archives of ONE
    /// resource (container/pod/vm/stack)`, ``The plumbing that carries the
    /// networks: firewall, proxy, tunnels, namespaces`` (ADR-0023),
    /// ``Kubernetes clusters: `kubeadm` bootstrap, VM provisioning`` — and
    /// demanding those resolve would flood this test with noise until somebody
    /// deleted it. So a candidate list is JUDGED only when more than half of
    /// its tokens already are subcommands of that group; then every one of them
    /// has to be. It cannot catch a list that was wrong from the start, and it
    /// is not meant to: the failure mode is a removal turning one verb of an
    /// otherwise correct list stale, which is what the last three releases did.
    #[test]
    fn no_group_summary_advertises_a_verb_that_does_not_exist() {
        let cmd = super::Cli::command();
        let mut t = BTreeMap::new();
        tree(&cmd, vec![], &mut t);
        let mut bad = Vec::new();
        for (path, kids) in &t {
            let label = if path.is_empty() {
                String::new()
            } else {
                format!(" {}", path.join(" "))
            };
            let Some(about) =
                subcommand_at(&cmd, path).and_then(|c| c.get_about().map(|s| s.to_string()))
            else {
                continue;
            };
            for list in candidate_lists(&about) {
                let toks: Vec<&str> = list
                    .iter()
                    .map(|s| clean(s))
                    .filter(|t| is_word(t))
                    .collect();
                if toks.len() < 2 {
                    continue;
                }
                let hits = toks.iter().filter(|t| kids.contains(**t)).count();
                if hits * 2 <= toks.len() {
                    continue; // prose, not a verb list
                }
                for t in toks.iter().filter(|t| !kids.contains(**t)) {
                    bad.push(format!(
                        "`delonix{label}` advertises `{t}` in its summary — no such subcommand"
                    ));
                }
            }
        }
        assert!(
            bad.is_empty(),
            "{} lying summary/summaries:\n  {}",
            bad.len(),
            bad.join("\n  ")
        );
    }

    /// The `delonix …` runs on a line that are DELIMITED as commands: the word
    /// has to sit immediately after a backtick or a double quote, and the span
    /// ends at the matching one.
    ///
    /// That is not tidiness, it is what separates a command from a sentence.
    /// ``the `delonix network` that owns it`` closes the backtick after
    /// `network`, so `that` never enters the span; ``(see `delonix get pods`)``
    /// puts the whole path inside it. Reading to end-of-line instead flagged
    /// fifteen ordinary English comments, and a test that cries wolf gets
    /// deleted — which is how the previous one ended up matching only the first
    /// word.
    fn command_spans(line: &str) -> Vec<&str> {
        let b = line.as_bytes();
        let mut out = Vec::new();
        for (i, _) in line.match_indices("delonix ") {
            if i == 0 {
                continue;
            }
            let delim = b[i - 1];
            if delim != b'`' && delim != b'"' {
                continue;
            }
            let rest = &line[i + 8..];
            out.push(match rest.find(delim as char) {
                Some(end) => &rest[..end],
                None => rest,
            });
        }
        out
    }

    /// Every crate source, not a hand-written list of twelve: the messages that
    /// were stale live in `pod.rs`, `workload.rs`, `dockerapi.rs` and
    /// `manual_entries.rs`, and none of those was on it.
    fn rust_sources() -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        out
    }

    /// Every `delonix <path>` written in this crate's sources — error messages,
    /// "next steps" blocks, manual examples, doc comments — has to resolve.
    ///
    /// Walking a span stops at the first thing that cannot be a subcommand: a
    /// flag, a `<placeholder>`, a `{interpolation}`, or simply a leaf, after
    /// which everything is an argument. A first token that is not a top-level
    /// command means the sentence was about something else and is left alone —
    /// which is also why `` `delonix netns holder` `` needs no exception here:
    /// that re-exec is intercepted from the raw `std::env::args()` before clap
    /// sees anything, deliberately absent from the public tree.
    #[test]
    fn no_string_in_the_sources_tells_the_operator_to_run_a_dead_command() {
        let cmd = super::Cli::command();
        let mut t = BTreeMap::new();
        tree(&cmd, vec![], &mut t);
        let mut bad = Vec::new();
        for file in rust_sources() {
            let src = std::fs::read_to_string(&file).unwrap_or_default();
            for (lineno, line) in src.lines().enumerate() {
                for span in command_spans(line) {
                    let mut path: Vec<String> = Vec::new();
                    for raw in span.split_whitespace() {
                        let Some(kids) = t.get(&path) else { break }; // leaf: arguments from here on
                        let tok = clean(raw);
                        if !is_word(tok) {
                            break;
                        }
                        if !kids.contains(tok) {
                            if !path.is_empty() {
                                bad.push(format!(
                                    "{}:{}: `delonix {} {tok}` — no such `{tok}`",
                                    file.display(),
                                    lineno + 1,
                                    path.join(" ")
                                ));
                            }
                            break;
                        }
                        path.push(tok.to_string());
                    }
                }
            }
        }
        assert!(
            bad.is_empty(),
            "{} reference(s) to commands that do not exist:\n  {}",
            bad.len(),
            bad.join("\n  ")
        );
    }
}

#[cfg(test)]
mod cluster_name_tests {
    use super::{Cli, Cmd};
    use crate::cmd::cluster::ClusterCmd;
    use clap::Parser;

    fn parse(argv: &[&str]) -> (Option<String>, Vec<String>, Option<ClusterCmd>) {
        let mut v = vec!["delonix", "cluster"];
        v.extend_from_slice(argv);
        match Cli::try_parse_from(v).expect("parses").cmd {
            Cmd::Cluster {
                name,
                kubectl,
                action,
            } => (name, kubectl, action),
            _ => panic!("not `cluster`"),
        }
    }

    /// After `--name <cluster>` every word is kubectl's, flags and all —
    /// including `apply`, `drain` and `uncordon`, which are ALSO `cluster`
    /// subcommands and would otherwise be parsed as ours.
    #[test]
    fn everything_after_name_goes_to_kubectl() {
        for (argv, want) in [
            (&["--name", "gdg", "get", "pods"][..], &["get", "pods"][..]),
            (
                &[
                    "--name",
                    "gdg",
                    "-n",
                    "kube-system",
                    "get",
                    "pods",
                    "-o",
                    "wide",
                ],
                &["-n", "kube-system", "get", "pods", "-o", "wide"],
            ),
            (
                &["--name", "gdg", "apply", "-f", "x.yaml"],
                &["apply", "-f", "x.yaml"],
            ),
            (
                &["--name=gdg", "drain", "n1", "--force"],
                &["drain", "n1", "--force"],
            ),
            (
                &["--name", "gdg", "logs", "-f", "deploy/a"],
                &["logs", "-f", "deploy/a"],
            ),
        ] {
            let (name, kubectl, action) = parse(argv);
            assert_eq!(name.as_deref(), Some("gdg"), "{argv:?}");
            assert_eq!(kubectl, want, "{argv:?}");
            assert!(action.is_none(), "{argv:?}");
        }
    }

    /// Without `--name` the subcommands are what they were — their own
    /// `--name` (`create --name`) included.
    #[test]
    fn without_name_the_subcommands_are_unchanged() {
        assert!(
            matches!(parse(&["ls", "-A"]), (None, k, Some(ClusterCmd::Ls { all: true, .. })) if k.is_empty())
        );
        assert!(matches!(
            parse(&["start", "gdg", "--no-wait"]),
            (None, _, Some(ClusterCmd::Start { no_wait: true, .. }))
        ));
        assert!(matches!(
            parse(&["start", "gdg"]),
            (
                None,
                _,
                Some(ClusterCmd::Start {
                    timeout: 300,
                    no_wait: false,
                    ..
                })
            )
        ));
        assert!(matches!(
            parse(&["create", "--name", "dev"]),
            (None, _, Some(ClusterCmd::Create { .. }))
        ));
    }

    /// `start`/`stop` name the cluster with `--name`, like `create`; the removed
    /// positional still parses (into its own field), so that `run` can refuse it
    /// with the `--name` spelling instead of clap's bare "unexpected argument".
    #[test]
    fn start_and_stop_take_the_cluster_by_name() {
        for verb in ["start", "stop"] {
            let (_, _, action) = parse(&[verb, "--name", "gdg"]);
            let (name, pos) = match action {
                Some(ClusterCmd::Start {
                    name, positional, ..
                })
                | Some(ClusterCmd::Stop { name, positional }) => (name, positional),
                _ => panic!("{verb}: not start/stop"),
            };
            assert_eq!((name.as_deref(), pos), (Some("gdg"), None), "{verb}");
            let (_, _, action) = parse(&[verb, "gdg"]);
            let pos = match action {
                Some(ClusterCmd::Start { positional, .. })
                | Some(ClusterCmd::Stop { positional, .. }) => positional,
                _ => panic!("{verb}: not start/stop"),
            };
            assert_eq!(pos.as_deref(), Some("gdg"), "{verb}");
            let refusal = crate::cmd::cluster::refuse_positional_name(verb, "gdg").to_string();
            let wanted = format!("`delonix cluster {verb} --name gdg`");
            assert!(refusal.contains(&wanted), "{verb}: {refusal}");
        }
    }

    /// The removed positional form still PARSES — into words with no
    /// `--name`, which `main` refuses with the `--name` spelling.
    #[test]
    fn the_positional_form_arrives_without_a_name() {
        let (name, kubectl, action) = parse(&["gdg", "get", "pods"]);
        assert_eq!(name, None);
        assert_eq!(kubectl, ["gdg", "get", "pods"]);
        assert!(action.is_none());
    }

    #[test]
    fn timeout_and_no_wait_do_not_go_together() {
        assert!(Cli::try_parse_from([
            "delonix",
            "cluster",
            "start",
            "--timeout",
            "9",
            "--no-wait"
        ])
        .is_err());
    }
}

#[cfg(test)]
mod exec_separator_tests {
    use super::{Cli, Cmd};
    use crate::cmd::container::{ContainerCmd, ExecArgs};
    use clap::Parser;

    /// Returns `(user, env, container, command)` — the container is now the
    /// first element of the trailing `id_command`, split exactly as the handler
    /// does via `ExecArgs::split_id_command`.
    fn exec_of(argv: &[&str]) -> (Option<String>, Vec<String>, String, Vec<String>) {
        let cli = Cli::try_parse_from(argv).expect("parses");
        match cli.cmd {
            Cmd::Container {
                action:
                    ContainerCmd::Exec(ExecArgs {
                        user,
                        env,
                        id_command,
                        ..
                    }),
            } => {
                let (id, command) = ExecArgs::split_id_command(id_command)
                    .expect("the split accepts this container");
                (user, env, id, command)
            }
            _ => panic!("not container exec"),
        }
    }

    /// A mistyped flag is not taken as the CONTAINER. Before this guard,
    /// `exec --no-such-flag` answered `no such container:
    /// --no-such-flag` — naming a container when what was misspelled was
    /// a flag. Docker and Podman answer `unknown flag`. Measured on 0.1.2; see
    /// `cmd::container::refuse_leading_dash_operand`.
    #[test]
    fn a_mistyped_flag_is_not_taken_as_the_container() {
        let cli = Cli::try_parse_from(["delonix", "container", "exec", "--no-such-flag"])
            .expect("the parser accepts it: the positional carries allow_hyphen_values");
        let Cmd::Container {
            action: ContainerCmd::Exec(ExecArgs { id_command, .. }),
        } = cli.cmd
        else {
            panic!("not container exec")
        };
        let err = ExecArgs::split_id_command(id_command)
            .expect_err("a container beginning with `-` has to be refused");
        let msg = err.to_string();
        assert!(
            msg.contains("--no-such-flag"),
            "the refusal has to NAME the token: {msg}"
        );
        assert!(
            msg.contains("container"),
            "the refusal has to say which operand it is about: {msg}"
        );
    }

    /// The argv the CRI builds for `kubectl exec <pod> -- -u 0 sh`
    /// (`delonix_cri::streaming::subprocess_args`): the command stays the
    /// command, and the container's own user stays in force. The `--` separator
    /// still works (clap consumes it) — the CRI path keeps relying on it.
    ///
    /// This is also the control for the guard above: the separator puts the
    /// container FIRST in the trailing list, so the guard never sees a leading
    /// `-` and the CRI path is untouched.
    #[test]
    fn a_command_after_the_separator_is_never_an_option_of_exec() {
        let (user, env, id, command) = exec_of(&[
            "delonix",
            "container",
            "exec",
            "cri-a",
            "--",
            "-u",
            "0",
            "-e",
            "X=1",
            "sh",
        ]);
        assert_eq!(id, "cri-a");
        assert_eq!(user, None);
        assert!(env.is_empty());
        assert_eq!(command, ["-u", "0", "-e", "X=1", "sh"]);
    }

    /// Docker parity: WITHOUT the separator too, every token after the container
    /// is the command — `exec` stops parsing its own flags at the container, so
    /// `-u 0` here is the command, NOT `exec`'s `--user`. (Before the trailing
    /// split this stole `-u 0` into `--user`; that regression is what this fix
    /// closes. Flags for `exec` itself go BEFORE the container.)
    #[test]
    fn without_the_separator_the_tokens_after_the_container_are_the_command() {
        let (user, _, id, command) =
            exec_of(&["delonix", "container", "exec", "cri-a", "-u", "0", "sh"]);
        assert_eq!(id, "cri-a");
        assert_eq!(
            user, None,
            "`-u` after the container must NOT be exec's --user"
        );
        assert_eq!(command, ["-u", "0", "sh"]);
    }

    /// `exec`'s own flags still work when placed BEFORE the container.
    #[test]
    fn exec_flags_before_the_container_still_parse() {
        let (user, _, id, command) =
            exec_of(&["delonix", "container", "exec", "-u", "0", "cri-a", "sh"]);
        assert_eq!(id, "cri-a");
        assert_eq!(user.as_deref(), Some("0"));
        assert_eq!(command, ["sh"]);
    }
}

#[cfg(test)]
mod flag_taken_as_operand_tests {
    /// What `run()` does with `argv` up to the operand check: `Some(rc)` when
    /// it exits there, `None` when the command goes on to its handler.
    fn usage_exit(argv: &[&str]) -> Option<i32> {
        let mut command = super::build_command();
        let matches = command
            .try_get_matches_from_mut(argv.iter().copied())
            .expect("clap accepts it: the operand carries allow_hyphen_values");
        super::flag_taken_as_operand(&mut command, &matches).map(|e| {
            assert_eq!(e.kind(), clap::error::ErrorKind::UnknownArgument);
            let text = e.render().to_string();
            assert!(
                text.contains(argv[argv.len() - 2]),
                "names the token: {text}"
            );
            assert!(
                text.contains("Usage:"),
                "reported as clap reports usage: {text}"
            );
            e.exit_code()
        })
    }

    /// e2e `semantics-run-invalid-flag`: a mistyped flag before the image
    /// answered 1, the class of a failed piece of work, where an unknown flag
    /// on any other command answers 2 (invalid usage, `exitcode.rs`).
    #[test]
    fn a_mistyped_flag_before_the_operand_is_a_usage_error() {
        for argv in [
            &["delonix", "run", "--naoexiste-flag", "busybox"][..],
            &["delonix", "container", "run", "--naoexiste-flag", "busybox"],
            &["delonix", "create", "--naoexiste-flag", "busybox"],
            &["delonix", "exec", "--naoexiste-flag", "web"],
        ] {
            assert_eq!(usage_exit(argv), Some(2), "{argv:?}");
        }
    }

    /// The control: a dash AFTER the operand is the container's own argument.
    #[test]
    fn a_dash_after_the_operand_still_reaches_the_container() {
        assert_eq!(usage_exit(&["delonix", "run", "busybox", "ls", "-l"]), None);
        assert_eq!(usage_exit(&["delonix", "exec", "web", "ls", "-l"]), None);
        assert_eq!(usage_exit(&["delonix", "ps", "-a"]), None);
    }
}
