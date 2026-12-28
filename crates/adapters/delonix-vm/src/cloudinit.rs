//! Realizes cloud-init INTENT (hostname, users, SSH keys) for a VM.
//!
//! # Why this lives in the engine and not in the CLI
//!
//! It used to live in `delonix-bin`, and that put a mechanism where an
//! intent belonged. [`crate::VmConfig`] could say only `seed: <path>` — a
//! NoCloud ISO on THIS filesystem — so every consumer had to build one itself,
//! and any backend that cannot read this host's disk was structurally excluded
//! from cloud-init. The Proxmox backend has cloud-init of its own and could
//! honour the same intent natively; it just never received it, because the only
//! way to express it was a local file path.
//!
//! So `VmConfig` now carries what the operator MEANT (`hostname`, `ci_user`,
//! `ssh_keys`) and each backend realizes it its own way — a NoCloud ISO here for
//! the local backends, `--ciuser`/`--sshkeys` on the node for Proxmox. `seed`
//! stays as the escape hatch for whoever brings their own.
//!
//! The move also takes `cloud-localds` out of every caller: each was calling
//! this exact sequence in its own copy, which is several sources of truth for a
//! format the guest has to agree with.

mod error;

use crate::{mac_for, valid_vm_name, VmVolume};
pub use error::{Error, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

use delonix_compute::vm::MEMORY_SEED_PREFIX;
use delonix_compute::vm_backend::UserData;
pub use delonix_compute::vm_backend::DEFAULT_CI_USER;

/// Minimal NoCloud `user-data` — pure, testable without a real `cloud-localds`.
/// `package_update: false`/`package_upgrade: false` because the golden image
/// already comes ready (see `cmd::vmimage`); no point spending the first boot
/// on `apt update`.
pub fn build_user_data(
    hostname: &str,
    ci_user: &str,
    ssh_keys: &[String],
    volumes: &[VmVolume],
) -> String {
    build_user_data_with_files(hostname, ci_user, ssh_keys, volumes, &[])
}

/// A file the seed writes into the guest ONCE, before the guest's own units
/// run: the admin password `delonix appliance` hands an image that reads one
/// (ADR-0146 D1).
///
/// It is written from `bootcmd` and NOT from `write_files`, though the ADR
/// names `write_files`: a `write_files` list in user-data replaces the one an
/// image bakes in `/etc/cloud/cloud.cfg.d` whole — the trap measured on
/// 2026-12-15 for `runcmd` (see [`build_user_data`]) — and the engine's seed
/// already claims `bootcmd` and nothing else. `bootcmd` also runs before
/// `write_files` in the same stage, so a unit that waited for the file the
/// `write_files` way finds it at least as early.
///
/// `bootcmd` runs on EVERY boot, so each file carries a stamp under
/// [`SEED_FILE_STAMPS`]: a first-boot unit that deletes the file after reading
/// it (glpi, monitoring, freepbx all do) does not get it back on the next boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedFile {
    path: String,
    content: String,
}

/// Where the stamp of each delivered [`SeedFile`] lives in the guest.
pub const SEED_FILE_STAMPS: &str = "/var/lib/delonix/seed-files";

impl SeedFile {
    /// Refuses what the `bootcmd` line could not carry intact: a relative
    /// path, and a control character in either field. A newline would end the
    /// YAML block the line lives in, and the shell quoting is only as good as
    /// the line it is on.
    pub fn new(path: &str, content: &str) -> std::result::Result<Self, String> {
        if !path.starts_with('/') || path.ends_with('/') {
            return Err(format!(
                "the seed file '{path}' is not an absolute file path"
            ));
        }
        if path.chars().any(char::is_control) {
            return Err(format!(
                "the seed file path '{}' has a control character",
                path.escape_debug()
            ));
        }
        if content.is_empty() {
            return Err(format!("the seed file '{path}' is empty"));
        }
        if content.chars().any(char::is_control) {
            return Err(format!(
                "the content of the seed file '{path}' has a control character"
            ));
        }
        Ok(Self {
            path: path.to_string(),
            content: content.to_string(),
        })
    }

    /// The path inside the guest.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The one shell line that writes it, mode 0600, unless its stamp in
    /// `stamps` says it was already written. The content stays inside one
    /// single-quoted word handed to `printf`, a builtin: it never becomes the
    /// argv of a process another user could read in `ps`.
    pub fn script(&self, stamps: &str) -> String {
        let stamp = format!(
            "{stamps}/{}.done",
            self.path.trim_start_matches('/').replace('/', "_")
        );
        let dir = match self.path.rsplit_once('/') {
            Some(("", _)) | None => "/".to_string(),
            Some((d, _)) => d.to_string(),
        };
        format!(
            "[ -e {stamp} ] || ( umask 077 && mkdir -p {dir} {stamps} && printf '%s\\n' {content} > {path} && chmod 0600 {path} && : > {stamp} )",
            stamp = shell_quote(&stamp),
            dir = shell_quote(&dir),
            stamps = shell_quote(stamps),
            content = shell_quote(&self.content),
            path = shell_quote(&self.path),
        )
    }
}

