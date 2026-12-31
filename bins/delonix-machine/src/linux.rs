//! What every guest needs, whichever hypervisor holds it: the kernel floor, the
//! engine inside, and the interpreter for amd64 binaries.

use crate::machine::Config;

/// The lowest kernel the engine's container path works on.
///
/// Measured, not read: the overlay mount uses overlayfs's incremental
/// `lowerdir+` (ADR-0037), added in 6.5. On 6.1 the kernel logs
/// `overlayfs: unrecognized mount option "lowerdir+=…"` and the engine reports
/// `failed to prepare the rootfs: EINVAL` — a message that names neither the
/// kernel nor the option, which is why this is checked by version up front.
pub const MIN_GUEST_KERNEL: (u32, u32) = (6, 5);

/// Parse the `major.minor` out of a `uname -r`.
///
/// Returns `None` when the string is not a kernel version at all, which is
/// treated as "could not tell" rather than "too old": refusing a guest because
/// its `uname` was unreadable would be a verdict from a failed measurement.
pub fn kernel_version(uname_r: &str) -> Option<(u32, u32)> {
    let mut it = uname_r.trim().split(['.', '-']);
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    Some((major, minor))
}

/// Whether this kernel can run the engine's containers.
pub fn kernel_supported(uname_r: &str) -> Option<bool> {
    kernel_version(uname_r).map(|v| v >= MIN_GUEST_KERNEL)
}

/// Register an interpreter for amd64 binaries in the guest's kernel.
///
/// Debian's package registers itself with the `F` flag, which is what makes it
/// work inside a container: the kernel opens the interpreter at registration, and
/// a container's root has no QEMU in it.
pub const AMD64_SCRIPT: &str = "[ -e /proc/sys/fs/binfmt_misc/qemu-x86_64 ] || \
     { export DEBIAN_FRONTEND=noninteractive; \
       apt-get install -y -q qemu-user-static binfmt-support 2>&1 | tail -n 3; \
       systemctl restart systemd-binfmt; }; \
     [ -e /proc/sys/fs/binfmt_misc/qemu-x86_64 ]";

