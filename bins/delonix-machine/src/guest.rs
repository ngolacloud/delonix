//! Reaching the guest: finding its address, and running commands in it.
//!
//! The guest sits on the host's shared NAT, so its address is leased, not
//! configured. macOS writes those leases to a single file and keys them by
//! hardware address — which is exactly why the machine's MAC is persisted at
//! `init` instead of randomised per boot.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use delonix_model::Error;

use crate::machine::{Config, Paths};

type Result<T> = std::result::Result<T, Error>;

/// Where macOS records the leases handed out on the shared network used by
/// Virtualization.framework's NAT attachment.
const LEASES: &str = "/var/db/dhcpd_leases";

/// Normalise a MAC for comparison.
///
/// Neither of the two sources zero-pads reliably: an address written
/// `52:54:00:12:34:56` appears as `52:54:0:12:34:56`. Comparing the spellings
/// literally finds nothing, and the symptom is "the guest booted and the host
/// says it has no address" — so both sides are reduced to one canonical form.
fn canon_mac(mac: &str) -> String {
    mac.trim()
        .split(':')
        .map(|o| o.trim_start_matches('0'))
        .map(|o| if o.is_empty() { "0" } else { o })
        .collect::<Vec<_>>()
        .join(":")
        .to_ascii_lowercase()
}

/// The address the host has ARPed for `mac`, read out of `arp -an` output.
///
/// This is the authority, and the reason is measured: on a Debian guest the
/// lease file's `hw_address` is a **DUID**, not a MAC (`ff,<iaid>:0:2:…`, a
/// DUID-EN, which embeds no hardware address at all), so a MAC can never be
/// matched there. ARP is the one place the real MAC-to-address mapping exists.
///
/// Entries marked `(incomplete)` are skipped: an unresolved entry means the
/// host asked and got no answer, which is not an address.
pub fn arp_for(text: &str, mac: &str) -> Option<String> {
    let want = canon_mac(mac);
    for line in text.lines() {
        let Some(open) = line.find('(') else { continue };
        let Some(close) = line[open..].find(')') else {
            continue;
        };
        let ip = &line[open + 1..open + close];
        let Some(at) = line.find(" at ") else {
            continue;
        };
        let rest = &line[at + 4..];
        let got = rest.split_whitespace().next().unwrap_or("");
        if got.starts_with('(') {
            continue; // `(incomplete)`
        }
        if canon_mac(got) == want {
            return Some(ip.to_string());
        }
    }
    None
}

/// What the lease file offers for this machine: an address matched by MAC, and
/// every one matched by the hostname it asked for.
///
/// The two are returned SEPARATELY because they are not equally trustworthy. A
/// type-1 `hw_address` record is a real hardware match and settles the
/// question. A `name=` match does not: the file accumulates, so a machine that
/// was deleted and re-created under the same name leaves its old record behind,
/// pointing at an address that now belongs to nobody — or worse, to someone
/// else. Measured: a fresh guest was announced at the previous guest's `.2`
/// before ARP corrected it to `.3`.
///
/// ALL the hostname matches, because their order does not say which is current.
/// Taking only the last one was measured on macOS 26.5, where the newest record
/// comes first: a re-created machine was asked for at its predecessor's address,
/// and a guest up in 2.5 s took 40 s to be found.
pub fn lease_candidates(text: &str, mac: &str, name: &str) -> (Option<String>, Vec<String>) {
    let want = canon_mac(mac);
    let mut by_mac = None;
    let mut by_name = Vec::new();
    let mut ip: Option<String> = None;
    let mut mac_hit = false;
    let mut name_hit = false;
    for line in text.lines() {
        let l = line.trim();
        if l == "{" {
            ip = None;
            mac_hit = false;
            name_hit = false;
        } else if l == "}" {
            if let Some(a) = ip.clone() {
                if mac_hit {
                    by_mac = Some(a);
                } else if name_hit {
                    by_name.push(a);
                }
            }
        } else if let Some(v) = l.strip_prefix("ip_address=") {
            ip = Some(v.trim().to_string());
        } else if let Some(v) = l.strip_prefix("hw_address=") {
            // The field carries a `<type>,` prefix; only a type-1 record is a
            // hardware address at all. Anything else (a DUID) names no MAC.
            mac_hit = v
                .trim()
                .strip_prefix("1,")
                .map(|m| canon_mac(m) == want)
                .unwrap_or(false);
        } else if let Some(v) = l.strip_prefix("name=") {
            name_hit = v.trim() == name;
        }
    }
    (by_mac, by_name)
}