/// [`build_user_data`], plus `files` written once from `bootcmd` (see
/// [`SeedFile`]).
pub fn build_user_data_with_files(
    hostname: &str,
    ci_user: &str,
    ssh_keys: &[String],
    volumes: &[VmVolume],
    files: &[SeedFile],
) -> String {
    let mut out = String::from("#cloud-config\n");
    out.push_str(&format!("hostname: {hostname}\n"));
    out.push_str("package_update: false\n");
    out.push_str("package_upgrade: false\n");
    // Cloud-init CREATES the `ci_user` (`delonix`) account outright, so the
    // golden image no longer has to bake it in. We emit the `users:` block
    // ALWAYS — with or without SSH keys — because everything downstream depends
    // on this account existing: the autologin config right below
    // (`agetty --autologin {ci_user}`) and `cluster kubeadm`'s SSH user, both
    // hardcoded to `delonix`. Emitting it unconditionally means serial autologin
    // works even on a keyless VM, which is what finally closes the dependency on
    // the baked-in account.
    //
    // `sudo: "ALL=(ALL) NOPASSWD:ALL"` grants passwordless sudo WITHOUT relying
    // on a distro-specific admin group (`sudo` on Debian/Ubuntu vs `wheel` on
    // Rocky/Fedora) — mirroring what the baked account used to get.
    // `lock_passwd: true` keeps it password-less (key/autologin only). The
    // operation is idempotent: cloud-init creates the user if absent and
    // reconciles it if present, so this is safe both for images that still bake
    // the account and for images that no longer do.
    //
    // `- default` stays so the distro's own account (`ubuntu` here) still gets
    // created too. The SSH key MUST land on `ci_user` (`delonix`), not on that
    // default user — scoping it under this entry targets the right account. This
    // was a live bug: a bare top-level `ssh_authorized_keys:` reached only the
    // default distro user, so `delonix cluster kubeadm` failed "SSH did not
    // respond within --boot-timeout" even though the VM was up and the key
    // installed — just onto `ubuntu`, not `delonix`.
    out.push_str("users:\n");
    out.push_str("  - default\n");
    out.push_str(&format!("  - name: {ci_user}\n"));
    out.push_str("    sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n");
    out.push_str("    shell: /bin/bash\n");
    out.push_str("    lock_passwd: true\n");
    if !ssh_keys.is_empty() {
        out.push_str("    ssh_authorized_keys:\n");
        for k in ssh_keys {
            out.push_str(&format!("      - {k}\n"));
        }
    }
    // Auto-login on the serial console (ttyS0) as the golden's user: `vm console`
    // enters directly, without asking for a password (user's choice — a dev VM's
    // serial console is local access, like in multipass/kind). Without this,
    // cloud-init reconfigures the getty and the console asks for login.
    //
    // In `bootcmd`, and NEVER in `write_files`/`runcmd`. cloud-init merges this
    // user-data OVER the image's own `/etc/cloud/cloud.cfg.d`, key by key, and a
    // list in user-data replaces the image's list whole. So a `runcmd` here threw
    // away the `runcmd` an image bakes with `vm.yaml`'s `cloud_init:` or a
    // VMfile's `COPY … /etc/cloud/cloud.cfg.d/` — every application template's
    // way to install and start its service. Measured 2026-12-15 in a throwaway
    // VM: the guest came up, its network too, and the service never existed.
    // The image keeps `write_files` and `runcmd`; the engine takes `bootcmd`.
    //
    // `bootcmd` runs on every boot, early: the drop-in is rewritten each time with
    // the same bytes, and the restart is `--no-block` because a `systemctl` that
    // waits for a job during boot can wait for the boot itself.
    let dropin_dir = "/etc/systemd/system/serial-getty@ttyS0.service.d";
    let exec = format!(
        "ExecStart=-/sbin/agetty --autologin {ci_user} --keep-baud 115200,57600,38400,9600 - $TERM"
    );
    out.push_str("bootcmd:\n");
    out.push_str(&format!("  - mkdir -p {dropin_dir}\n"));
    out.push_str("  - |\n");
    out.push_str(&format!(
        "    printf '%s\\n' '[Service]' 'ExecStart=' {} > {dropin_dir}/autologin.conf\n",
        shell_quote(&exec)
    ));
    out.push_str("  - [ systemctl, daemon-reload ]\n");
    out.push_str("  - [ systemctl, --no-block, restart, serial-getty@ttyS0 ]\n");
    for f in files {
        out.push_str(&format!(
            "  - {}\n",
            yaml_single(&f.script(SEED_FILE_STAMPS))
        ));
    }
    // Mount each 9p volume shared by the domain's `<filesystem>`. The `_netdev`
    // avoids blocking the boot if the share isn't ready; `trans=virtio`
    // + `9p2000.L` is the dialect that libvirt/QEMU expose. This way the guest
    // mounts the NAS/volume WITHOUT the user writing fstab or cloud-init by hand.
    if !volumes.is_empty() {
        out.push_str("mounts:\n");
        for v in volumes {
            let mode = if v.read_only { "ro" } else { "rw" };
            // `mount_path` quoted (validated without `"` in `valid_mount_path`) and
            // `tag` sanitized (`vol_tag`) — the YAML flow sequence doesn't break.
            out.push_str(&format!(
                "  - [ \"{}\", \"{}\", 9p, \"trans=virtio,version=9p2000.L,{mode},_netdev\", \"0\", \"0\" ]\n",
                v.tag, v.mount_path
            ));
        }
    }
    out
}

