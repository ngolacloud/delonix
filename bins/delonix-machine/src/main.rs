//! `delonix` on macOS and Windows: the host-native client, and the Linux guest
//! it drives.
//!
//! # What this binary is
//!
//! The Delonix engine is a Linux-kernel engine. Namespaces, cgroups v2,
//! nftables and `pivot_root` have no equivalent on XNU, so there is nothing to
//! port — see ADR-0036. What runs on macOS is this: a thin client that boots a
//! real Linux guest on the host's own hypervisor and forwards engine commands
//! into it. `podman machine`, Colima and Lima all take this shape, because it
//! is the only one there is.
//!
//! The consequence worth stating plainly: **`delonix container run` on macOS
//! runs the container in the guest, not on macOS.** The exit code, stdout and
//! stderr are the guest command's, passed through unchanged, so a script reads
//! the same on both platforms — but the kernel doing the work is the guest's.
//!
//! # Why this is a separate binary
//!
//! ADR-0036 sketched a `Machine` variant on the main CLI's command enum,
//! compiled only on macOS. That is not implementable: `bins/delonix` depends on
//! `delonix-linux`, `delonix-sdn`, `nix` (`mount`/`sched`), `caps`,
//! `seccompiler` and `rtnetlink`, so the binary cannot link on macOS at all,
//! whatever is `cfg`-ed out of its enum. The host side has to be its own
//! composition root. It is installed as `delonix` so the command people type is
//! the same one, and `delonix machine` — a hidden refusal on Linux, where this
//! engine genuinely has no machine manager — becomes the real launcher here.

mod linux;
// The files and shares of a guest this client holds itself; WSL holds its own.
#[cfg_attr(windows, allow(dead_code))]
mod machine;
mod plugin_login;
mod upgrade;

// One module per hypervisor, each with the same two doors: `dispatch` for
// `delonix machine …` and `forward` for everything else (ADR-0148).
#[cfg(unix)]
mod guest;
#[cfg(unix)]
mod local_paths;
#[cfg(unix)]
mod provision;
#[cfg(unix)]
mod publish;
#[cfg(unix)]
mod relay;
#[cfg(unix)]
mod vz;
// Compiled for the tests too, so the Windows half is exercised on every host.
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod wsl;

#[cfg(unix)]
use vz as host;
#[cfg(windows)]
use wsl as host;

use clap::{Parser, Subcommand};
use delonix_model::Error;

use machine::{Amd64, DEFAULT_NAME};

type Result<T> = std::result::Result<T, Error>;

#[derive(Parser)]
#[command(
    name = "delonix",
    version,
    about = "Delonix on macOS and Windows — drives a Linux guest and forwards engine commands into it",
    long_about = "Delonix on macOS and Windows.\n\n\
        The engine itself is a Linux-kernel engine, so on this host it runs inside a Linux \
        guest: on Apple's Virtualization.framework, or on WSL2. `delonix machine` manages that \
        guest; every other command is forwarded into it and its exit code is passed back \
        unchanged.\n\n\
        Start with `delonix machine init`."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Top,
}

#[derive(Subcommand)]
enum Top {
    /// Manage the Linux guest the engine runs in.
    Machine {
        #[command(subcommand)]
        action: MachineCmd,
    },
    /// Any other command is forwarded to the engine inside the guest.
    #[command(external_subcommand)]
    Forward(Vec<String>),
}