/// Read the host's ARP table.
fn arp_table() -> String {
    Command::new("arp")
        .arg("-an")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// Provoke an ARP resolution for an address, so the table can be consulted.
///
/// One packet, one second. The reply is irrelevant — a guest may drop ICMP —
/// what matters is that the host resolves the address and records whose MAC
/// answered, which is the thing actually being asked.
fn provoke_arp(ip: &str) {
    let _ = Command::new("ping")
        .args(["-c", "1", "-t", "1", ip])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The guest's current address, or `None` while the host has not confirmed one.
///
/// ARP is the authority throughout: an address is only ever returned once this
/// host has seen **this machine's MAC** answer for it. The lease file is a
/// source of candidates, not of answers — a hostname match is checked by
/// provoking an ARP resolution and asking again, so a stale record for a
/// deleted machine can never hand out a stranger's address.
pub fn address(cfg: &Config) -> Result<Option<String>> {
    if let Some(ip) = arp_for(&arp_table(), &cfg.mac) {
        return Ok(Some(ip));
    }
    let text = match std::fs::read_to_string(LEASES) {
        Ok(t) => t,
        // The file only exists once something has leased on this host. Absent is
        // "nothing learned yet", not a failure.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Io(e)),
    };
    let (by_mac, by_name) = lease_candidates(&text, &cfg.mac, &cfg.name);
    // A hardware match in the lease file settles it on its own.
    if let Some(ip) = by_mac {
        return Ok(Some(ip));
    }
    // A hostname match is a guess until this host confirms the MAC behind it.
    // All at once, so a stale record costs no wait of its own.
    std::thread::scope(|s| {
        for cand in &by_name {
            s.spawn(|| provoke_arp(cand));
        }
    });
    Ok(arp_for(&arp_table(), &cfg.mac))
}

/// The `ssh` arguments shared by every way into the guest.
///
/// One builder, so `ssh`, `exec` and the pass-through cannot drift apart in how
/// they authenticate or verify the host key.
///
/// `accept-new` rather than `no`: it still pins the key after first contact, and
/// the known-hosts file is **per machine** so re-creating a guest never has to
/// touch the operator's own `~/.ssh/known_hosts`.
pub fn ssh_args(paths: &Paths, cfg: &Config, ip: &str) -> Vec<String> {
    let mut v = ssh_base_args(paths);
    // Reuse ONE connection across commands. Measured on this host against a
    // real guest: a fresh connection per command costs 125 ms, a reused one
    // 6 ms — so the handshake is 119 of the 125, and `delonix container ls`
    // spent 131 ms of which the engine's own work was ~12. This is the
    // alternative that ADR-0109 weighed vsock against and that made vsock
    // unnecessary: it needs no agent in the guest, no unit in the image and
    // no new daemon.
    if let Some(sock) = control_path(paths) {
        v.push("-o".into());
        v.push("ControlMaster=auto".into());
        v.push("-o".into());
        v.push(format!("ControlPath={}", sock.to_string_lossy()));
        v.push("-o".into());
        // Long enough that a run of commands shares one connection, short
        // enough that someone who stopped the guest is not left with a master
        // pointing at it. Chosen, not defaulted.
        v.push(format!("ControlPersist={CONTROL_PERSIST_SECS}"));
    }
    v.push(format!("{}@{}", cfg.guest_user, ip));
    v
}

/// How every connection authenticates and verifies the guest, with no opinion on
/// whether it is shared. The supervisor's own connection (`publish`) starts here.
pub fn ssh_base_args(paths: &Paths) -> Vec<String> {
    let known = paths.dir.join("known_hosts");
    vec![
        "-i".into(),
        paths.key().to_string_lossy().into_owned(),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        format!("UserKnownHostsFile={}", known.to_string_lossy()),
        "-o".into(),
        "ConnectTimeout=5".into(),
        // A guest whose power was cut never closes its connections. Without
        // these ssh waits on TCP for as long as the operator lets it: a command
        // that was running, `machine start` included, never returned, and the
        // supervisor's forwards went on accepting connections.
        "-o".into(),
        "ServerAliveInterval=5".into(),
        "-o".into(),
        "ServerAliveCountMax=3".into(),
        "-o".into(),
        "LogLevel=ERROR".into(),
    ]
}

/// How long the shared connection outlives the last command that used it.
const CONTROL_PERSIST_SECS: u32 = 30;

/// A unix socket path is bounded by `sun_path`, and the bound is small: 104
/// bytes on macOS. This repository already pays that tax deliberately
/// elsewhere — `delonix-cri/tests/grpc_status.rs` and
/// `delonix-linux/tests/cgroup_parent.rs` write to literal `/tmp` because an
/// agent session's `TMPDIR` alone exceeds 90.
const SUN_PATH_MAX: usize = 104;

/// Where the shared connection's control socket lives, or `None` when the
/// path would not fit.
///
/// Returning `None` turns multiplexing OFF for that machine instead of
/// failing: this is an optimisation, and a machine whose name makes the path
/// too long must still work. The alternative — letting ssh fail on an
/// oversized `ControlPath` — produces an error that does not mention length,
/// which is the kind of failure this launcher has already been bitten by.
fn control_path(paths: &Paths) -> Option<PathBuf> {
    let p = paths.dir.join("ssh.sock");
    (p.as_os_str().len() <= SUN_PATH_MAX).then_some(p)
}

/// End the machine's ssh connections and drop their sockets.
///
/// Ended, not only unlinked: the process behind a socket survives its file, and
/// once the file is gone nothing can ask it to exit any more. Measured on a
/// guest stopped with `--force` while a command ran in it: the command and its
/// master were both still there a minute later, after `machine rm`.
///
/// A control socket OUTLIVES the guest it points at, and `ControlMaster=auto`
/// reuses whatever it finds — so after a `stop` and a `start` ssh would hand
/// commands to a master connected to a machine that no longer exists. It is
/// the same distinction this engine already paid for in
/// `wait_for_control_sock`: a socket FILE is not a listening process.
pub fn drop_control_socket(paths: &Paths) {
    // The commands' connection, and the supervisor's own, which `--force`
    // orphans while it still holds the published ports.
    for sock in control_path(paths)
        .into_iter()
        .chain([crate::publish::control(paths)])
    {
        end_connection(Command::new("ssh"), &sock);
    }
    let _ = std::fs::remove_file(paths.docker_sock());
    let _ = std::fs::remove_file(paths.ports());
}

/// Ask the master listening on `sock` to exit, then remove the socket.
///
/// The answer is not checked: a master that is already gone refuses, and that is
/// the state being asked for.
fn end_connection(mut ssh: Command, sock: &std::path::Path) {
    if !sock.exists() {
        return;
    }
    let _ = ssh
        .arg("-S")
        .arg(sock)
        .args(["-O", "exit", "guest"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = std::fs::remove_file(sock);
}

/// Quote one argument for a remote POSIX shell.
///
/// This is not belt-and-braces, it is required: **`ssh host -- a b c` does not
/// pass an argv**. ssh joins the words with spaces and the REMOTE shell
/// re-parses the result, so an argument carrying a space, a quote, a `$` or a
/// `;` is re-split — or executed — on the far side. Measured: a probe passed as
/// `sh -c '<script>'` arrived as `sh -c <first-word>` with the rest as
/// positional arguments, and reported that the engine was not installed when it
/// was.
///
/// It is the same discipline the engine's own `ssh`/`scp` path already applies
/// on the Linux side, for the same reason.
fn shell_quote(s: &str) -> String {
    // A word of only these characters cannot be re-split or expanded, so it is
    // left bare — quoting everything would make every command log unreadable.
    let safe = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./:=@,+".contains(&b));
    if safe {
        return s.to_string();
    }
    // POSIX: inside single quotes nothing is special, and an embedded single
    // quote is closed, escaped and reopened.
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Join an argv into the single string the remote shell will receive.
pub fn remote_command(argv: &[impl AsRef<str>]) -> String {
    argv.iter()
        .map(|a| shell_quote(a.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The PATH the engine gets in the guest.
///
/// A command run over ssh gets Debian's non-login PATH, and so does a unit of
/// the user manager: neither has an `sbin`. The engine runs `nft` from there, so
/// without this every network the user creates failed with ``spawn nft`: No such
/// file or directory`.
pub const ENGINE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The argv that runs the engine in the guest: with [`ENGINE_PATH`], and in a
/// scope of its own whose cgroup is delegated.
///
/// An ssh session's cgroup belongs to root, so the engine cannot put a limit on
/// anything it starts there and refuses `-m` and `--cpus` (exit 69). A scope
/// executes the command in place: streams, terminal, signals and exit code are
/// the engine's own.
pub fn engine_argv(engine: &str, argv: &[String]) -> Vec<String> {
    let path = format!("PATH={ENGINE_PATH}");
    let mut full: Vec<String> = [
        "env",
        &path,
        "systemd-run",
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--property=Delegate=yes",
        "--",
        engine,
    ]
    .map(str::to_string)
    .to_vec();
    full.extend_from_slice(argv);
    full
}

/// Run a command in the guest, inheriting this process's streams, and return
/// its exit code.
///
/// The code is the GUEST command's, passed through unchanged — that is what
/// makes `delonix container run … ; echo $?` mean the same on macOS as on Linux,
/// including the engine's own classed exit codes.
///
/// `dir` is the directory in the GUEST to run in, when the caller's own is shared
/// with it: that is what makes `-v ./src:/src` and `-f delonix.yaml` mean the
/// directory the operator is standing in.
pub fn run_in_guest(
    paths: &Paths,
    cfg: &Config,
    ip: &str,
    argv: &[String],
    dir: Option<&std::path::Path>,
) -> Result<i32> {
    use std::io::IsTerminal;
    let mut cmd = Command::new("ssh");
    // A terminal in the guest only when BOTH ends are one here. With it, `run
    // -it` works and Ctrl-C reaches the command instead of only killing ssh;
    // forced on a pipe it would rewrite line endings and merge stderr in.
    if !argv.is_empty() && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        cmd.arg("-t");
    }
    cmd.args(ssh_args(paths, cfg, ip));
    if !argv.is_empty() {
        // `--` so a guest argument that starts with `-` is never read as an ssh
        // option, and ONE already-quoted word so the remote shell cannot
        // re-split what the caller meant as separate arguments.
        cmd.arg("--");
        let run = remote_command(argv);
        cmd.arg(match dir {
            Some(d) => format!("cd {} && {run}", shell_quote(&d.to_string_lossy())),
            None => run,
        });
    }
    let status = cmd
        .stdin(Stdio::inherit())
        .status()
        .map_err(|e| spawn_error("ssh", e))?;
    match classify_exit(status.code().unwrap_or(1), || ssh_reachable(paths, cfg, ip)) {
        Exit::Workload(code) => Ok(code),
        Exit::SshFailed => Err(Error::Unavailable(format!(
            "machine {name:?} is up at {ip} but ssh is not answering — the \
             guest may still be provisioning, or have no host keys. Its \
             console is what explains it:  delonix machine console --name \
             {name}",
            name = cfg.name
        ))),
    }
}

/// What a 255 means, once asked a second time.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    /// The code came from the guest and is passed through unchanged.
    Workload(i32),
    /// ssh never got a session, so there is no guest code to pass through.
    SshFailed,
}

/// ssh reports its OWN failures as 255, and this engine's classed codes never
/// reach that number — but `container run` passes a workload's code through,
/// and a workload may exit 255. So 255 is ambiguous by construction and
/// cannot be read as either answer on its own.
///
/// The only honest discriminator is to ask a second, cheap question: does ssh
/// get a session right now? If it does, the 255 belonged to the workload. The
/// probe runs ONLY for 255, so the ordinary path still costs one ssh.
///
/// Documented race: if sshd comes up between the two calls, the 255 is
/// reported as the workload's. That errs towards passing a real code through
/// rather than inventing a transport failure.
pub fn classify_exit(code: i32, reachable: impl FnOnce() -> bool) -> Exit {
    if code == SSH_OWN_FAILURE && !reachable() {
        Exit::SshFailed
    } else {
        Exit::Workload(code)
    }
}

/// ssh's exit code for "I could not establish a session".
pub const SSH_OWN_FAILURE: i32 = 255;

/// Can ssh get a session at all? One non-interactive attempt, no command run.
fn ssh_reachable(paths: &Paths, cfg: &Config, ip: &str) -> bool {
    Command::new("ssh")
        .args(ssh_args(paths, cfg, ip))
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "--",
            "true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.code() != Some(SSH_OWN_FAILURE))
        .unwrap_or(false)
}

/// Capture a command's stdout from the guest, for the few places that need to
/// read a value rather than show output.
pub fn capture_in_guest(
    paths: &Paths,
    cfg: &Config,
    ip: &str,
    argv: &[&str],
) -> Result<(bool, String)> {
    let out = Command::new("ssh")
        .args(ssh_args(paths, cfg, ip))
        .arg("--")
        .arg(remote_command(argv))
        .output()
        .map_err(|e| spawn_error("ssh", e))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

/// The systemd unit name for a mount point, asked of systemd rather than derived.
///
/// `systemd-escape` is the authority on how a path becomes a unit name, and its
/// rules are not a one-liner (`-` is an escape, a leading `/` is dropped, a dot
/// at the start is special). Copying them here would be a second opinion that
/// diverges the first time systemd revises one — the same reason the share tag is
/// validated by Virtualization.framework instead of by a regex of ours.
pub fn mount_unit_name(
    paths: &Paths,
    cfg: &Config,
    ip: &str,
    guest_path: &std::path::Path,
) -> Result<String> {
    let p = guest_path.to_string_lossy().to_string();
    let (ok, out) = capture_in_guest(
        paths,
        cfg,
        ip,
        &["systemd-escape", "--suffix=mount", "--path", &p],
    )?;
    if !ok || out.is_empty() {
        return Err(Error::Unavailable(format!(
            "the guest could not name a mount unit for {p}: systemd-escape failed"
        )));
    }
    Ok(out)
}

/// The body of a share's systemd mount unit. Pure, so it can be read by a test
/// instead of only by a human: a wrong unit fails inside the guest, where the
/// failure is a boot message and not a compiler error.
pub fn mount_unit_body(tag: &str, where_: &str, writable: bool) -> String {
    let options = if writable { "rw" } else { "ro" };
    // `nofail` so a share the host no longer offers cannot keep the guest out of
    // its own boot: a missing mount should cost the operator that directory, not
    // the machine.
    format!(
        "[Unit]\n\
         Description=delonix shared directory {tag}\n\
         DefaultDependencies=no\n\
         Before=local-fs.target\n\
         \n\
         [Mount]\n\
         What={tag}\n\
         Where={where_}\n\
         Type=virtiofs\n\
         Options={options},nofail\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

/// Install the guest-side mount unit for a share, and start it.
///
/// Written by the GUEST's systemd rather than mounted from here on every boot:
/// after this runs once, the guest mounts the share itself at every start and the
/// client does no guest-side work at all (ADR-0111).
///
/// Enabled but NOT started, and that is not an oversight: the virtiofs device
/// only exists once the guest boots with it attached, and
/// `VZVirtualMachineConfiguration` takes no device after
/// `initWithConfiguration:`. A `--now` here would ask systemd to mount a `What=`
/// that is not in the guest yet, and fail — so the share takes effect on the next
/// `machine start`, which is what the caller is told.
pub fn install_mount_unit(
    paths: &Paths,
    cfg: &Config,
    ip: &str,
    tag: &str,
    guest_path: &std::path::Path,
    writable: bool,
) -> Result<()> {
    let unit = mount_unit_name(paths, cfg, ip, guest_path)?;
    let where_ = guest_path.to_string_lossy().to_string();
    let body = mount_unit_body(tag, &where_, writable);
    // One shell, so the write and the reload cannot interleave with another
    // `mount add` on the same guest. `tee` under sudo rather than a redirect:
    // the redirect would be performed by the unprivileged login shell.
    let script = format!(
        "set -e; printf '%s' {body} | sudo tee /etc/systemd/system/{unit} >/dev/null; \
         sudo mkdir -p {where_q}; sudo systemctl daemon-reload; \
         sudo systemctl enable {unit}",
        body = shell_quote(&body),
        where_q = shell_quote(&where_),
        unit = shell_quote(&unit),
    );
    let (ok, out) = capture_in_guest(paths, cfg, ip, &["sh", "-c", &script])?;
    if !ok {
        return Err(Error::Unavailable(format!(
            "the guest refused the mount unit for {where_}: {out}"
        )));
    }
    Ok(())
}

/// Install every declared share's unit and start it, in ONE guest call.
///
/// Called on each `start`, which is a deviation from ADR-0111's "the client does
/// no guest-side work after setup" — and the reason is a gap the ADR did not see:
/// a mount declared at `machine init` is persisted and attached before the guest
/// exists, so there is no earlier moment at which a unit could have been written.
/// Measured on a freshly initialised guest: the devices were there
/// (`/sys/fs/virtiofs/*/tag`) and nothing was mounted, because nothing had written
/// a unit.
///
/// Here `--now` IS used, unlike in `install_mount_unit`: at start time the device
/// is attached, so systemd can mount it immediately and the operator does not
/// need a second restart. Writing the same unit again is idempotent, which also
/// repairs a unit someone removed inside the guest.
///
/// One `ssh` for all of them: a round trip per mount would make a guest with
/// several shares pay for each one at every boot.
pub fn install_mount_units(
    paths: &Paths,
    cfg: &Config,
    ip: &str,
    mounts: &[crate::machine::Mount],
) -> Result<()> {
    if mounts.is_empty() {
        return Ok(());
    }
    let mut script = String::from("set -e; ");
    for m in mounts {
        let unit = mount_unit_name(paths, cfg, ip, &m.guest)?;
        let where_ = m.guest.to_string_lossy().to_string();
        let body = mount_unit_body(&m.tag, &where_, m.writable);
        script.push_str(&format!(
            "printf '%s' {body} | sudo tee /etc/systemd/system/{unit} >/dev/null; \
             sudo mkdir -p {where_q}; ",
            body = shell_quote(&body),
            unit = shell_quote(&unit),
            where_q = shell_quote(&where_),
        ));
    }
    script.push_str("sudo systemctl daemon-reload; ");
    for m in mounts {
        let unit = mount_unit_name(paths, cfg, ip, &m.guest)?;
        script.push_str(&format!(
            "sudo systemctl enable --now {}; ",
            shell_quote(&unit)
        ));
    }
    let (ok, out) = capture_in_guest(paths, cfg, ip, &["sh", "-c", &script])?;
    if !ok {
        return Err(Error::Unavailable(format!(
            "the guest refused the shared-directory units: {out}"
        )));
    }
    Ok(())
}

/// Remove a share's guest-side unit, leaving the directory itself alone.
pub fn remove_mount_unit(
    paths: &Paths,
    cfg: &Config,
    ip: &str,
    guest_path: &std::path::Path,
) -> Result<()> {
    let unit = mount_unit_name(paths, cfg, ip, guest_path)?;
    // `|| true` on the disable: a unit that is already gone is the state asked
    // for, not a failure — and refusing here would leave the record and the guest
    // disagreeing forever.
    let script = format!(
        "sudo systemctl disable --now {unit} || true; \
         sudo rm -f /etc/systemd/system/{unit}; sudo systemctl daemon-reload",
        unit = shell_quote(&unit)
    );
    let (ok, out) = capture_in_guest(paths, cfg, ip, &["sh", "-c", &script])?;
    if !ok {
        return Err(Error::Unavailable(format!(
            "the guest refused to remove the mount unit {unit}: {out}"
        )));
    }
    Ok(())
}

/// Whether a path is mounted in the guest right now.
///
/// A declared mount that is not mounted must READ as that, never as absent: the
/// same distinction the engine makes between "measured zero" and "could not
/// measure".
pub fn is_mounted(paths: &Paths, cfg: &Config, ip: &str, guest_path: &std::path::Path) -> bool {
    let p = guest_path.to_string_lossy().to_string();
    matches!(
        capture_in_guest(paths, cfg, ip, &["findmnt", "-rn", "-o", "TARGET", "--", &p]),
        Ok((true, ref out)) if !out.is_empty()
    )
}

/// An `ENOENT` from a spawn is a MISSING TOOL, not a missing file — saying
/// "No such file or directory" sends the reader hunting for a path. The engine
/// learned this once already on the Linux side; the same wording is used here.
pub fn spawn_error(tool: &str, e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        Error::Unavailable(format!(
            "`{tool}` was not found on PATH — it ships with macOS, so a PATH that \
             lacks it is the thing to fix"
        ))
    } else {
        Error::Io(e)
    }
}

/// Whether the guest answers on ssh yet.
pub fn reachable(paths: &Paths, cfg: &Config, ip: &str) -> bool {
    Command::new("ssh")
        .args(ssh_args(paths, cfg, ip))
        .args(["-o", "BatchMode=yes", "--", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Is this pid a process that is still RUNNING — not merely one that EXISTS?
///
/// `kill(pid, 0)` and `/proc/<pid>` both answer the second question, and a
/// ZOMBIE satisfies both: a zombie has already exited and is only waiting for
/// its parent to collect its status. The engine's Linux side already paid for
/// this distinction twice (`safe_to_signal`, `wait_until_gone`): a delivered
/// signal is not a dead process, and a pid that exists is not a process that
/// is alive. This launcher was written without it.
///
/// Measured on this host on 2026-11-30: a supervisor killed while a `machine
/// start` was still waiting for ssh stayed `Z <defunct>` because that `start`
/// never reaped it, so `machine ls` reported `Running` over a dead guest and
/// BOTH `stop --force` and `rm` refused to act — the machine was unmanageable
/// until something unrelated collected the corpse.
pub fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // Cheap gate first, so a pid that does not exist at all costs no process:
    // SAFETY: signal 0 delivers nothing; it only reports whether the pid
    // exists and is signallable by this user.
    if unsafe { libc_kill(pid, 0) } != 0 {
        return false;
    }
    !is_zombie(pid)
}

/// Has the process already exited, with only its status left to collect?
///
/// Asked of `ps(1)`, not of a struct: macOS answers this through
/// `sysctl(KERN_PROC_PID)` filling a `kinfo_proc`, which would mean declaring
/// that layout by hand to read one field, and this binary carries no `libc`
/// dependency on purpose (see the `extern` block below). `ps` is the same
/// family as the `ssh`, `arp`, `hdiutil` and `codesign` this launcher already
/// shells out to, and it is only asked once the pid is known to exist.
fn is_zombie(pid: i32) -> bool {
    let Ok(out) = Command::new("ps")
        .args(["-o", "state=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
    else {
        // Could not tell. Never claim the process is gone on a failed
        // measurement: a false "gone" lets a second guest boot beside the one
        // that is still running, which is worse than a stale `Running`.
        return false;
    };
    // BSD prints `Z`, Linux `Z` or `Z+`; both put the state first.
    String::from_utf8_lossy(&out.stdout)
        .trim_start()
        .starts_with('Z')
}

// The one libc call this binary needs. Declared locally rather than taking a
// dependency on `libc` for a single symbol.
unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_share_unit_is_read_only_unless_asked_and_never_blocks_the_boot() {
        let ro = super::mount_unit_body("dlx-srv-code", "/srv/code", false);
        assert!(ro.contains("Type=virtiofs"));
        assert!(
            ro.contains("What=dlx-srv-code"),
            "the What is the TAG, not a device node"
        );
        assert!(ro.contains("Where=/srv/code"));
        assert!(
            ro.contains("Options=ro,nofail"),
            "read-only by default: {ro}"
        );
        // `nofail` is the line that keeps a share the host stopped offering from
        // holding the guest out of its own boot.
        assert!(ro.contains("nofail"));
        // No stray indentation from the source's line continuations: systemd
        // reads ` Where=` as a different key from `Where=`.
        for line in ro.lines() {
            assert_eq!(line, line.trim_start(), "indented unit line: {line:?}");
        }
        let rw = super::mount_unit_body("t", "/x", true);
        assert!(rw.contains("Options=rw,nofail"), "rw when asked: {rw}");
    }

    use super::*;

    /// The real shape of `/var/db/dhcpd_leases`, including the unpadded
    /// `hw_address` that makes a literal comparison fail.
    const SAMPLE: &str = "\
{
\tname=other
\tip_address=192.168.64.2
\thw_address=1,52:54:0:aa:bb:cc
\tidentifier=1,52:54:0:aa:bb:cc
\tlease=0x6929a000
}
{
\tname=delonix
\tip_address=192.168.64.7
\thw_address=1,52:54:0:12:34:56
\tidentifier=1,52:54:0:12:34:56
\tlease=0x6929b000
}
";

    /// The shape MEASURED on macOS 15.5 with a Debian 12 arm64 guest: the
    /// lease is keyed by a DUID, so there is no MAC in the record at all.
    const DUID_SAMPLE: &str = "\
{
\tname=default
\tip_address=192.168.64.2
\thw_address=ff,f1:f5:dd:7f:0:2:0:0:ab:11:a8:13:ef:5d:2:80:bf:75
\tlease=0x6b0d53af
}
";

    /// Real `arp -an` output from the same host, including an incomplete entry.
    const ARP_SAMPLE: &str = "\
? (192.168.64.1) at (incomplete) on bridge100 ifscope [bridge]
? (192.168.64.2) at 7e:a7:30:8f:e1:77 on bridge100 ifscope [bridge]
? (192.168.1.1) at 0:11:22:33:44:55 on en0 ifscope [ethernet]
";

    #[test]
    fn arp_is_the_authority_because_a_debian_lease_carries_a_duid_not_a_mac() {
        // This is the defect the live boot found: the guest was up and ARPed,
        // and the lease file could never be matched by MAC.
        assert_eq!(
            arp_for(ARP_SAMPLE, "7e:a7:30:8f:e1:77").as_deref(),
            Some("192.168.64.2")
        );
        assert_eq!(
            lease_candidates(DUID_SAMPLE, "7e:a7:30:8f:e1:77", "other").0,
            None
        );
        // ...and the hostname fallback is what still finds it there.
        assert_eq!(
            lease_candidates(DUID_SAMPLE, "7e:a7:30:8f:e1:77", "default").1,
            ["192.168.64.2"],
            "the hostname is the only handle on a DUID-keyed lease"
        );
    }

    #[test]
    fn an_incomplete_arp_entry_is_not_an_address() {
        // `(incomplete)` means the host asked and nothing answered.
        assert_eq!(arp_for(ARP_SAMPLE, "00:00:00:00:00:00"), None);
    }

    #[test]
    fn an_arp_mac_is_matched_even_unpadded() {
        assert_eq!(
            arp_for(ARP_SAMPLE, "00:11:22:33:44:55").as_deref(),
            Some("192.168.1.1")
        );
    }

    #[test]
    fn a_stale_record_for_a_deleted_machine_is_only_ever_a_candidate() {
        // Measured: a machine was deleted and re-created under the same name,
        // and the old record made the client announce the previous guest's
        // address. The hostname match must come back as the WEAK half, so the
        // caller knows it has to confirm it against this machine's MAC.
        let t = "{\n\tname=default\n\tip_address=192.168.64.2\n\thw_address=ff,0:2:dead\n}\n";
        let (by_mac, by_name) = lease_candidates(t, "7e:a7:30:8f:e1:77", "default");
        assert_eq!(by_mac, None, "nothing here is a hardware match");
        assert_eq!(by_name, ["192.168.64.2"], "and the name is a candidate");
    }

    #[test]
    fn a_re_created_machine_is_looked_for_at_every_address_its_name_had() {
        // The order macOS 26.5 wrote: the live guest first, the deleted one last.
        let t = "{\n\tname=default\n\tip_address=192.168.64.31\n\thw_address=ff,0:2:a\n}\n\
                 {\n\tname=default\n\tip_address=192.168.64.30\n\thw_address=ff,0:2:b\n}\n";
        let (_, by_name) = lease_candidates(t, "7e:a7:30:8f:e1:77", "default");
        assert_eq!(by_name, ["192.168.64.31", "192.168.64.30"]);
    }

    #[test]
    fn a_mac_match_wins_over_a_hostname_match() {
        let mut t = String::from(ARP_SAMPLE);
        t.clear();
        t.push_str("{\n\tname=default\n\tip_address=10.0.0.9\n\thw_address=ff,0:2:x\n}\n");
        t.push_str("{\n\tname=other\n\tip_address=10.0.0.5\n\thw_address=1,52:54:0:12:34:56\n}\n");
        // The MAC belongs to `other`'s record; the name matches the first. The
        // MAC must win, or a hostname someone else claimed redirects us.
        assert_eq!(
            lease_candidates(&t, "52:54:00:12:34:56", "default")
                .0
                .as_deref(),
            Some("10.0.0.5")
        );
    }

    #[test]
    fn a_lease_is_found_even_though_the_file_does_not_zero_pad_the_mac() {
        // This is the whole point: the machine's MAC is stored padded and the
        // lease file writes `0` for `00`. A literal compare returns None here.
        assert_eq!(
            lease_candidates(SAMPLE, "52:54:00:12:34:56", "none")
                .0
                .as_deref(),
            Some("192.168.64.7")
        );
        assert_eq!(
            lease_candidates(SAMPLE, "52:54:0:12:34:56", "none")
                .0
                .as_deref(),
            Some("192.168.64.7")
        );
    }

    #[test]
    fn an_unknown_mac_leases_nothing_and_does_not_borrow_a_neighbours_address() {
        assert_eq!(
            lease_candidates(SAMPLE, "52:54:00:99:99:99", "none").0,
            None
        );
    }

    #[test]
    fn the_last_record_for_a_mac_wins_because_the_file_accumulates() {
        let mut t = SAMPLE.to_string();
        t.push_str(
            "{\n\tname=delonix\n\tip_address=192.168.64.9\n\thw_address=1,52:54:0:12:34:56\n}\n",
        );
        assert_eq!(
            lease_candidates(&t, "52:54:00:12:34:56", "none")
                .0
                .as_deref(),
            Some("192.168.64.9")
        );
    }

    #[test]
    fn an_argument_with_a_space_survives_the_trip_to_the_guest() {
        // Measured: ssh joins the words and the remote shell re-parses them, so
        // without quoting `sh -c '<script>'` arrived as `sh -c <first word>`.
        let c = remote_command(&["sh", "-c", "echo one two; echo three"]);
        assert_eq!(c, "sh -c 'echo one two; echo three'");
    }

    #[test]
    fn a_single_quote_in_an_argument_does_not_break_out_of_the_quoting() {
        // The one case naive quoting gets wrong, and the one that would let a
        // crafted argument run something else on the guest.
        let c = remote_command(&["echo", "it's"]);
        assert_eq!(c, "echo 'it'\\''s'");
        // And a metacharacter cannot escape either.
        let c = remote_command(&["echo", "a; rm -rf /"]);
        assert_eq!(c, "echo 'a; rm -rf /'");
        let c = remote_command(&["echo", "$HOME"]);
        assert_eq!(c, "echo '$HOME'", "a variable must not expand on the guest");
    }

    #[test]
    fn the_engine_runs_with_sbin_on_its_path_and_a_delegated_cgroup() {
        let user = ["run", "--rm", "-m", "128M", "alpine"].map(str::to_string);
        let a = engine_argv("/bin/dlx", &user);
        let path = a[1].strip_prefix("PATH=").expect("env sets PATH first");
        assert!(path.split(':').any(|d| d == "/usr/sbin"), "{path}");
        let cut = a.iter().position(|x| x == "--").unwrap();
        for flag in ["--user", "--scope", "--quiet", "--property=Delegate=yes"] {
            assert!(a[..cut].iter().any(|x| x == flag), "{flag} in {a:?}");
        }
        // Nothing of the user's may be read as an option of `systemd-run`.
        assert_eq!(a[cut + 1], "/bin/dlx");
        assert_eq!(a[cut + 2..], user);
    }

    #[test]
    fn an_ordinary_word_is_left_unquoted_so_commands_stay_readable() {
        let c = remote_command(&["/home/delonix/.local/bin/delonix", "container", "ls", "-a"]);
        assert_eq!(c, "/home/delonix/.local/bin/delonix container ls -a");
    }

    #[test]
    fn a_missing_tool_is_reported_as_a_missing_tool_not_a_missing_path() {
        let e = spawn_error("ssh", std::io::Error::from(std::io::ErrorKind::NotFound));
        let m = e.to_string();
        assert!(m.contains("ssh"), "{m}");
        assert!(!m.contains("No such file or directory"), "{m}");
    }

    #[test]
    fn every_way_into_the_guest_shares_one_ssh_argument_builder() {
        let paths = Paths {
            dir: std::path::PathBuf::from("/tmp/m"),
        };
        let cfg = Config {
            name: "m".into(),
            cpus: 2,
            memory_bytes: 1 << 31,
            disk_bytes: 1 << 35,
            mac: "52:54:00:12:34:56".into(),
            guest_user: "delonix".into(),
            image: "debian-12".into(),
            seeded: true,
            engine: "/home/delonix/.local/bin/delonix".into(),
            mounts: Vec::new(),
            amd64: Default::default(),
            docker_api: false,
        };
        let a = ssh_args(&paths, &cfg, "192.168.64.7");
        // The identity is pinned and only ours is offered, so a loaded agent
        // cannot authenticate as the operator instead of the machine.
        assert!(a.iter().any(|s| s == "IdentitiesOnly=yes"));
        // Host keys are pinned per machine, never in the operator's own file.
        assert!(a
            .iter()
            .any(|s| s.starts_with("UserKnownHostsFile=/tmp/m/known_hosts")));
        assert_eq!(a.last().unwrap(), "delonix@192.168.64.7");
    }

    /// A zombie EXISTS and is signallable, so `kill(pid, 0)` says yes about a
    /// process that has already exited. The subject is made the honest way:
    /// spawn a child, let it exit, and never reap it.
    /// One connection, reused. Measured on this host against a real guest:
    /// 125 ms per command with a fresh connection each time, 6 ms with one
    /// reused — the handshake is 119 of the 125. This pins the ARGUMENT SHAPE,
    /// because every `-o` needs its own flag and getting that wrong makes ssh
    /// read a value as a host name.
    #[test]
    fn the_connection_is_shared_and_every_option_has_its_own_flag() {
        let paths = Paths {
            dir: std::path::PathBuf::from("/tmp/m"),
        };
        let cfg = sample_cfg();
        let a = ssh_args(&paths, &cfg, "192.168.64.7");

        for (flag, want) in [
            ("ControlMaster=auto", true),
            ("ControlPath=/tmp/m/ssh.sock", true),
            ("ControlPersist=30", true),
        ] {
            assert_eq!(a.iter().any(|s| s == flag), want, "{flag} in {a:?}");
        }
        // Every option must be preceded by its own `-o`, or ssh reads the
        // value as the destination.
        for (i, s) in a.iter().enumerate() {
            if s.starts_with("Control") {
                assert_eq!(a[i - 1], "-o", "{s} has no -o of its own");
            }
        }
        assert_eq!(a.last().unwrap(), "delonix@192.168.64.7", "{a:?}");
    }

    #[test]
    fn a_guest_that_vanishes_cannot_hold_a_command_open() {
        let paths = Paths {
            dir: std::path::PathBuf::from("/tmp/m"),
        };
        // Both ways in: the commands' connection and the supervisor's.
        for a in [
            ssh_args(&paths, &sample_cfg(), "192.168.64.7"),
            ssh_base_args(&paths),
        ] {
            for want in ["ServerAliveInterval=5", "ServerAliveCountMax=3"] {
                let i = a.iter().position(|s| s == want);
                let i = i.unwrap_or_else(|| panic!("{want} missing in {a:?}"));
                assert_eq!(a[i - 1], "-o", "{want} has no -o of its own");
            }
        }
    }

    /// The order is the point: once the file is gone the master cannot be asked.
    #[test]
    fn a_connection_is_told_to_exit_while_its_socket_still_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let (sock, said) = (tmp.path().join("ssh.sock"), tmp.path().join("said"));
        std::fs::write(&sock, "").unwrap();

        // Stands in for ssh: records its arguments and whether the socket was
        // there. Run through `sh -c`, so no freshly written file is executed.
        let mut ssh = Command::new("sh");
        ssh.args([
            "-c",
            r#"[ -e "$2" ] && echo "present $1 $3 $4 $5" > "$SAID""#,
            "ssh",
        ])
        .env("SAID", &said);
        end_connection(ssh, &sock);

        assert_eq!(
            std::fs::read_to_string(&said).unwrap().trim(),
            "present -S -O exit guest"
        );
        assert!(!sock.exists());
    }

    #[test]
    fn a_machine_with_no_connection_open_asks_ssh_for_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let said = tmp.path().join("said");
        let mut ssh = Command::new("sh");
        ssh.args(["-c", r#"echo ran > "$SAID""#]).env("SAID", &said);
        end_connection(ssh, &tmp.path().join("ssh.sock"));
        assert!(!said.exists());
    }

    /// Stopping ends BOTH connections: the real ssh is asked, finds nobody
    /// behind either file, and neither file is left for the next `start`.
    #[test]
    fn stopping_leaves_no_control_socket_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: tmp.path().to_path_buf(),
        };
        let socks = [tmp.path().join("ssh.sock"), crate::publish::control(&paths)];
        for s in &socks {
            std::fs::write(s, "").unwrap();
        }
        drop_control_socket(&paths);
        for s in &socks {
            assert!(!s.exists(), "{} survived", s.display());
        }
    }

    /// A control socket path is bounded by `sun_path`. Over the bound,
    /// multiplexing turns OFF rather than handing ssh a path it will reject
    /// with an error that never mentions length.
    #[test]
    fn a_machine_whose_path_is_too_long_simply_loses_the_optimisation() {
        let long = std::path::PathBuf::from(format!("/tmp/{}", "n".repeat(SUN_PATH_MAX)));
        assert!(control_path(&Paths { dir: long.clone() }).is_none());

        let cfg = sample_cfg();
        let a = ssh_args(&Paths { dir: long }, &cfg, "10.0.0.1");
        assert!(
            !a.iter().any(|s| s.starts_with("Control")),
            "no multiplexing, and still a usable command: {a:?}"
        );
        // The parts that are not an optimisation must still be there.
        assert!(a.iter().any(|s| s == "IdentitiesOnly=yes"), "{a:?}");
        assert_eq!(a.last().unwrap(), "delonix@10.0.0.1");
    }

    fn sample_cfg() -> Config {
        Config {
            name: "m".into(),
            cpus: 2,
            memory_bytes: 1 << 31,
            disk_bytes: 1 << 35,
            mac: "52:54:00:12:34:56".into(),
            guest_user: "delonix".into(),
            image: "debian-13".into(),
            seeded: true,
            engine: "/home/delonix/.local/bin/delonix".into(),
            mounts: Vec::new(),
            amd64: Default::default(),
            docker_api: false,
        }
    }

    #[test]
    fn a_zombie_is_not_a_live_process() {
        let mut child = Command::new("true").spawn().expect("spawn");
        let pid = child.id() as i32;
        // Wait for it to exit WITHOUT collecting it: `wait()` would reap the
        // zombie and destroy the very state under test.
        for _ in 0..200 {
            if is_zombie(pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            is_zombie(pid),
            "the child never became a zombie; test is void"
        );
        // The old probe, kept here as the measurement that explains the bug.
        // SAFETY: signal 0 delivers nothing; it only reports whether the
        // pid exists. That it SUCCEEDS here is the measurement: this is
        // the probe the fix had to stop trusting.
        assert_eq!(unsafe { libc_kill(pid, 0) }, 0, "a zombie is signallable");
        assert!(!pid_alive(pid), "a zombie must not count as alive");
        let _ = child.wait();
        assert!(!pid_alive(pid), "and still not alive once reaped");
    }

    /// The process running this test is alive by any definition.
    #[test]
    fn a_running_process_is_alive_and_pid_zero_is_not() {
        assert!(pid_alive(std::process::id() as i32));
        assert!(!pid_alive(0));
        assert!(!pid_alive(-1));
    }

    /// 255 is ssh's code for "no session", and also a perfectly legal exit
    /// code for a container workload, so it cannot be read on its own.
    #[test]
    fn a_255_is_only_sshs_when_ssh_cannot_get_a_session() {
        assert_eq!(classify_exit(255, || false), Exit::SshFailed);
        assert_eq!(classify_exit(255, || true), Exit::Workload(255));
        // Every other code is the guest's, and the probe is never even run.
        for c in [0, 1, 7, 69, 77, 126, 127, 137] {
            assert_eq!(
                classify_exit(c, || panic!("probed for a code that is not 255")),
                Exit::Workload(c)
            );
        }
    }
}