/// `s` as ONE shell word, single-quoted: nothing inside is expanded (`$TERM`
/// reaches the drop-in as written) and a `'` in a manifest-given account name
/// cannot end the quote.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `s` as one YAML single-quoted scalar: nothing inside is an escape, and the
/// only character to double is `'` itself. The shell line of a [`SeedFile`] is
/// full of `'`, `|` and `&`, which a plain scalar would misread.
fn yaml_single(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn build_meta_data(instance_id: &str, hostname: &str) -> String {
    format!("instance-id: {instance_id}\nlocal-hostname: {hostname}\n")
}

/// The NoCloud `network-config`: DHCP on the primary NIC, matched by **MAC**.
///
/// It used to match by NAME with a glob (`match: {name: "e*"}`), to cover
/// `eth0`/`ens3`/`enp1s0` without knowing which the guest would pick. That
/// works where the renderer is netplan (Ubuntu, Debian) and is BROKEN wherever
/// it is NetworkManager (Fedora, Rocky) — measured, and the cloud-init source
/// says why in one line:
///
/// ```text
/// if if_type == "bridge" or not self.config.has_option(if_type, "mac-address"):
///     self.config["connection"]["interface-name"] = iface["name"]
/// ```
///
/// With no MAC to write, the renderer falls back to naming the interface after
/// the netplan KEY — so a Fedora guest got a keyfile saying
/// `interface-name=eth-all`, NetworkManager waited for a device by that name,
/// and `enp1s0` stayed down forever.
///
/// A MAC is the one thing about the NIC that IS known before the guest exists
/// ([`crate::mac_for`], stamped by both backends), so there is nothing to guess.
///
/// **Scope: the primary NIC only** — that is the interface everything else in
/// this engine depends on (DNS, namespace isolation, `vm ssh`).
pub fn build_network_config(vm_name: &str) -> String {
    format!(
        "version: 2\nethernets:\n  nic0:\n    match:\n      macaddress: \"{}\"\n    dhcp4: true\n",
        mac_for(vm_name)
    )
}

/// Generates (or reuses, via `user_data_override`) the `user-data`/`meta-data`
/// and packages them into a NoCloud ISO with `cloud-localds`. Returns the path.
///
/// `base` is the state root — this used to read a global `state_root()` from the
/// CLI, which is precisely what kept the function trapped in the binary crate.
///
/// SSH keys arrive ALREADY RESOLVED: turning `@~/.ssh/id_ed25519.pub` into a key
/// is CLI convenience, and doing it here would mean the engine reading arbitrary
/// files on behalf of a caller that may not have meant to.
#[allow(clippy::too_many_arguments)]
pub fn generate_seed_iso(
    base: &Path,
    namespace: &str,
    vm_name: &str,
    hostname: Option<&str>,
    ci_user: Option<&str>,
    ssh_keys: &[String],
    user_data_override: Option<&Path>,
    volumes: &[VmVolume],
) -> Result<PathBuf> {
    generate_seed(
        base,
        namespace,
        vm_name,
        hostname,
        ci_user,
        ssh_keys,
        user_data_override,
        volumes,
        SeedFs::Iso9660,
    )
}

/// The filesystem of a NoCloud seed. cloud-init finds either by its `cidata`
/// label; what decides is which one the guest's kernel can mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SeedFs {
    /// ISO 9660 (`seed.iso`): what every distro kernel reads, from a module.
    #[default]
    Iso9660,
    /// VFAT (`seed.img`): for a kernel booted directly with no initrd
    /// (`KERNEL --file=`, ADR-0103). It has no modules to load, so only what
    /// is built in counts — and a microVM kernel builds in VFAT (the EFI
    /// system partition's filesystem) far more often than ISO 9660. Measured:
    /// Cloud Hypervisor's published kernel has `vfat` and no `isofs`, and with
    /// an ISO seed the guest fell back to `DataSourceNone` — no SSH key, no
    /// user-data.
    Vfat,
}

impl SeedFs {
    /// The seed a VM booting `kernel` with `initrd` can read: VFAT when a
    /// kernel is booted directly with no initrd, ISO 9660 otherwise.
    pub fn for_boot(kernel: Option<&str>, initrd: Option<&str>) -> Self {
        match (kernel, initrd) {
            (Some(_), None) => SeedFs::Vfat,
            _ => SeedFs::Iso9660,
        }
    }

    fn file_name(self) -> &'static str {
        match self {
            SeedFs::Iso9660 => "seed.iso",
            SeedFs::Vfat => "seed.img",
        }
    }
}

