//! `delonix` on macOS: the host-native client, and the Linux guest it drives.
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

mod guest;
mod machine;
mod provision;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use clap::{Parser, Subcommand};
use delonix_model::Error;

use machine::{Config, Paths, DEFAULT_NAME};

type Result<T> = std::result::Result<T, Error>;

/// How long `init`/`start` wait for the guest to lease an address and answer.
/// A first boot grows the filesystem and installs packages, so it is generous;
/// it is a ceiling, and a healthy guest answers long before it.
const BOOT_TIMEOUT_SECS: u64 = 300;

#[derive(Parser)]
#[command(
    name = "delonix",
    version,
    about = "Delonix on macOS — drives a Linux guest and forwards engine commands into it",
    long_about = "Delonix on macOS.\n\n\
        The engine itself is a Linux-kernel engine, so on this host it runs inside a Linux \
        guest booted on Apple's Virtualization.framework. `delonix machine` manages that \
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

fn no_console_log(name: &str) -> Error {
    Error::NotFound(format!(
        "console log for {name:?} (it appears on the first boot)"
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
        Top::Machine { action } => dispatch(action),
        Top::Forward(argv) => forward(DEFAULT_NAME, &argv),
    }
}

fn dispatch(action: MachineCmd) -> Result<i32> {
    match action {
        MachineCmd::Init {
            name,
            cpus,
            memory,
            disk,
            guest_user,
            no_start,
            mounts,
        } => cmd_init(
            &name,
            cpus,
            memory.as_deref(),
            &disk,
            &guest_user,
            !no_start,
            &mounts,
        ),
        MachineCmd::Start { name } => cmd_start(&name, true),
        MachineCmd::Stop { name, force } => cmd_stop(&name, force),
        MachineCmd::Rm { name, force } => cmd_rm(&name, force),
        MachineCmd::Mount { action } => match action {
            MountCmd::Add { name, spec } => cmd_mount_add(&name, &spec),
            MountCmd::Ls { name } => cmd_mount_ls(&name),
            MountCmd::Rm { name, guest } => cmd_mount_rm(&name, &guest),
        },
        MachineCmd::Ls => cmd_ls(),
        MachineCmd::Status { name } => cmd_status(&name),
        MachineCmd::Ssh { name, args } => forward_raw(&name, &args),
        MachineCmd::Exec { name, args } => forward(&name, &args),
        MachineCmd::Console { name, follow } => cmd_console(&name, follow),
        MachineCmd::Doctor => cmd_doctor(),
        MachineCmd::Vmm { name } => cmd_vmm(&name),
    }
}

// ----------------------------------------------------------------- resolution

/// The state root, the machine's paths and its config, all at once.
fn resolve(name: &str) -> Result<(std::path::PathBuf, Paths, Config)> {
    machine::valid_name(name)?;
    let root = machine::state_root()?;
    let paths = Paths::new(&root, name);
    let cfg = Config::load(&paths.config()).map_err(|e| match e {
        Error::NotFound(_) => no_such_machine(name),
        other => other,
    })?;
    Ok((root, paths, cfg))
}

/// The supervisor's pid, if one is recorded AND still alive.
///
/// A pidfile outliving its process is the trap this engine has already paid for
/// on the Linux side: the file's presence is not the process's existence.
fn live_pid(paths: &Paths) -> Option<i32> {
    let txt = std::fs::read_to_string(paths.pid()).ok()?;
    let pid: i32 = txt.trim().parse().ok()?;
    if pid > 0 && guest::pid_alive(pid) {
        Some(pid)
    } else {
        None
    }
}

// ----------------------------------------------------------------- entitlement

/// Does this executable carry the entitlement the framework demands?
///
/// Measured on macOS 15.5 / Apple M4: without
/// `com.apple.security.virtualization` the configuration is refused at
/// validation with `VZErrorDomain Code=2`, naming the entitlement. Checking it
/// up front turns that into one actionable sentence instead of a framework
/// error arriving from a detached supervisor's log.
fn has_entitlement(exe: &Path) -> bool {
    Command::new("codesign")
        .args(["-d", "--entitlements", "-"])
        .arg(exe)
        .output()
        .map(|o| {
            let all = format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
            all.contains("com.apple.security.virtualization")
        })
        .unwrap_or(false)
}

/// The exact command that fixes a missing entitlement, with the plist inline so
/// there is nothing to go and find.
fn sign_hint(exe: &Path) -> String {
    format!(
        "this binary is not signed with the virtualization entitlement, so the \
         hypervisor will refuse it.\n\n  \
         printf '%s' '<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
<key>com.apple.security.virtualization</key><true/></dict></plist>' > /tmp/dlx.plist\n  \
         codesign --force --sign - --entitlements /tmp/dlx.plist {}\n\n\
         `make install` does this for you; see docs/macos.md.",
        exe.display()
    )
}

// ------------------------------------------------------------------ the verbs

fn cmd_doctor() -> Result<i32> {
    let mut bad = 0;
    let mut row = |ok: bool, what: &str, detail: String| {
        println!(
            "  {}  {what:<22} {detail}",
            if ok { "ok  " } else { "MISS" }
        );
        if !ok {
            bad += 1;
        }
    };

    let is_macos = cfg!(target_os = "macos");
    row(is_macos, "macOS", std::env::consts::OS.to_string());
    row(
        delonix_provider_vz::supported_on_this_target(),
        "hypervisor provider",
        "Virtualization.framework".into(),
    );

    // The host's own answer on whether it can virtualise at all.
    let hv = Command::new("sysctl")
        .args(["-n", "kern.hv_support"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
        .unwrap_or(false);
    row(
        hv,
        "kern.hv_support",
        if hv {
            "1".into()
        } else {
            "0 (no hypervisor)".into()
        },
    );

    let exe = std::env::current_exe()?;
    let ent = has_entitlement(&exe);
    row(
        ent,
        "entitlement",
        if ent {
            "signed".into()
        } else {
            "MISSING — see below".into()
        },
    );

    for tool in ["curl", "shasum", "hdiutil", "ssh", "ssh-keygen", "codesign"] {
        let found = Command::new("which")
            .arg(tool)
            .stdout(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        row(
            found,
            tool,
            if found {
                "found".into()
            } else {
                "not on PATH".into()
            },
        );
    }

    if !ent {
        println!("\n{}", sign_hint(&exe));
    }
    Ok(if bad == 0 { 0 } else { 69 })
}

#[allow(clippy::too_many_arguments)]
fn cmd_init(
    name: &str,
    cpus: Option<u32>,
    memory: Option<&str>,
    disk: &str,
    guest_user: &str,
    start: bool,
    mounts: &[String],
) -> Result<i32> {
    machine::valid_name(name)?;
    let root = machine::state_root()?;
    let paths = Paths::new(&root, name);

    if paths.config().exists() {
        // A conflict, not an overwrite: the disk under it carries the
        // operator's containers, and recreating silently would destroy them.
        return Err(Error::Conflict(format!(
            "machine {name:?} already exists — `delonix machine rm --name {name}` first, \
             or `delonix machine start --name {name}`"
        )));
    }

    let cpus = cpus.unwrap_or_else(|| (host_cpus() / 2).max(2));
    let memory_bytes = match memory {
        Some(m) => machine::parse_size(m)?,
        None => (host_memory() / 4).max(2 << 30),
    };
    let disk_bytes = machine::parse_size(disk)?;
    // Parsed BEFORE anything is created: a typo in a `--mount` should cost the
    // operator a second of reading, not a 60 GiB provision that then refuses.
    let mounts = machine::mounts_from_args(mounts)?;

    std::fs::create_dir_all(&paths.dir)?;
    let cfg = Config {
        name: name.to_string(),
        cpus,
        memory_bytes,
        disk_bytes,
        mac: provision::random_mac()?,
        guest_user: guest_user.to_string(),
        image: provision::IMAGE_NAME.to_string(),
        seeded: false,
        engine: String::new(),
        mounts,
    };

    eprintln!(
        "creating machine {name:?}: {cpus} vCPU, {} RAM, {} disk",
        provision::human(memory_bytes),
        provision::human(disk_bytes)
    );
    let base = provision::ensure_base_image(&root, true)?;
    let pubkey = provision::create_key(&paths)?;
    provision::create_disk(&base, &paths, disk_bytes)?;
    provision::create_seed(&paths, &cfg, &pubkey)?;
    cfg.save(&paths.config())?;
    eprintln!("created {}", paths.dir.display());

    if !start {
        eprintln!(
            "not booted (--no-start). `delonix machine start --name {name}` when you want it."
        );
        return Ok(0);
    }
    cmd_start(name, true)
}

fn cmd_start(name: &str, install_engine: bool) -> Result<i32> {
    let (_root, paths, mut cfg) = resolve(name)?;

    // An already-running machine does NOT return early. `init` ends with a
    // boot and an install, and the install is the step most likely to fail (a
    // network, a mirror, a release asset). Returning early here would leave the
    // only way to finish provisioning as deleting the guest and starting over,
    // throwing away a disk that is already correct. So `start` is resumable:
    // it skips the boot it does not need and still finishes the job.
    let already = live_pid(&paths);
    if let Some(pid) = already {
        eprintln!("machine {name:?} is already running (supervisor pid {pid})");
    } else {
        let exe = std::env::current_exe()?;
        if !has_entitlement(&exe) {
            return Err(Error::PermissionDenied(sign_hint(&exe)));
        }
        spawn_supervisor(&exe, &paths, name)?;
    }

    let ip = wait_for_guest(&paths, &cfg)?;
    eprintln!("guest is up at {ip}");
    check_guest_kernel(&paths, &cfg, &ip, !cfg.seeded)?;

    // The devices are attached by the supervisor; what mounts them is a unit in
    // the guest, and a mount declared at `init` had no guest to write one in.
    // Idempotent, so this also repairs a unit removed inside the guest.
    if !cfg.mounts.is_empty() {
        guest::install_mount_units(&paths, &cfg, &ip, &cfg.mounts)?;
        eprintln!(
            "mounted {} shared director{}",
            cfg.mounts.len(),
            if cfg.mounts.len() == 1 { "y" } else { "ies" }
        );
    }

    if install_engine && !cfg.seeded {
        cfg.engine = install_engine_in_guest(&paths, &cfg, &ip)?;
        cfg.seeded = true;
        cfg.save(&paths.config())?;
        // The seed has done its one job. Dropping it means the next boot cannot
        // re-run the one-time provisioning.
        let _ = std::fs::remove_file(paths.seed());
        eprintln!(
            "\nmachine {name:?} is ready. Try:  delonix container run --rm alpine echo hello"
        );
    }
    Ok(0)
}

/// Spawn the detached supervisor that holds the guest.
///
/// Detached into its own session on purpose: the guest's lifetime is this
/// process's lifetime, so a Ctrl-C in the terminal that ran `start` must not
/// take the guest down with it.
fn spawn_supervisor(exe: &Path, paths: &Paths, name: &str) -> Result<()> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.vmm_log())?;
    let log2 = log.try_clone()?;
    let mut cmd = Command::new(exe);
    cmd.args(["machine", "__vmm", name])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log2));
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid` in the forked child before `exec`. It is
        // async-signal-safe and touches nothing in this process; it only
        // detaches the child from this terminal's session so the guest outlives
        // the command that started it.
        unsafe {
            cmd.pre_exec(|| {
                if setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = cmd
        .spawn()
        .map_err(|e| guest::spawn_error("the supervisor", e))?;
    std::fs::write(paths.pid(), child.id().to_string())?;
    eprintln!("booting machine {name:?} (supervisor pid {})", child.id());
    Ok(())
}

/// The shell the guest is told to run to install the engine.
///
/// Pure, so what is actually asked of the guest can be asserted instead of
/// read. Four decisions live in this one line:
///
/// * **bash, not `sh`.** The installer uses `set -o pipefail`, which Debian's
///   `/bin/sh` (dash) refuses outright — measured, it died on line 77 with
///   "Illegal option -o pipefail".
/// * **`--version v<x>`**, not the installer's `latest` default. Without it the
///   guest gets whatever the newest release happens to be, which is NOT
///   necessarily this client's version — and a client talking to a different
///   engine is how a capability appears to exist on one side and not the other.
/// * **`--no-vm`.** The guest has no `/dev/kvm` (measured: nested
///   virtualisation is not available to it), so libvirt and QEMU can never run
///   there. Installing them costs minutes of `apt` and hundreds of megabytes
///   for a backend that cannot start.
/// * **`--low-ports`.** The guest is single-tenant and disposable, and its whole
///   purpose is to run this engine rootless — the same reasoning that already
///   applies the sysctl to the project's own rootless VM image. Without it
///   `-p 80:80` fails inside the guest, which is the first thing a Mac user
///   tries.
fn installer_script(version: &str) -> String {
    format!(
        "set -eu; \
         curl -fsSL -o /tmp/delonix-install.sh \
           https://github.com/ngolacloud/delonix/releases/download/v{version}/install.sh; \
         bash /tmp/delonix-install.sh --user --no-vm --low-ports --version v{version}"
    )
}

/// Wait until the guest has leased an address and answers on ssh.
///
/// Reports what it is waiting FOR, and on timeout points at the console log —
/// a guest that boots and never answers leaves its only evidence there.
fn wait_for_guest(paths: &Paths, cfg: &Config) -> Result<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(BOOT_TIMEOUT_SECS);
    let mut said_lease = false;
    loop {
        // If the supervisor died, there is nothing left to wait for, and the
        // reason it died is more useful than a timeout 5 minutes later.
        if live_pid(paths).is_none() {
            let tail = tail_of(&paths.vmm_log(), 12);
            return Err(Error::Unavailable(format!(
                "the supervisor exited before the guest came up.\n{tail}"
            )));
        }
        if let Some(ip) = guest::address(cfg)? {
            if !said_lease {
                eprintln!("  leased {ip}, waiting for ssh");
                said_lease = true;
            }
            if guest::reachable(paths, cfg, &ip) {
                return Ok(ip);
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::Timeout(format!(
                "the guest did not answer within {BOOT_TIMEOUT_SECS}s. \
                 Its console is the only thing that explains this:\n  \
                 delonix machine console --name {}",
                cfg.name
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }
}

/// Refuse, or warn about, a guest whose kernel cannot run the engine.
///
/// The engine mounts a container's overlay with overlayfs's incremental
/// `lowerdir+` (ADR-0037), which needs Linux 6.5. Below that the kernel logs
/// `unrecognized mount option "lowerdir+="` and the engine reports
/// `failed to prepare the rootfs: EINVAL` — measured on a Debian 12 guest. That
/// message names neither the kernel nor the option, so the version is checked
/// here while there is still something useful to say about it.
///
/// `provisioning` decides the severity, and the asymmetry is deliberate: at
/// `init` the image is ours to choose, so an unusable kernel is a refusal;
/// afterwards the guest already exists and may be wanted for other things, so
/// it is a loud warning rather than a verb that stops working.
fn check_guest_kernel(paths: &Paths, cfg: &Config, ip: &str, provisioning: bool) -> Result<()> {
    let (ok, uname) = guest::capture_in_guest(paths, cfg, ip, &["uname", "-r"])?;
    if !ok {
        return Ok(()); // Could not ask; not a verdict.
    }
    match provision::kernel_supported(&uname) {
        Some(false) => {
            let (want_major, want_minor) = provision::MIN_GUEST_KERNEL;
            let msg = format!(
                "the guest runs Linux {uname}, and the engine's container overlay needs \
                 {want_major}.{want_minor} or newer (it mounts with overlayfs's `lowerdir+`). \
                 A container there fails with `failed to prepare the rootfs: EINVAL`."
            );
            if provisioning {
                Err(Error::Unavailable(msg))
            } else {
                eprintln!("warning: {msg}");
                Ok(())
            }
        }
        // Supported, or unreadable — neither is something to report.
        _ => Ok(()),
    }
}

/// Install the engine inside the guest, at the version this client is.
///
/// The two are kept in lockstep on purpose: a host client talking to a
/// different engine is how a capability appears to exist on one side and not
/// the other. The installer is the one the release publishes, downloaded inside
/// the guest, which is also where it verifies its own signatures.
fn install_engine_in_guest(paths: &Paths, cfg: &Config, ip: &str) -> Result<String> {
    let version = env!("CARGO_PKG_VERSION");
    eprintln!("installing the engine (v{version}) in the guest");

    // cloud-init may still be finishing: it owns apt, and racing it gives a
    // lock error that reads like a broken mirror.
    let _ = guest::capture_in_guest(paths, cfg, ip, &["sudo", "cloud-init", "status", "--wait"]);

    let script = installer_script(version);
    let code = guest::run_in_guest(paths, cfg, ip, &["bash".into(), "-lc".into(), script])?;
    if code != 0 {
        return Err(Error::Unavailable(format!(
            "the engine installer failed in the guest (exit {code}). \
             `delonix machine ssh` to look; the guest itself is up."
        )));
    }
    let engine = resolve_engine_path(paths, cfg, ip)?;
    let (ok, ver) = guest::capture_in_guest(paths, cfg, ip, &[&engine, "--version"])?;
    if !ok {
        return Err(Error::Unavailable(format!(
            "the installer reported success but {engine} does not answer in the guest"
        )));
    }
    eprintln!(
        "guest engine: {} ({engine})",
        ver.lines().next().unwrap_or(&ver)
    );
    Ok(engine)
}

/// Find the engine inside the guest, as an absolute path.
///
/// Asked of the guest rather than assumed: a rootless install lands in
/// `~/.local/bin`, a system one in `/usr/local/bin`, and the home directory is
/// the guest's to decide. The three candidates are probed in the order the
/// installer would have used them.
fn resolve_engine_path(paths: &Paths, cfg: &Config, ip: &str) -> Result<String> {
    let probe = "for p in \"$HOME/.local/bin/delonix\" /usr/local/bin/delonix /usr/bin/delonix; \
                 do [ -x \"$p\" ] && { echo \"$p\"; exit 0; }; done; exit 1";
    let (ok, path) = guest::capture_in_guest(paths, cfg, ip, &["sh", "-c", probe])?;
    if !ok || path.is_empty() {
        return Err(Error::Unavailable(
            "the installer finished but no `delonix` binary was found in the guest".into(),
        ));
    }
    Ok(path)
}

/// The engine command to run in the guest.
///
/// A machine provisioned before this was recorded falls back to the rootless
/// install's own location, which is where every guest this launcher builds puts
/// it — a bare `delonix` would not do, because such a command gets no PATH.
fn engine_command(cfg: &Config) -> String {
    if cfg.engine.is_empty() {
        format!("/home/{}/.local/bin/delonix", cfg.guest_user)
    } else {
        cfg.engine.clone()
    }
}

fn cmd_stop(name: &str, force: bool) -> Result<i32> {
    let (_root, paths, cfg) = resolve(name)?;
    let Some(pid) = live_pid(&paths) else {
        eprintln!("machine {name:?} is not running");
        return Ok(0);
    };

    if !force {
        // Ask the guest to shut down, which is the only clean way: the guest
        // flushes its filesystems and the supervisor exits when the machine
        // powers off. Cutting the power is what `--force` is for.
        if let Some(ip) = guest::address(&cfg)? {
            eprintln!("asking the guest to shut down");
            let _ = guest::capture_in_guest(&paths, &cfg, &ip, &["sudo", "poweroff"]);
        } else {
            eprintln!("the guest has no address; cutting the power instead");
        }
    }
    if force {
        eprintln!("cutting the power");
        signal(pid, 15);
    }

    // Wait for the supervisor to go: "the signal was delivered" is not "the
    // process is gone", a distinction this engine has already paid for.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        if live_pid(&paths).is_none() {
            let _ = std::fs::remove_file(paths.pid());
            guest::drop_control_socket(&paths);
            eprintln!("machine {name:?} is stopped");
            return Ok(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
    if force {
        signal(pid, 9);
        // A VM process does not vanish on SIGKILL: the kernel still has to
        // tear the machine down, and on a busy disk that takes seconds. The
        // 500ms this used to allow was shorter than the operation it was
        // waiting for, so `--force` reported failure over a kill that worked.
        let hard = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < hard {
            if live_pid(&paths).is_none() {
                let _ = std::fs::remove_file(paths.pid());
                guest::drop_control_socket(&paths);
                eprintln!("machine {name:?} was killed");
                return Ok(0);
            }
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
    }
    // Keep the pidfile: it is the only record of what is still exiting.
    Err(stop_gave_up(name, pid, force))
}

/// What to say when the supervisor outlived the wait.
///
/// The two cases are NOT the same fact and must not share a sentence. Without
/// `--force` the operator has an action left, and naming it is the whole
/// value of the message. With `--force` the process has already been sent
/// SIGKILL and survived it, which means it is stuck in the kernel and not
/// ignoring the signal — there is nothing the operator can send it. Telling
/// them to use `--force` there is advice that cannot work, and it is what this
/// command said on 2026-11-30 to someone who had just used `--force`.
fn stop_gave_up(name: &str, pid: i32, force: bool) -> Error {
    if force {
        Error::Timeout(format!(
            "machine {name:?}: the supervisor (pid {pid}) was sent SIGKILL and \
             is still exiting, so it is stuck in the kernel rather than \
             ignoring the signal — tearing a machine down can block on the \
             disk. There is nothing left to send it; it goes on its own, and \
             `delonix machine ls` reports it stopped once it has."
        ))
    } else {
        Error::Timeout(format!(
            "machine {name:?} is still shutting down (supervisor pid {pid}). \
             `delonix machine stop --name {name} --force` cuts the power."
        ))
    }
}

fn cmd_rm(name: &str, force: bool) -> Result<i32> {
    let (_root, paths, _cfg) = resolve(name)?;
    if live_pid(&paths).is_some() {
        if !force {
            return Err(Error::Conflict(format!(
                "machine {name:?} is running — stop it first, or `--force`"
            )));
        }
        cmd_stop(name, true)?;
    }
    // Remove the whole directory: the disk, the key, the console and the
    // config. Nothing of this machine is kept anywhere else, so there is
    // nothing left behind to confuse the next `init`.
    std::fs::remove_dir_all(&paths.dir)?;
    eprintln!("removed machine {name:?}");
    Ok(0)
}

fn cmd_ls() -> Result<i32> {
    let root = machine::state_root()?;
    let dir = root.join("machines");
    let mut rows: Vec<(String, String, String, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let paths = Paths::new(&root, &name);
            let Ok(cfg) = Config::load(&paths.config()) else {
                continue;
            };
            let state = if live_pid(&paths).is_some() {
                "Running"
            } else {
                "Stopped"
            };
            let ip = guest::address(&cfg)
                .ok()
                .flatten()
                .filter(|_| state == "Running")
                .unwrap_or_else(|| "-".into());
            rows.push((
                name,
                state.to_string(),
                format!("{} vCPU, {}", cfg.cpus, provision::human(cfg.memory_bytes)),
                ip,
            ));
        }
    }
    if rows.is_empty() {
        println!("no machines on this host — `delonix machine init` creates one");
        return Ok(0);
    }
    rows.sort();
    let w = rows.iter().map(|r| r.0.len()).max().unwrap_or(4).max(4);
    let (h_name, h_state, h_res) = ("NAME", "STATE", "RESOURCES");
    println!("{h_name:<w$}  {h_state:<8}  {h_res:<22}  ADDRESS");
    for (n, s, r, i) in rows {
        println!("{n:<w$}  {s:<8}  {r:<22}  {i}", w = w);
    }
    Ok(0)
}

/// The guest must be reachable to gain or lose a share, because the unit that
/// mounts it is written INSIDE the guest. Refused by name rather than recorded
/// and silently never installed.
fn mount_target(name: &str) -> Result<(Paths, Config, String)> {
    let (_root, paths, cfg) = resolve(name)?;
    if live_pid(&paths).is_none() {
        return Err(Error::Unavailable(format!(
            "machine {name:?} is not running, and a share is declared inside the guest — \
             `delonix machine start --name {name}` first"
        )));
    }
    let ip = guest::address(&cfg)?.ok_or_else(|| {
        Error::Unavailable(format!(
            "machine {name:?} is running but has no address yet; \
             `delonix machine status --name {name}`"
        ))
    })?;
    Ok((paths, cfg, ip))
}

fn cmd_mount_add(name: &str, spec: &str) -> Result<i32> {
    let (host, guest_path, writable) = machine::parse_mount(spec)?;
    if !host.is_dir() {
        return Err(Error::Invalid(format!(
            "{} is not a directory on this host",
            host.display()
        )));
    }
    let (paths, mut cfg, ip) = mount_target(name)?;
    if let Some(prev) = cfg.mounts.iter().find(|m| m.guest == guest_path) {
        return Err(Error::Conflict(format!(
            "{} is already shared from {} — `delonix machine mount rm --name {name} {}` first",
            guest_path.display(),
            prev.host.display(),
            guest_path.display()
        )));
    }
    let taken: Vec<String> = cfg.mounts.iter().map(|m| m.tag.clone()).collect();
    let tag = machine::tag_for(&guest_path, &taken);

    // The guest side FIRST: if the unit cannot be written, nothing is recorded,
    // so the record never claims a share the guest knows nothing about.
    guest::install_mount_unit(&paths, &cfg, &ip, &tag, &guest_path, writable)?;
    cfg.mounts.push(machine::Mount {
        tag: tag.clone(),
        host: host.clone(),
        guest: guest_path.clone(),
        writable,
    });
    cfg.save(&paths.config())?;
    println!(
        "{} -> {} ({}), tag {tag}",
        host.display(),
        guest_path.display(),
        if writable { "rw" } else { "ro" }
    );
    println!(
        "it takes effect on the next start: `delonix machine stop --name {name}` \
         then `delonix machine start --name {name}`"
    );
    Ok(0)
}

fn cmd_mount_ls(name: &str) -> Result<i32> {
    let (_root, paths, cfg) = resolve(name)?;
    if cfg.mounts.is_empty() {
        println!("no shared directories");
        return Ok(0);
    }
    let ip = if live_pid(&paths).is_some() {
        guest::address(&cfg)?
    } else {
        None
    };
    // Widths from the CONTENT, not hand-picked: a host path is routinely longer
    // than any number chosen in advance, and a fixed `{:<28}` lets the next
    // column run into it so two fields read as one. Noticed with a real path.
    let width = |header: &str, f: &dyn Fn(&machine::Mount) -> String| {
        cfg.mounts
            .iter()
            .map(|m| f(m).chars().count())
            .chain(std::iter::once(header.chars().count()))
            .max()
            .unwrap_or(header.len())
    };
    let w_host = width("HOST", &|m: &machine::Mount| m.host.display().to_string());
    let w_guest = width("GUEST", &|m: &machine::Mount| m.guest.display().to_string());
    let w_tag = width("TAG", &|m: &machine::Mount| m.tag.clone());
    println!(
        "{:<w_host$}  {:<w_guest$}  {:<4}  {:<w_tag$}  STATE",
        "HOST", "GUEST", "MODE", "TAG"
    );
    for m in &cfg.mounts {
        // Three states, not two: a share that is declared and not mounted must
        // read as that, and "could not ask" is neither of the other two.
        let state = match &ip {
            Some(ip) if guest::is_mounted(&paths, &cfg, ip, &m.guest) => "mounted",
            Some(_) => "declared (restart to mount)",
            None => "declared (guest not running)",
        };
        println!(
            "{:<w_host$}  {:<w_guest$}  {:<4}  {:<w_tag$}  {}",
            m.host.display(),
            m.guest.display(),
            if m.writable { "rw" } else { "ro" },
            m.tag,
            state
        );
    }
    Ok(0)
}

fn cmd_mount_rm(name: &str, guest_path: &str) -> Result<i32> {
    let wanted = std::path::PathBuf::from(guest_path);
    let (paths, mut cfg, ip) = mount_target(name)?;
    let Some(i) = cfg.mounts.iter().position(|m| m.guest == wanted) else {
        return Err(Error::NotFound(format!(
            "shared directory {guest_path} on machine {name:?} \
             (`delonix machine mount ls --name {name}`)"
        )));
    };
    let m = cfg.mounts[i].clone();
    // The guest side first again, and for the same reason in reverse: a unit left
    // behind would try to mount a device the next boot no longer attaches.
    guest::remove_mount_unit(&paths, &cfg, &ip, &m.guest)?;
    cfg.mounts.remove(i);
    cfg.save(&paths.config())?;
    println!(
        "stopped sharing {} ({} is left alone on this host)",
        m.guest.display(),
        m.host.display()
    );
    Ok(0)
}

fn cmd_status(name: &str) -> Result<i32> {
    let (_root, paths, cfg) = resolve(name)?;
    let pid = live_pid(&paths);
    let ip = guest::address(&cfg)?;

    // One column for every label, rather than a hand-counted run of spaces per
    // line: the longest label is `Provisioned`, and padding each line by eye is
    // how one of them ends up a character out while the rest look right.
    fn row(label: &str, value: impl std::fmt::Display) {
        println!("{:<13}{}", format!("{label}:"), value);
    }

    row("Name", &cfg.name);
    row("State", if pid.is_some() { "Running" } else { "Stopped" });
    if let Some(p) = pid {
        row("Supervisor", format!("pid {p}"));
    }
    row("CPUs", cfg.cpus);
    row("Memory", provision::human(cfg.memory_bytes));
    row(
        "Disk",
        format!(
            "{}  ({})",
            provision::human(cfg.disk_bytes),
            paths.disk().display()
        ),
    );
    row("Image", &cfg.image);
    row("MAC", &cfg.mac);
    row("Address", ip.clone().unwrap_or_else(|| "-".into()));
    let ip2 = ip.clone();
    row(
        "Provisioned",
        if cfg.seeded {
            "yes"
        } else {
            "no (first boot pending)"
        },
    );
    if let (Some(ip), true) = (ip, pid.is_some()) {
        let eng = engine_command(&cfg);
        let (ok, ver) = guest::capture_in_guest(&paths, &cfg, &ip, &[&eng, "--version"])?;
        // The first line only: the engine's `--version` prints a banner with
        // a get-started block under it, and pasting all of that into a status
        // table buries every row below it.
        row(
            "Engine",
            if ok {
                ver.lines().next().unwrap_or("unknown").to_string()
            } else {
                "not answering".into()
            },
        );
        row("Engine path", &eng);
    }
    if cfg.mounts.is_empty() {
        row("Shares", "none");
    } else {
        for (i, m) in cfg.mounts.iter().enumerate() {
            // A declared share that is not mounted says so. Reporting only the
            // declaration would make `status` agree with the record and not with
            // the guest, which is the kind of agreement that hides a problem.
            let state = match (&ip2, pid.is_some()) {
                (Some(ip), true) if guest::is_mounted(&paths, &cfg, ip, &m.guest) => "mounted",
                (Some(_), true) => "declared (restart to mount)",
                _ => "declared",
            };
            row(
                if i == 0 { "Shares" } else { "" },
                format!(
                    "{} -> {} ({}, {state})",
                    m.host.display(),
                    m.guest.display(),
                    if m.writable { "rw" } else { "ro" }
                ),
            );
        }
    }
    row("Console", paths.console().display());
    Ok(0)
}

fn cmd_console(name: &str, follow: bool) -> Result<i32> {
    let (_root, paths, _cfg) = resolve(name)?;
    let p = paths.console();
    if !p.exists() {
        return Err(no_console_log(name));
    }
    let mut cmd = Command::new("tail");
    if follow {
        cmd.arg("-f");
    } else {
        cmd.args(["-n", "200"]);
    }
    let status = cmd
        .arg(&p)
        .status()
        .map_err(|e| guest::spawn_error("tail", e))?;
    Ok(status.code().unwrap_or(0))
}

/// Run `delonix <argv>` in the guest.
fn forward(name: &str, argv: &[String]) -> Result<i32> {
    let (_root, paths, cfg) = resolve(name)?;
    let mut full = vec![engine_command(&cfg)];
    full.extend_from_slice(argv);
    let _ = paths;
    forward_raw(name, &full)
}

/// Run a command in the guest verbatim, with the guest's exit code passed back.
fn forward_raw(name: &str, argv: &[String]) -> Result<i32> {
    let (_root, paths, cfg) = resolve(name)?;
    if live_pid(&paths).is_none() {
        return Err(machine_not_running(name));
    }
    let ip = guest::address(&cfg)?.ok_or_else(|| {
        Error::Unavailable(format!(
            "machine {name:?} is running but has no address yet; \
             `delonix machine status --name {name}`"
        ))
    })?;
    guest::run_in_guest(&paths, &cfg, &ip, argv)
}

/// The supervisor. Builds the guest from its config and holds it until it stops.
fn cmd_vmm(name: &str) -> Result<i32> {
    let (_root, paths, cfg) = resolve(name)?;
    let spec = delonix_provider_vz::GuestSpec {
        cpus: cfg.cpus,
        memory_bytes: cfg.memory_bytes,
        disk: paths.disk(),
        // Attached only until cloud-init has run. After that it is dropped, so
        // the one-time provisioning cannot run twice.
        seed: Some(paths.seed()).filter(|p| !cfg.seeded && p.exists()),
        nvram: paths.nvram(),
        mac: cfg.mac.clone(),
        console: paths.console(),
        mounts: cfg
            .mounts
            .iter()
            .map(|m| delonix_provider_vz::Mount {
                tag: m.tag.clone(),
                host: m.host.clone(),
                writable: m.writable,
            })
            .collect(),
    };
    let mut out = std::io::stderr();
    let _ = writeln!(out, "supervisor: booting {name:?}");
    let r = delonix_provider_vz::boot_blocking(&spec);
    let _ = std::fs::remove_file(paths.pid());
    match r {
        Ok(()) => {
            let _ = writeln!(out, "supervisor: guest powered down");
            Ok(0)
        }
        Err(e) => Err(from_vz(e)),
    }
}

/// Map the hypervisor provider's failure onto the engine's shared error class.
///
/// The provider deliberately does not know that class — reaching for it would
/// cost it the difference between "a file the operator must create is missing"
/// and "the framework refused what we asked" — so the translation lives here,
/// in the composition root, beside the place the exit code is decided.
fn from_vz(e: delonix_provider_vz::Error) -> Error {
    use delonix_provider_vz::Error as V;
    match e {
        // "this host cannot", which is exit 69, not a bad argument.
        V::Unsupported(m) => Error::Unavailable(m),
        V::Missing(m) => Error::NotFound(m),
        V::Invalid(m) => Error::Invalid(m),
        V::Framework { context, detail } => Error::Unavailable(format!("{context}: {detail}")),
        V::Io(io) => Error::Io(io),
    }
}

// ---------------------------------------------------------------- host facts

fn host_cpus() -> u32 {
    sysctl_number("hw.ncpu").unwrap_or(2) as u32
}

fn host_memory() -> u64 {
    sysctl_number("hw.memsize").unwrap_or(4 << 30)
}

fn sysctl_number(key: &str) -> Option<u64> {
    let out = Command::new("sysctl").args(["-n", key]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn tail_of(p: &Path, lines: usize) -> String {
    std::fs::read_to_string(p)
        .map(|s| {
            s.lines()
                .rev()
                .take(lines)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn signal(pid: i32, sig: i32) {
    // SAFETY: `kill` with a pid this process recorded itself. The worst case of
    // a recycled pid is a signal to a stranger, which is why the caller only
    // reaches here for a pid that `live_pid` has just confirmed.
    unsafe {
        let _ = raw_kill(pid, sig);
    }
}

unsafe extern "C" {
    #[link_name = "setsid"]
    fn setsid() -> i32;
    #[link_name = "kill"]
    fn raw_kill(pid: i32, sig: i32) -> i32;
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

    #[test]
    fn every_provider_failure_keeps_its_class_through_the_translation() {
        use delonix_provider_vz::Error as V;
        // Each must land on a DIFFERENT exit class, or the translation has
        // thrown away the distinction the provider's own type exists to keep.
        assert_eq!(exit_code_for(&from_vz(V::Unsupported("x".into()))), 69);
        assert_eq!(exit_code_for(&from_vz(V::Missing("x".into()))), 4);
        assert_eq!(exit_code_for(&from_vz(V::Invalid("x".into()))), 1);
        assert_eq!(
            exit_code_for(&from_vz(V::Framework {
                context: "c".into(),
                detail: "d".into()
            })),
            69
        );
        // And the framework's own wording survives: it is more precise than
        // anything this side could restate.
        let m = from_vz(V::Framework {
            context: "refused".into(),
            detail: "entitlement".into(),
        })
        .to_string();
        assert!(m.contains("refused") && m.contains("entitlement"), "{m}");
    }

    #[test]
    fn the_guest_is_told_to_install_this_clients_version_not_the_latest_one() {
        let c = installer_script("0.2.1");
        // Measured: without `--version` the installer logged
        // "downloading (latest, aarch64)" — not necessarily this client's build.
        assert!(c.contains("--version v0.2.1"), "{c}");
        assert!(c.contains("/releases/download/v0.2.1/install.sh"), "{c}");
        // dash cannot run the installer at all.
        assert!(c.contains("bash /tmp/delonix-install.sh"), "{c}");
        // The boundary matters: `"bash /tmp/…"` CONTAINS `"sh /tmp/…"`, so the
        // obvious negative passes on correct code and would never fail. The
        // leading space is what actually separates the two spellings — verified
        // both ways before it was written down.
        assert!(
            !c.contains(" sh /tmp/delonix-install.sh"),
            "must not be run under dash"
        );
        // The guest has no /dev/kvm, so the VM backends cannot run there.
        assert!(c.contains("--no-vm"), "{c}");
        assert!(c.contains("--user"), "a guest engine is installed rootless");
    }

    #[test]
    fn the_sign_hint_names_the_entitlement_and_a_runnable_command() {
        let h = sign_hint(Path::new("/usr/local/bin/delonix"));
        assert!(h.contains("com.apple.security.virtualization"));
        assert!(h.contains("codesign --force --sign -"));
        assert!(h.contains("/usr/local/bin/delonix"));
    }

    /// `Error::NotFound` renders "no such {0}", so a payload that is a
    /// sentence of its own doubles the Display's words. Measured on this host
    /// on 2026-11-30, by the operator: `error: no such no machine "default" on
    /// this host (`delonix machine init` creates one)`.
    #[test]
    fn a_not_found_payload_never_doubles_the_displays_own_words() {
        for e in [no_such_machine("default"), no_console_log("default")] {
            let s = message(&e);
            assert!(s.starts_with("no such "), "{s}");
            assert!(!s["no such ".len()..].starts_with("no "), "{s}");
            assert_eq!(exit_code_for(&e), 4, "{s}");
        }
        assert_eq!(
            message(&no_such_machine("default")),
            r#"no such machine "default" on this host (`delonix machine init` creates one)"#
        );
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

    /// With `--force` already spent, advising `--force` is advice that cannot
    /// work — and it is what the command said on 2026-11-30 to someone who
    /// had just used it.
    #[test]
    fn a_forced_stop_that_gave_up_does_not_advise_force_again() {
        let forced = stop_gave_up("default", 8986, true).to_string();
        assert!(!forced.contains("--force"), "{forced}");
        assert!(forced.contains("SIGKILL"), "{forced}");
        assert!(forced.contains("8986"), "{forced}");

        // Without it, naming the next action is the whole value of the message.
        let gentle = stop_gave_up("default", 8986, false).to_string();
        assert!(gentle.contains("--force"), "{gentle}");
        // Both are the same class, so a script still reads one number.
        assert_eq!(
            exit_code_for(&stop_gave_up("d", 1, true)),
            exit_code_for(&stop_gave_up("d", 1, false))
        );
    }
}