/// The engine command to run in the guest.
///
/// A machine provisioned before this was recorded falls back to the rootless
/// install's own location, which is where every guest this launcher builds puts
/// it — a bare `delonix` would not do, because such a command gets no PATH.
pub fn engine_command(cfg: &Config) -> String {
    if cfg.engine.is_empty() {
        format!("/home/{}/.local/bin/delonix", cfg.guest_user)
    } else {
        cfg.engine.clone()
    }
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

/// The shell the guest is told to run to install the engine.
///
/// Pure, so what is actually asked of the guest can be asserted instead of
/// read. Five decisions live in this one line:
///
/// * **bash, not `sh`.** The installer uses `set -o pipefail`, which Debian's
///   `/bin/sh` (dash) refuses outright — measured, it died on line 77 with
///   "Illegal option -o pipefail".
/// * **`--version v<x>`**, not the installer's `latest` default. Without it the
///   guest gets whatever the newest release happens to be, which is NOT
///   necessarily this client's version — and a client talking to a different
///   engine is how a capability appears to exist on one side and not the other.
/// * **`--no-vm`, in a guest without `/dev/kvm`.** No VM backend can start there,
///   and installing one is time and disk spent on nothing. The script asks, and not
///   this client, so that an upgrade gives VMs to a machine created without them.
///   WSL may have the device, but `delonix vm` was never measured there.
/// * **`--low-ports`.** The guest is single-tenant and disposable, and its whole
///   purpose is to run this engine rootless — the same reasoning that already
///   applies the sysctl to the project's own rootless VM image. Without it
///   `-p 80:80` fails inside the guest, which is the first thing a Mac user
///   tries.
/// * **`--no-performance`.** Without it the installer asks three questions on
///   `/dev/tty`. A guest behind ssh has none and they are skipped; WSL gives one
///   that nobody answers, and `machine init` never ended. They are about the
///   CPU governor of a real host anyway.
pub fn installer_script(version: &str) -> String {
    format!(
        "set -eu; vm=--no-vm; \
         if [ -e /dev/kvm ] && ! grep -qi microsoft /proc/version; then vm=; fi; \
         curl -fsSL -o /tmp/delonix-install.sh \
           https://github.com/ngolacloud/delonix/releases/download/v{version}/install.sh; \
         bash /tmp/delonix-install.sh --user $vm --low-ports --no-performance --version v{version}"
    )
}

/// The shell that takes a guest's engine to `version`, and what outlives a command
/// with it: the network's control plane and the Docker API unit, which would
/// otherwise keep serving the version that was replaced.
///
/// The installer and not the guest's own `system upgrade`, because it works on a
/// guest of any version, the ones from before that command included.
pub fn upgrade_script(engine: &str, version: &str) -> String {
    format!(
        "exec 2>&1; export PATH={ENGINE_PATH}; ( {install} ) || exit 1; \
         {engine} container ps -a -o json >/dev/null || exit 1; \
         if {engine} net netns status --json | grep -Eq '\"holder_pid\": *[0-9]'; then \
           systemd-run --user --scope --quiet --collect --property=Delegate=yes -- \
             {engine} net netns up || exit 1; fi; \
         systemctl --user try-restart delonix-docker-api.service || true",
        install = installer_script(version)
    )
}

/// After `cluster create`, whose context goes to the guest's `~/.kube/config`: how
/// to reach the cluster with the `kubectl` of this computer. PURE.
pub fn host_kubectl_hint(argv: &[String]) -> Option<String> {
    let [group, verb, rest @ ..] = argv else {
        return None;
    };
    if group != "cluster" || verb != "create" || rest.iter().any(|a| a == "--help" || a == "-h") {
        return None;
    }
    let name = rest
        .iter()
        .enumerate()
        .find_map(|(i, a)| match a.strip_prefix("--name=") {
            Some(n) => Some(n),
            None if a == "--name" => rest.get(i + 1).map(String::as_str),
            None => None,
        })
        .unwrap_or("<name>");
    Some(format!(
        "\nThat kubectl context is in the machine. With the kubectl of this computer:\n\n  \
         delonix cluster kubeconfig {name} > {name}.yaml\n  kubectl --kubeconfig {name}.yaml get nodes"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernel_floor_is_the_one_the_overlay_mount_needs() {
        assert_eq!(
            MIN_GUEST_KERNEL,
            (6, 5),
            "ADR-0037: lowerdir+ landed in 6.5"
        );
        // The measured failing case, and the pinned image's kernel.
        assert_eq!(kernel_supported("6.1.0-56-cloud-arm64"), Some(false));
        assert_eq!(kernel_supported("6.12.48+deb13-arm64"), Some(true));
        assert_eq!(kernel_supported("6.5.0"), Some(true));
        assert_eq!(kernel_supported("7.0.0"), Some(true));
        // Unreadable is "could not tell", never "too old".
        assert_eq!(kernel_supported("linux"), None);
        assert_eq!(kernel_supported(""), None);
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
        // Without /dev/kvm the VM backends cannot run there; with it they are
        // what the guest needs.
        assert!(c.contains("vm=--no-vm; if [ -e /dev/kvm ]"), "{c}");
        assert!(c.contains("--user $vm --low-ports"), "{c}");
        // Nobody is there to answer the installer's questions.
        assert!(c.contains("--no-performance"), "{c}");
        assert!(c.contains("--user"), "a guest engine is installed rootless");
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
    fn upgrading_a_guest_fails_when_the_installer_does_and_moves_what_keeps_running() {
        let s = upgrade_script("/home/d/.local/bin/delonix", "0.4.0");
        assert!(s.contains("--version v0.4.0 ) || exit 1"), "{s}");
        let (install, after) = s.split_once("|| exit 1").unwrap();
        assert!(install.contains("releases/download/v0.4.0/install.sh"));
        assert!(after.contains("net netns up") && after.contains("try-restart"));
    }

    #[test]
    fn the_kubectl_hint_follows_a_create_and_nothing_else() {
        let hint =
            |line: &str| host_kubectl_hint(&line.split(' ').map(String::from).collect::<Vec<_>>());
        assert!(hint("cluster create --name qd --workers 1")
            .unwrap()
            .contains("cluster kubeconfig qd > qd.yaml"));
        assert!(hint("cluster create --name=qd")
            .unwrap()
            .contains(" qd.yaml"));
        assert!(hint("cluster create").unwrap().contains("<name>"));
        for other in ["cluster create --help", "cluster ls", "network create n"] {
            assert_eq!(hint(other), None, "{other}");
        }
    }
}