/// [`generate_seed_iso`] in the filesystem `fs`.
#[allow(clippy::too_many_arguments)]
pub fn generate_seed(
    base: &Path,
    namespace: &str,
    vm_name: &str,
    hostname: Option<&str>,
    ci_user: Option<&str>,
    ssh_keys: &[String],
    user_data_override: Option<&Path>,
    volumes: &[VmVolume],
    fs: SeedFs,
) -> Result<PathBuf> {
    // SECURITY: this runs BEFORE `create()` — which is where `valid_vm_name` is
    // enforced — so a `../../../home/<u>/.ssh` name reached `create_dir_all`/
    // `fs::write` here (seed.iso with fully attacker-controlled content via
    // `--user-data`) before ever hitting that check. Enforce it here too: this
    // function is a path-writing boundary of its own, not just an API consumer
    // of `create()`.
    if !valid_vm_name(vm_name) {
        return Err(Error::InvalidName(format!("invalid VM name: {vm_name:?}")));
    }
    let hostname = hostname.unwrap_or(vm_name).to_string();
    let ci_user = ci_user.unwrap_or(DEFAULT_CI_USER);
    let work_dir = delonix_compute::vm::vms_root(base, namespace).join(vm_name);
    std::fs::create_dir_all(&work_dir)?;

    let user_data_path = work_dir.join("user-data");
    match user_data_override {
        Some(p) => {
            std::fs::copy(p, &user_data_path).map_err(|e| {
                Error::UserDataCopyFailed(format!(
                    "could not copy user-data '{}': {e}",
                    p.display()
                ))
            })?;
        }
        None => {
            let content = build_user_data(&hostname, ci_user, ssh_keys, volumes);
            std::fs::write(&user_data_path, content)?;
        }
    }
    let meta_data_path = work_dir.join("meta-data");
    std::fs::write(&meta_data_path, build_meta_data(vm_name, &hostname))?;

    // network-config (NoCloud v2): DHCP on the primary NIC, matched by MAC.
    let net_cfg_path = work_dir.join("network-config");
    // The guest matches its NIC by the MAC the backend stamped, which is derived
    // from the VM's node-wide identity (`<ns>/<name>`, bare in `default`) — not
    // the bare name — so the network-config of a namespaced VM matches its own
    // NIC and not a homonym's (ADR-0086 D7).
    std::fs::write(
        &net_cfg_path,
        build_network_config(&delonix_compute::vm::scoped_vm_name(namespace, vm_name)),
    )?;

    let iso_path = work_dir.join(fs.file_name());
    // What is there may be a link to a seed in memory: written through, it would
    // leave this one there too.
    if iso_path.is_symlink() {
        std::fs::remove_file(&iso_path)?;
    }
    run_cloud_localds(&work_dir, &iso_path, fs, None)?;
    Ok(iso_path)
}

/// Packs the `user-data`, `meta-data` and `network-config` of `dir` into `out`.
/// `tmp`: where the tool, which copies all three first, may write.
fn run_cloud_localds(dir: &Path, out: &Path, fs: SeedFs, tmp: Option<&Path>) -> Result<()> {
    // ISO 9660 is cloud-localds' default: its command line stays exactly what
    // it has always been, so no older cloud-localds is asked for a flag.
    let fs_args: &[&str] = match fs {
        SeedFs::Iso9660 => &[],
        SeedFs::Vfat => &["--filesystem=vfat"],
    };
    let mut cmd = Command::new("cloud-localds");
    if let Some(dir) = tmp {
        cmd.env("TMPDIR", dir);
    }
    let status = cmd
        .args(fs_args)
        .arg(format!(
            "--network-config={}",
            dir.join("network-config").display()
        ))
        .arg(out)
        .arg(dir.join("user-data"))
        .arg(dir.join("meta-data"))
        .status()
        .map_err(|e| {
            // An ENOENT here is the TOOL missing, not a file — see the class
            // already catalogued in AGENTS.md («the ENOENT of a `Command` is not
            // a missing file»). Saying so beats sending the reader looking for a
            // path that was never named.
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::ToolMissing(
                    "cloud-localds not found — install it (Debian/Ubuntu: `cloud-image-utils`, \
                     Fedora/Rocky: `cloud-utils`), or pass a ready-made seed"
                        .into(),
                )
            } else {
                Error::ToolSpawnFailed(format!("running cloud-localds: {e}"))
            }
        })?;
    if !status.success() {
        return Err(Error::ToolExitFailed(format!(
            "cloud-localds failed (exit {:?})",
            status.code()
        )));
    }
    Ok(())
}

/// The seed of a first boot that carries the client's own data (ADR-0157): kept
/// in memory, with a link to it where [`generate_seed`] would have written it.
pub fn generate_memory_seed(
    base: &Path,
    cfg: &delonix_compute::vm_backend::VmConfig,
    user_data: &UserData,
) -> Result<PathBuf> {
    let memory = delonix_host::memory_dir().ok_or_else(|| {
        Error::NoMemory(format!(
            "VM '{}' was given user-data, which is only kept in memory, and this node has no \
             tmpfs at /run/user/<uid>, /run (as root) or /dev/shm to keep it in",
            cfg.name
        ))
    })?;
    memory_seed_in(&memory, base, cfg, user_data)
}