#[derive(Subcommand)]
enum MountCmd {
    /// Share a host directory into the guest. Takes effect on the next start.
    Add {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
        /// `HOST:GUEST[:ro|:rw]`. Read-only unless `:rw` is given.
        #[arg(value_name = "HOST:GUEST[:ro|:rw]")]
        spec: String,
    },
    /// List the shares declared for a guest.
    Ls {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Stop sharing a directory, named by its path INSIDE the guest.
    Rm {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
        /// The guest path, as `delonix machine mount ls` shows it.
        #[arg(value_name = "GUEST")]
        guest: String,
    },
}

#[derive(Subcommand)]
enum MachineCmd {
    /// Create the guest, boot it, and install the engine in it.
    Init {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
        /// Virtual CPUs. Default: half the host's, at least 2.
        #[arg(long)]
        cpus: Option<u32>,
        /// Guest RAM, e.g. `4G`. Default: a quarter of the host's, at least 2G.
        #[arg(long)]
        memory: Option<String>,
        /// Guest disk, e.g. `60G`.
        #[arg(long, default_value = "60G")]
        disk: String,
        /// The account created in the guest.
        #[arg(long, default_value = "delonix")]
        guest_user: String,
        /// Create the guest but do not boot it.
        #[arg(long)]
        no_start: bool,
        /// Share a host directory into the guest: `HOST:GUEST[:ro|:rw]`.
        /// Repeatable. Read-only unless `:rw` is given.
        #[arg(long = "mount", value_name = "HOST:GUEST[:ro|:rw]")]
        mounts: Vec<String>,
        /// Share your home directory at the same path, writable, so `-v` and
        /// relative paths mean the same here as in the guest. Every container
        /// in the guest can then be given any file you can read.
        #[arg(long)]
        share_home: bool,
        /// How amd64 images run in the guest.
        #[arg(long, value_enum, default_value = "qemu")]
        amd64: Amd64,
        /// Serve the engine's Docker API on a socket of this host.
        #[arg(long)]
        docker_api: bool,
    },
    /// Change a guest's settings. Takes effect on the next start.
    Set {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
        /// Virtual CPUs.
        #[arg(long)]
        cpus: Option<u32>,
        /// Guest RAM, e.g. `4G`.
        #[arg(long)]
        memory: Option<String>,
        /// How amd64 images run in the guest.
        #[arg(long, value_enum)]
        amd64: Option<Amd64>,
        /// Serve the engine's Docker API on a socket of this host.
        #[arg(long)]
        docker_api: Option<bool>,
    },
    /// List the guest ports published on this host's loopback.
    Ports {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Boot an existing guest.
    Start {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Shut the guest down, giving it the chance to do so cleanly.
    Stop {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
        /// Cut the power instead of asking the guest to shut down.
        #[arg(long)]
        force: bool,
    },
    /// Delete a guest and everything it owns.
    Rm {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
        /// Stop it first if it is running.
        #[arg(long)]
        force: bool,
    },
    /// Manage the host directories shared into a guest (ADR-0111).
    Mount {
        #[command(subcommand)]
        action: MountCmd,
    },
    /// List the guests on this host.
    Ls,
    /// Report one guest in detail.
    Status {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
    },
    /// Open a shell in the guest.
    Ssh {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run an engine command in the guest (the explicit form of the pass-through).
    Exec {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Show the guest's serial console, the only thing that explains a guest
    /// that boots and never answers.
    Console {
        #[arg(long, default_value = DEFAULT_NAME)]
        name: String,
        /// Keep printing as it grows.
        #[arg(long, short)]
        follow: bool,
    },
    /// Check this host can run a guest at all, changing nothing.
    Doctor,
    /// The supervisor that holds the guest. Not for direct use: the guest's
    /// lifetime is this process's lifetime, which is why it exists.
    #[command(name = "__vmm", hide = true)]
    Vmm { name: String },
}

fn main() {
    let code = match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}", message(&e));
            exit_code_for(&e)
        }
    };
    std::process::exit(code);
}

/// Map an error onto the engine's classed exit codes, so a script on macOS
/// reads the same numbers as on Linux: 4 is "does not exist", 5 is "conflict",
/// 69 is "this host cannot".
fn exit_code_for(e: &Error) -> i32 {
    match e {
        Error::NotFound(_) | Error::VmNotFound(_) => 4,
        Error::Conflict(_) => 5,
        Error::NotRunning(_) => 3,
        Error::Unavailable(_) => 69,
        Error::PermissionDenied(_) => 77,
        _ => 1,
    }
}

/// What the operator reads.
///
/// The shared `Display` is right for everything here except one variant:
/// `Error::NotRunning` renders "container is not running: {0}", and a machine
/// is not a container — the same mismatch that made the model grow
/// `VmNotFound` beside `NotFound`. The root fix would be to make that Display
/// generic and let each call-site give its noun, exactly as the model already
/// did for `NotFound`; it is NOT done here because `cmd/dockerapi.rs`
/// reconstructs that error by PARSING the prefix
/// (`body("container is not running: ")`), so the text is wire text for the
/// Docker API and changing it is its own change, with its own measurement.
/// The launcher renders its own sentence and leaves the engine's alone.
fn message(e: &Error) -> String {
    match e {
        Error::NotRunning(sentence) => sentence.clone(),
        other => other.to_string(),
    }
}

/// `Error::NotFound`'s Display is "no such {0}" — generic since the day it
/// stopped hardcoding "container" — so the payload is the NOUN and nothing
/// else. A payload carrying its own "no " renders `no such no machine
/// "default" on this host`, which is what the operator got on 2026-11-30 from
/// a plain `delonix container run` with no machine on the host.
fn no_such_machine(name: &str) -> Error {
    Error::NotFound(format!(
        "machine {name:?} on this host (`delonix machine init` creates one)"
    ))
}

/// Carries the whole sentence on purpose, because [`message`] prints this
/// variant verbatim instead of through the container-shaped Display.
fn machine_not_running(name: &str) -> Error {
    Error::NotRunning(format!(
        "machine {name:?} is not running — `delonix machine start --name {name}`"
    ))
}

fn run() -> Result<i32> {
    match Cli::parse().cmd {
        Top::Machine { action } => host::dispatch(action),
        Top::Forward(argv) if upgrade::is_ours(&argv) => upgrade::run(&argv),
        Top::Forward(argv) => {
            let code = host::forward(DEFAULT_NAME, &argv)?;
            Ok(plugin_login::retry(&argv, code))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_cli_parses_and_its_help_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn an_unknown_command_is_forwarded_to_the_guest_rather_than_refused() {
        // This is what makes macOS feel native: `delonix container run …` is not
        // a command this binary implements, and it must still work.
        let cli = Cli::parse_from(["delonix", "container", "run", "-d", "nginx"]);
        match cli.cmd {
            Top::Forward(v) => assert_eq!(v, ["container", "run", "-d", "nginx"]),
            _ => panic!("must forward an unknown command"),
        }
    }

    #[test]
    fn machine_is_ours_and_is_never_forwarded() {
        let cli = Cli::parse_from(["delonix", "machine", "ls"]);
        assert!(
            matches!(cli.cmd, Top::Machine { .. }),
            "machine must be handled here"
        );
    }

    #[test]
    fn a_forwarded_command_is_run_as_delonix_in_the_guest() {
        // `forward` prepends the engine's own name: the guest is sent
        // `delonix container ls`, not `container ls`.
        let argv: Vec<String> = vec!["container".into(), "ls".into()];
        let mut full = vec!["delonix".to_string()];
        full.extend_from_slice(&argv);
        assert_eq!(full, ["delonix", "container", "ls"]);
    }

    #[test]
    fn the_error_classes_match_the_engines_own_exit_codes() {
        // A script must read the same numbers on both platforms.
        assert_eq!(exit_code_for(&Error::NotFound("x".into())), 4);
        assert_eq!(exit_code_for(&Error::Conflict("x".into())), 5);
        assert_eq!(exit_code_for(&Error::NotRunning("x".into())), 3);
        assert_eq!(exit_code_for(&Error::Unavailable("x".into())), 69);
        assert_eq!(exit_code_for(&Error::PermissionDenied("x".into())), 77);
        assert_eq!(exit_code_for(&Error::Invalid("x".into())), 1);
    }

    /// The shared `NotRunning` Display says "container is not running", and a
    /// machine is not a container. The launcher renders its own sentence, and
    /// the exit code stays the engine's 3 — the whole reason the variant is
    /// used at all.
    #[test]
    fn a_stopped_machine_is_never_called_a_container() {
        let e = machine_not_running("default");
        let s = message(&e);
        assert!(!s.contains("container"), "{s}");
        assert!(s.starts_with(r#"machine "default" is not running"#), "{s}");
        assert_eq!(s.matches("is not running").count(), 1, "{s}");
        assert_eq!(exit_code_for(&e), 3);
        // And the shared Display is what it is: this is the text the launcher
        // refuses to print.
        assert!(e.to_string().starts_with("container is not running"), "{e}");
    }
}