fn memory_seed_in(
    memory: &Path,
    base: &Path,
    cfg: &delonix_compute::vm_backend::VmConfig,
    user_data: &UserData,
) -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if !valid_vm_name(&cfg.name) {
        return Err(Error::InvalidName(format!(
            "invalid VM name: {:?}",
            cfg.name
        )));
    }
    let namespace = cfg.namespace.as_deref().unwrap_or("default");
    let hostname = cfg.hostname.as_deref().unwrap_or(&cfg.name);
    let fs = SeedFs::for_boot(cfg.kernel.as_deref(), cfg.initrd.as_deref());
    let id: String = delonix_host::random_bytes::<16>()?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let dir = memory.join(format!("{MEMORY_SEED_PREFIX}{id}"));
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    // As root, libvirt runs QEMU as another user, gives it the file, and does not
    // give it the way there. The name is what nobody else knows.
    std::fs::DirBuilder::new()
        .mode(if root { 0o711 } else { 0o700 })
        .create(&dir)?;
    let write = |name: &str, content: &str| -> std::io::Result<()> {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(name))?
            .write_all(content.as_bytes())
    };
    let build = || -> Result<PathBuf> {
        let engine = build_user_data(
            hostname,
            cfg.ci_user.as_deref().unwrap_or(DEFAULT_CI_USER),
            &cfg.ssh_keys,
            &cfg.volumes,
        );
        write("user-data", &with_client_data(&engine, user_data))?;
        write("meta-data", &build_meta_data(&cfg.name, hostname))?;
        let nic = delonix_compute::vm::scoped_vm_name(namespace, &cfg.name);
        write("network-config", &build_network_config(&nic))?;
        // Created first, for its mode: the tool copies over what is there.
        write(fs.file_name(), "")?;
        let seed = dir.join(fs.file_name());
        run_cloud_localds(&dir, &seed, fs, Some(&dir))?;
        for name in ["user-data", "meta-data", "network-config"] {
            std::fs::remove_file(dir.join(name))?;
        }
        let beside = delonix_compute::vm::vms_root(base, namespace).join(&cfg.name);
        std::fs::create_dir_all(&beside)?;
        let link = beside.join(fs.file_name());
        if link.symlink_metadata().is_ok() {
            std::fs::remove_file(&link)?;
        }
        std::os::unix::fs::symlink(&seed, &link)?;
        Ok(link)
    };
    build().inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&dir);
    })
}

/// The engine's data and the client's, as the two parts cloud-init merges in
/// order: a top-level key of the second replaces the first's (measured with
/// cloud-init 26.2, `users` and `bootcmd`). Base64, because cloud-init reads an
/// 8-bit part as Latin-1. Pure.
fn with_client_data(engine: &str, client: &UserData) -> String {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(client.as_str());
    let mut lines = String::with_capacity(encoded.len() + encoded.len() / 76 + 1);
    for (i, c) in encoded.chars().enumerate() {
        if i > 0 && i % 76 == 0 {
            lines.push('\n');
        }
        lines.push(c);
    }
    // `=` never follows `-` in Base64, and the engine writes no such line.
    const B: &str = "=-delonix-=";
    format!(
        "Content-Type: multipart/mixed; boundary=\"{B}\"\nMIME-Version: 1.0\n\n\
         --{B}\nContent-Type: text/cloud-config; charset=\"utf-8\"\n\n{engine}\n\
         --{B}\nContent-Type: text/plain; charset=\"utf-8\"\n\
         Content-Transfer-Encoding: base64\n\n{lines}\n--{B}--\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_goes_to_the_golden_account_and_not_the_distro_default() {
        let ud = build_user_data("no1", DEFAULT_CI_USER, &["ssh-ed25519 AAAA".into()], &[]);
        // The `- default` stays so the distro's own account keeps existing; the
        // key is what has to land on the account `cluster kubeadm` uses.
        assert!(ud.contains("  - default\n"), "{ud}");
        assert!(ud.contains("  - name: delonix\n"), "{ud}");
        // The `delonix` account is CREATED from scratch by cloud-init, with
        // passwordless sudo (no reliance on a distro group), a shell and no password.
        assert!(
            ud.contains("    sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n"),
            "{ud}"
        );
        assert!(ud.contains("    shell: /bin/bash\n"), "{ud}");
        assert!(ud.contains("    lock_passwd: true\n"), "{ud}");
        let keys_at = ud.find("ssh_authorized_keys").unwrap();
        let user_at = ud.find("  - name: delonix").unwrap();
        assert!(
            user_at < keys_at,
            "the key slipped out from under the account:\n{ud}"
        );
    }

    /// `ci_user` governs the TWO things that depend on the account — the key and
    /// the serial-console autologin. Having one without the other gives a VM you
    /// get into over SSH but not the console, or the other way around.
    #[test]
    fn the_ci_user_governs_the_key_and_the_autologin() {
        let ud = build_user_data("no1", "operador", &["ssh-ed25519 AAAA".into()], &[]);
        assert!(ud.contains("  - name: operador\n"), "{ud}");
        assert!(ud.contains("--autologin operador "), "{ud}");
        assert!(
            !ud.contains("delonix"),
            "the old account was left behind:\n{ud}"
        );
    }

    /// Even WITHOUT keys the `users:` block exists and CREATES the `delonix`
    /// account (sudo/shell/lock_passwd) — this is what lets the image stop baking
    /// the account in and lets the console autologin enter passwordless on a keyless VM.
    #[test]
    fn without_keys_the_delonix_account_is_still_created() {
        let ud = build_user_data("no1", DEFAULT_CI_USER, &[], &[]);
        assert!(ud.contains("users:\n"), "{ud}");
        assert!(ud.contains("  - name: delonix\n"), "{ud}");
        assert!(
            ud.contains("    sudo: \"ALL=(ALL) NOPASSWD:ALL\"\n"),
            "{ud}"
        );
        assert!(ud.contains("    shell: /bin/bash\n"), "{ud}");
        assert!(ud.contains("    lock_passwd: true\n"), "{ud}");
        // Without keys there is no `ssh_authorized_keys`, but the account is still created.
        assert!(!ud.contains("ssh_authorized_keys"), "{ud}");
        assert!(ud.contains("--autologin delonix "), "{ud}");
    }

    /// The seed leaves `runcmd` and `write_files` to the IMAGE. cloud-init lets
    /// user-data replace those lists of `/etc/cloud/cloud.cfg.d` whole, so a seed
    /// that wrote either one erased the service a template's baked `cloud_init:`
    /// installs — measured in a throwaway VM on 2026-12-15.
    #[test]
    fn the_seed_leaves_runcmd_and_write_files_to_the_image() {
        let vols = [VmVolume {
            tag: "data".into(),
            source: "/srv/data".into(),
            mount_path: "/mnt/data".into(),
            read_only: false,
        }];
        for ud in [
            build_user_data("no1", DEFAULT_CI_USER, &[], &[]),
            build_user_data("no1", "ops", &["ssh-ed25519 AAAA".into()], &vols),
        ] {
            let top: Vec<&str> = ud
                .lines()
                .filter(|l| !l.starts_with([' ', '#', '-']) && l.contains(':'))
                .map(|l| l.split(':').next().unwrap())
                .collect();
            for key in ["runcmd", "write_files"] {
                assert!(!top.contains(&key), "the seed claims `{key}`:\n{ud}");
            }
            assert!(top.contains(&"bootcmd"), "{ud}");
        }
    }

    /// The `bootcmd` line, run by a real shell, writes the drop-in the getty
    /// reads: `$TERM` as written (agetty's own argument, not the shell's), and an
    /// account name with a quote kept inside its word.
    #[test]
    fn the_bootcmd_writes_the_autologin_dropin_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        for user in ["delonix", "o'neil"] {
            let ud = build_user_data("no1", user, &[], &[]);
            let line = ud
                .lines()
                .find(|l| l.trim_start().starts_with("printf "))
                .unwrap_or_else(|| panic!("no printf line:\n{ud}"))
                .trim_start();
            let out = dir.path().join("autologin.conf");
            let cmd = line.replace(
                "/etc/systemd/system/serial-getty@ttyS0.service.d/autologin.conf",
                &out.display().to_string(),
            );
            let st = std::process::Command::new("sh")
                .args(["-c", &cmd])
                .env("TERM", "SHELL-EXPANDED")
                .status()
                .unwrap();
            assert!(st.success(), "{cmd}");
            assert_eq!(
                std::fs::read_to_string(&out).unwrap(),
                format!(
                    "[Service]\nExecStart=\nExecStart=-/sbin/agetty --autologin {user} --keep-baud 115200,57600,38400,9600 - $TERM\n"
                )
            );
        }
    }

    /// A seed file rides in `bootcmd`, never in `write_files` (which would
    /// erase the image's own list), and the document without one is byte for
    /// byte what it always was.
    #[test]
    fn a_seed_file_rides_in_bootcmd_and_leaves_write_files_to_the_image() {
        let f = SeedFile::new("/etc/delonix/admin-password", "s3cret-it's-$HOME").unwrap();
        let with =
            build_user_data_with_files("no1", DEFAULT_CI_USER, &[], &[], std::slice::from_ref(&f));
        let without = build_user_data("no1", DEFAULT_CI_USER, &[], &[]);
        assert_eq!(
            without,
            build_user_data_with_files("no1", DEFAULT_CI_USER, &[], &[], &[])
        );
        let top: Vec<&str> = with
            .lines()
            .filter(|l| !l.starts_with([' ', '#', '-']) && l.contains(':'))
            .map(|l| l.split(':').next().unwrap())
            .collect();
        assert!(!top.contains(&"write_files"), "{with}");
        // The one line it added is the last item of `bootcmd`, which is the
        // last key: everything else is unchanged.
        let added: Vec<&str> = with
            .lines()
            .filter(|l| !without.lines().any(|w| w == *l))
            .collect();
        assert_eq!(added.len(), 1, "{with}");
        assert!(added[0].starts_with("  - '[ -e "), "{}", added[0]);
        assert_eq!(with.lines().last(), Some(added[0]));
    }

    /// The line, run by a real shell: the content arrives byte for byte with
    /// one newline, mode 0600, and a second boot after the guest deleted the
    /// file does NOT write it back.
    #[test]
    fn a_seed_file_is_written_once_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("etc/delonix/admin-password");
        let stamps = dir.path().join("stamps");
        let content = r#"a'b"c$HOME\n`x` %s"#;
        let f = SeedFile::new(&target.display().to_string(), content).unwrap();
        let line = f.script(&stamps.display().to_string());
        let run = || {
            let st = std::process::Command::new("sh")
                .args(["-c", &line])
                .status()
                .unwrap();
            assert!(st.success(), "{line}");
        };
        run();
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            format!("{content}\n")
        );
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{mode:o}");
        std::fs::remove_file(&target).unwrap();
        run();
        assert!(!target.exists(), "the second boot wrote the file back");
    }

    #[test]
    fn a_seed_file_refuses_what_its_line_could_not_carry() {
        assert!(SeedFile::new("etc/x", "v").is_err());
        assert!(SeedFile::new("/etc/", "v").is_err());
        assert!(SeedFile::new("/etc/x\ny", "v").is_err());
        assert!(SeedFile::new("/etc/x", "").is_err());
        assert!(SeedFile::new("/etc/x", "a\nb").is_err());
        assert!(SeedFile::new("/etc/x", "a\rb").is_err());
        assert!(SeedFile::new("/etc/x", "v").is_ok());
    }

    /// The generated `users:` block does not break lines: the list entry comes
    /// with 2 spaces and the map fields (`sudo`/`shell`/`lock_passwd`/keys) with 4,
    /// consecutively. A broken line (from a wrapped `format!`) would break this
    /// indentation and make the YAML invalid for cloud-init.
    #[test]
    fn the_users_block_has_consistent_indentation() {
        let ud = build_user_data("no1", DEFAULT_CI_USER, &["ssh-ed25519 AAAA".into()], &[]);
        let lines: Vec<&str> = ud.lines().collect();
        let users_at = lines.iter().position(|l| *l == "users:").unwrap();
        assert_eq!(lines[users_at + 1], "  - default");
        assert_eq!(lines[users_at + 2], "  - name: delonix");
        assert_eq!(lines[users_at + 3], "    sudo: \"ALL=(ALL) NOPASSWD:ALL\"");
        assert_eq!(lines[users_at + 4], "    shell: /bin/bash");
        assert_eq!(lines[users_at + 5], "    lock_passwd: true");
        assert_eq!(lines[users_at + 6], "    ssh_authorized_keys:");
        assert_eq!(lines[users_at + 7], "      - ssh-ed25519 AAAA");
        // The document always ends with a newline (no line is left dangling).
        assert!(ud.ends_with('\n'), "{ud}");
    }

    /// The `network-config` matches by MAC and NEVER by name — that is what lets
    /// the same file serve netplan and NetworkManager (see the doc-comment).
    #[test]
    fn the_network_matches_by_mac_and_never_by_name() {
        let nc = build_network_config("no1");
        assert!(nc.contains("macaddress:"), "{nc}");
        assert!(
            !nc.contains("name:"),
            "it went back to matching by name:\n{nc}"
        );
        assert!(nc.contains(&mac_for("no1")), "{nc}");
    }

    /// Each 9p volume becomes a `mounts:` line — that is what lets the guest
    /// mount the volume/NAS without anyone writing fstab by hand.
    #[test]
    fn with_volumes_it_injects_the_9p_mounts() {
        let vols = vec![
            VmVolume {
                tag: "dados".into(),
                source: "/srv/dados".into(),
                mount_path: "/mnt/dados".into(),
                read_only: false,
            },
            VmVolume {
                tag: "ro".into(),
                source: "/srv/ro".into(),
                mount_path: "/mnt/ro".into(),
                read_only: true,
            },
        ];
        let ud = build_user_data("myvm", DEFAULT_CI_USER, &[], &vols);
        assert!(ud.contains("mounts:\n"), "{ud}");
        assert!(
            ud.contains("[ \"dados\", \"/mnt/dados\", 9p, \"trans=virtio,version=9p2000.L,rw,_netdev\", \"0\", \"0\" ]"),
            "{ud}"
        );
        assert!(
            ud.contains("[ \"ro\", \"/mnt/ro\", 9p, \"trans=virtio,version=9p2000.L,ro,_netdev\", \"0\", \"0\" ]"),
            "{ud}"
        );
        // No volumes → no section at all.
        assert!(!build_user_data("myvm", DEFAULT_CI_USER, &[], &[]).contains("mounts:"));
    }

    #[test]
    fn the_meta_data_has_instance_id_and_hostname() {
        assert_eq!(
            build_meta_data("vm-1", "myvm"),
            "instance-id: vm-1\nlocal-hostname: myvm\n"
        );
    }

    /// A VM name with traversal is refused BEFORE anything is written — this
    /// function is a write boundary in its own right.
    fn client(text: &str) -> UserData {
        UserData::new(text.into()).unwrap()
    }

    #[test]
    fn the_client_part_comes_second_and_encoded() {
        let text = format!("#cloud-config\nnote: ção {}\n", "x".repeat(200));
        let doc = with_client_data("#cloud-config\nhostname: web\n", &client(&text));
        let parts: Vec<&str> = doc.split("--=-delonix-=").collect();
        assert_eq!(parts.len(), 4, "{doc}");
        assert!(parts[1].contains("text/cloud-config") && parts[1].contains("hostname: web"));
        let encoded = parts[2].split("\n\n").nth(1).unwrap();
        assert!(encoded.lines().all(|l| l.len() <= 76), "{encoded}");
        use base64::Engine;
        let back = base64::engine::general_purpose::STANDARD
            .decode(encoded.replace('\n', ""))
            .unwrap();
        assert_eq!(back, text.as_bytes());
        assert_eq!(parts[3], "--\n");
    }

    #[test]
    fn user_data_the_guest_would_ignore_is_refused_and_never_shown() {
        for bad in [
            "",
            "hello",
            " #cloud-config",
            "Content-Type: multipart/mixed",
        ] {
            assert!(UserData::new(bad.into()).is_err(), "{bad:?}");
        }
        let long = format!("#!/bin/sh\n{}", "x".repeat(UserData::MAX_BYTES));
        assert!(UserData::new(long).is_err());
        let refused = UserData::new("password: hunter2".into()).unwrap_err();
        assert!(!refused.contains("hunter2"), "{refused}");
        let shown = format!("{:?}", client("#!/bin/sh\nhunter2"));
        assert_eq!(shown, "UserData(17 bytes)");
    }

    /// ADR-0157 D3: nothing of the client's is written under the state root,
    /// and what is in memory is one file its owner reads.
    #[test]
    fn a_seed_with_client_data_leaves_only_a_link_on_disk() {
        use std::os::unix::fs::PermissionsExt;
        let (state, memory) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cfg = delonix_compute::vm_backend::VmConfig {
            name: "web".into(),
            ..Default::default()
        };
        let made = memory_seed_in(
            memory.path(),
            state.path(),
            &cfg,
            &client("#!/bin/sh\necho hunter2\n"),
        );
        let link = match made {
            Err(Error::ToolMissing(_)) => {
                // Without the tool there is still something to hold it to.
                assert_eq!(std::fs::read_dir(memory.path()).unwrap().count(), 0);
                assert_eq!(std::fs::read_dir(state.path()).unwrap().count(), 0);
                return;
            }
            made => made.unwrap(),
        };
        assert_eq!(link, state.path().join("vms/web/seed.iso"));
        let seed = std::fs::read_link(&link).unwrap();
        let dir = seed.parent().unwrap();
        assert!(dir.starts_with(memory.path()));
        let held: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        assert_eq!(held.len(), 1, "{held:?}");
        let mode = std::fs::metadata(&seed).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(std::fs::metadata(&seed).unwrap().len() > 0);
        let beside: Vec<_> = std::fs::read_dir(link.parent().unwrap()).unwrap().collect();
        assert_eq!(beside.len(), 1, "{beside:?}");

        // The next one is an ordinary file, not written through the link.
        generate_seed_iso(state.path(), "default", "web", None, None, &[], None, &[]).unwrap();
        assert!(!link.is_symlink() && link.is_file());
        assert!(
            seed.exists(),
            "freeing it is the engine's, not the builder's"
        );
    }

    #[test]
    fn a_name_with_traversal_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let bad = "../../../etc/delonix-teste";
        assert!(generate_seed_iso(base, "default", bad, None, None, &[], None, &[]).is_err());
        assert!(!base.join("vms").join(bad).exists());
    }

    /// A kernel booted directly with no initrd gets a VFAT seed; anything
    /// else keeps the ISO 9660 one every distro kernel reads.
    #[test]
    fn a_kernel_with_no_initrd_gets_a_vfat_seed() {
        assert_eq!(SeedFs::for_boot(Some("/k"), None), SeedFs::Vfat);
        assert_eq!(SeedFs::for_boot(Some("/k"), Some("/i")), SeedFs::Iso9660);
        assert_eq!(SeedFs::for_boot(None, None), SeedFs::Iso9660);
        assert_eq!(SeedFs::default(), SeedFs::Iso9660);
    }

    /// The VFAT seed for real, when this machine has `cloud-localds` and the
    /// VFAT tools it calls (`mkfs.vfat`, `mcopy`): a FAT filesystem labelled
    /// `cidata`, written as `seed.img`. Skipped, not failed, without them.
    #[test]
    fn a_vfat_seed_is_a_fat_filesystem_labelled_cidata() {
        let have = |t: &str| {
            std::process::Command::new("sh")
                .args(["-c", &format!("command -v {t}")])
                .output()
                .is_ok_and(|o| o.status.success())
        };
        if !["cloud-localds", "mkfs.vfat", "mcopy"]
            .iter()
            .all(|t| have(t))
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let keys = vec!["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEz test".to_string()];
        let p = generate_seed(
            tmp.path(),
            "default",
            "kf",
            None,
            None,
            &keys,
            None,
            &[],
            SeedFs::Vfat,
        )
        .unwrap();
        assert_eq!(p.file_name().unwrap(), "seed.img");
        let b = std::fs::read(&p).unwrap();
        let boot = &b[..512.min(b.len())];
        assert!(
            boot.windows(3).any(|w| w == b"FAT"),
            "not a FAT boot sector"
        );
        assert!(
            boot.windows(6).any(|w| w.eq_ignore_ascii_case(b"cidata")),
            "no cidata label"
        );
    }
}
