//! The Windows host: a dedicated WSL2 distribution (ADR-0148).
//!
//! The guest is a distribution of its own, `delonix-<name>`, never the operator's
//! Ubuntu: `machine rm` deletes a disk, and it must only ever be one this client
//! created.

use std::path::{Path, PathBuf};
use std::process::Command;

use delonix_model::Error;
use delonix_provider_wsl::{guest_path, Session, Wsl};

use crate::linux::{self, engine_command, installer_script};
use crate::machine::{self, Amd64, Config, Paths};
use crate::{machine_not_running, no_such_machine, MachineCmd, MountCmd, Result};

/// The pinned rootfs: file name, URL, SHA-256.
///
/// Canonical's own WSL images, the ones Microsoft's `DistributionInfo.json`
/// names. The digest is here and not fetched beside the download, for the reason
/// `provision::IMAGE_SHA512` gives.
pub struct Rootfs {
    pub name: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
}

/// The rootfs for a host architecture. WSL runs the host's own, so an ARM laptop
/// gets an arm64 guest and nothing is emulated.
pub fn rootfs_for(arch: &str) -> Option<Rootfs> {
    match arch {
        "x86_64" => Some(Rootfs {
            name: "ubuntu-26.04.1-wsl-amd64.wsl",
            url: "https://releases.ubuntu.com/26.04.1/ubuntu-26.04.1-wsl-amd64.wsl",
            sha256: "48d56724b5c8e60f24893e83e73bbb58c60b3ca22fba3da977075420acd54104",
        }),
        "aarch64" => Some(Rootfs {
            name: "ubuntu-26.04.1-wsl-arm64.wsl",
            url:
                "https://cdimages.ubuntu.com/releases/26.04.1/release/ubuntu-26.04.1-wsl-arm64.wsl",
            sha256: "c7d893d7ccb291009e6096c5a946937337b6fd4c426f11b6541f6cd2bf894f7d",
        }),
        _ => None,
    }
}

pub fn dispatch(action: MachineCmd) -> Result<i32> {
    Host::new()?.dispatch(action)
}

pub fn forward(name: &str, argv: &[String]) -> Result<i32> {
    Host::new()?.forward(name, argv)
}

/// Whether this machine is up.
pub fn is_running(name: &str) -> Result<bool> {
    Host::new()?.running(name)
}

/// The engine's path in this guest.
pub fn engine_of(name: &str) -> Result<String> {
    Ok(engine_command(&Host::new()?.resolve(name)?.1))
}

/// Run a script in the guest and return whether it worked and what it printed.
pub fn guest_script(name: &str, script: &str) -> Result<(bool, String)> {
    let h = Host::new()?;
    let (_, cfg) = h.resolve(name)?;
    let s = Session {
        user: Some(&cfg.guest_user),
        dir: None,
    };
    h.wsl
        .capture(&distro(name), s, &words(&["bash", "-lc", script]))
        .map_err(from_wsl)
}

/// Nothing more to ask of a client here than that it starts.
pub fn refuse_client(_exe: &Path) -> Option<String> {
    None
}

/// What this host is made of, as values, so a test can give a stand-in for WSL
/// and a state root of its own.
struct Host {
    wsl: Wsl,
    root: PathBuf,
}

fn distro(name: &str) -> String {
    format!("delonix-{name}")
}

fn from_wsl(e: delonix_provider_wsl::Error) -> Error {
    use delonix_provider_wsl::Error as W;
    match e {
        W::Unavailable(m) => Error::Unavailable(m),
        W::Refused { context, detail } => Error::Unavailable(format!("{context}: {detail}")),
        W::Io(io) => Error::Io(io),
    }
}

/// A setting that WSL owns for ALL distributions, or gives without being asked.
fn not_ours(what: &str, why: &str) -> Error {
    Error::Invalid(format!("{what}: {why}"))
}

const GLOBAL_LIMITS: &str = "WSL2 gives every distribution one shared virtual machine, sized in \
     `%UserProfile%\\.wslconfig` ([wsl2] processors=, memory=), not per guest";

const DRIVES: &str = "Windows drives are already mounted in the guest (C:\\ is /mnt/c), and \
     `-v C:\\path:/in/container` is translated";

const NO_DOCKER_API: &str = "the Docker API is not served to Windows yet: it needs a named pipe, \
     and this client only knows unix sockets. Inside the guest: `delonix serve docker-api`";

/// The script that turns a stock rootfs into the guest: the account, the
/// packages the rootless engine needs, and systemd.
fn provision_script(user: &str) -> String {
    format!(
        "set -e; export DEBIAN_FRONTEND=noninteractive; \
         id {user} >/dev/null 2>&1 || useradd --create-home --shell /bin/bash {user}; \
         printf '%s\\n' '{user} ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/90-delonix; \
         chmod 0440 /etc/sudoers.d/90-delonix; \
         printf '%s\\n' '[boot]' 'systemd=true' '[user]' 'default={user}' \
           '[interop]' 'appendWindowsPath=false' > /etc/wsl.conf; \
         printf '%s\\n' br_netfilter > /etc/modules-load.d/delonix.conf; \
         printf '%s\\n' 'net.bridge.bridge-nf-call-iptables = 1' \
           'net.bridge.bridge-nf-call-ip6tables = 1' > /etc/sysctl.d/99-delonix-bridge.conf; \
         printf '%s\\n' 'fs.inotify.max_user_instances = 8192' \
           'fs.inotify.max_user_watches = 1048576' > /etc/sysctl.d/99-delonix-inotify.conf; \
         apt-get update -q; \
         apt-get install -y -q ca-certificates conntrack curl iproute2 nftables slirp4netns uidmap"
    )
}

/// Translate the host side of `-v C:\src:/src` into the guest's name for it.
///
/// Only the value of a volume flag: rewriting everything that looks like a drive
/// path would corrupt an argument meant for the program in the container.
fn translate_volumes(argv: &[String]) -> Vec<String> {
    fn value(v: &str) -> Option<String> {
        // The drive's own colon is not the separator.
        let cut = v.get(2..)?.find(':')? + 2;
        Some(format!("{}{}", guest_path(&v[..cut])?, &v[cut..]))
    }
    let mut next = false;
    argv.iter()
        .map(|a| {
            if std::mem::take(&mut next) {
                return value(a).unwrap_or_else(|| a.clone());
            }
            if a == "-v" || a == "--volume" {
                next = true;
            } else if let Some(v) = a.strip_prefix("--volume=").and_then(value) {
                return format!("--volume={v}");
            }
            a.clone()
        })
        .collect()
}

impl Host {
    fn new() -> Result<Self> {
        Ok(Self {
            wsl: Wsl::default(),
            root: machine::state_root()?,
        })
    }

    fn dispatch(&self, action: MachineCmd) -> Result<i32> {
        match action {
            MachineCmd::Init {
                name,
                cpus,
                memory,
                disk: _,
                guest_user,
                no_start,
                mounts,
                share_home: _, // every drive already is
                amd64,
                docker_api,
            } => {
                if cpus.is_some() || memory.is_some() {
                    return Err(not_ours("--cpus/--memory", GLOBAL_LIMITS));
                }
                if !mounts.is_empty() {
                    return Err(not_ours("--mount", DRIVES));
                }
                if docker_api {
                    return Err(Error::Unavailable(NO_DOCKER_API.into()));
                }
                self.init(&name, &guest_user, !no_start, amd64)
            }
            MachineCmd::Set {
                name,
                cpus,
                memory,
                amd64,
                docker_api,
            } => {
                if cpus.is_some() || memory.is_some() {
                    return Err(not_ours("--cpus/--memory", GLOBAL_LIMITS));
                }
                if docker_api == Some(true) {
                    return Err(Error::Unavailable(NO_DOCKER_API.into()));
                }
                let (paths, mut cfg) = self.resolve(&name)?;
                if let Some(a) = amd64 {
                    cfg.amd64 = a;
                }
                cfg.save(&paths.config())?;
                Ok(0)
            }
            MachineCmd::Start { name } => self.start(&name),
            MachineCmd::Stop { name, force } => self.stop(&name, force),
            MachineCmd::Rm { name, force } => self.rm(&name, force),
            MachineCmd::Mount {
                action: MountCmd::Ls { .. },
            } => {
                println!("{DRIVES}");
                Ok(0)
            }
            MachineCmd::Mount { .. } => Err(not_ours("mount", DRIVES)),
            MachineCmd::Ports { name } => {
                self.resolve(&name)?;
                println!("WSL2 publishes every port the guest listens on at localhost");
                Ok(0)
            }
            MachineCmd::Ls => self.ls(),
            MachineCmd::Status { name } => self.status(&name),
            MachineCmd::Ssh { name, args } => self.run(&name, &args),
            MachineCmd::Exec { name, args } => self.forward(&name, &args),
            MachineCmd::Console { .. } => Err(Error::Unavailable(
                "WSL2 does not expose a guest's serial console; `wsl --shutdown` followed by \
                 `delonix machine start` is the way out of a guest that does not answer"
                    .into(),
            )),
            MachineCmd::Doctor => self.doctor(),
            MachineCmd::Vmm { .. } => Err(Error::Invalid(
                "there is no supervisor on Windows: WSL holds the guest".into(),
            )),
        }
    }

    fn resolve(&self, name: &str) -> Result<(Paths, Config)> {
        machine::valid_name(name)?;
        let paths = Paths::new(&self.root, name);
        let cfg = Config::load(&paths.config()).map_err(|e| match e {
            Error::NotFound(_) => no_such_machine(name),
            other => other,
        })?;
        Ok((paths, cfg))
    }

    fn running(&self, name: &str) -> Result<bool> {
        let d = distro(name);
        Ok(self
            .wsl
            .list(true)
            .map_err(from_wsl)?
            .iter()
            .any(|x| x == &d))
    }

    fn init(&self, name: &str, user: &str, start: bool, amd64: Amd64) -> Result<i32> {
        machine::valid_name(name)?;
        // It is written into a root script and a sudoers file.
        if user.is_empty()
            || !user
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(Error::Invalid(format!("not a usable account: {user:?}")));
        }
        // Before the download: `wsl.exe` also exists on a Windows without WSL,
        // where listing answers "nothing" and only the import would fail.
        self.wsl.version().map_err(from_wsl)?;
        let paths = Paths::new(&self.root, name);
        let d = distro(name);
        if paths.config().exists() || self.wsl.list(false).map_err(from_wsl)?.contains(&d) {
            return Err(Error::Conflict(format!(
                "machine {name:?} already exists — `delonix machine rm --name {name}` first"
            )));
        }
        let base = rootfs_for(std::env::consts::ARCH).ok_or_else(|| {
            Error::Unavailable(format!(
                "no guest image for {} hosts",
                std::env::consts::ARCH
            ))
        })?;
        let tar = ensure_rootfs(&self.root, &base)?;
        std::fs::create_dir_all(&paths.dir)?;
        eprintln!("importing {d} into WSL2");
        self.wsl.import(&d, &paths.dir, &tar).map_err(from_wsl)?;
        Config {
            name: name.into(),
            cpus: 0,
            memory_bytes: 0,
            disk_bytes: 0,
            mac: String::new(),
            guest_user: user.into(),
            image: base.name.into(),
            seeded: false,
            engine: String::new(),
            mounts: Vec::new(),
            amd64,
            docker_api: false,
        }
        .save(&paths.config())?;
        if start {
            self.start(name)
        } else {
            Ok(0)
        }
    }

    /// Resumable, like the macOS one: whatever provisioning did not finish is
    /// finished here.
    fn start(&self, name: &str) -> Result<i32> {
        let (paths, mut cfg) = self.resolve(name)?;
        let d = distro(name);
        let root = Session {
            user: Some("root"),
            dir: None,
        };
        if !cfg.seeded {
            eprintln!("preparing the guest");
            let script = provision_script(&cfg.guest_user);
            self.must(&d, root, &["sh", "-c", &script], "preparing the guest")?;
            // `wsl.conf` is read when the distribution starts.
            self.wsl.terminate(&d).map_err(from_wsl)?;
        }
        if !self.running(name)? {
            self.wsl.hold(&d).map_err(from_wsl)?;
        }
        // Also what waits for the boot. `degraded` is a guest that is up with one
        // unit failed, so the exit code is not a verdict.
        let _ = self.wsl.capture(
            &d,
            root,
            &words(&["systemctl", "is-system-running", "--wait"]),
        );
        let (ok, uname) = self
            .wsl
            .capture(&d, root, &words(&["uname", "-r"]))
            .map_err(from_wsl)?;
        if ok && linux::kernel_supported(&uname) == Some(false) {
            let (a, b) = linux::MIN_GUEST_KERNEL;
            return Err(Error::Unavailable(format!(
                "WSL runs Linux {uname} and the engine needs {a}.{b} or newer: `wsl --update`"
            )));
        }
        if cfg.amd64 != Amd64::Off && std::env::consts::ARCH == "aarch64" {
            if let Err(e) = self.must(
                &d,
                root,
                &["sh", "-c", linux::AMD64_SCRIPT],
                "setting up QEMU",
            ) {
                eprintln!("warning: amd64 images will not run: {e}");
            }
        }
        if !cfg.seeded {
            let version = env!("CARGO_PKG_VERSION");
            eprintln!("installing the engine (v{version}) in the guest");
            let user = Session {
                user: Some(&cfg.guest_user),
                dir: None,
            };
            let argv = words(&["bash", "-lc", &installer_script(version)]);
            let code = self.wsl.run(&d, user, &argv).map_err(from_wsl)?;
            if code != 0 {
                return Err(Error::Unavailable(format!(
                    "the engine installer failed in the guest (exit {code}); \
                     `delonix machine start` tries again"
                )));
            }
            cfg.engine = engine_command(&cfg);
            self.must(&d, user, &[&cfg.engine, "--version"], "asking the engine")?;
            cfg.seeded = true;
            cfg.save(&paths.config())?;
        }
        eprintln!("machine {name:?} is ready");
        Ok(0)
    }

    fn must(&self, d: &str, s: Session, argv: &[&str], what: &str) -> Result<String> {
        match self.wsl.capture(d, s, &words(argv)).map_err(from_wsl)? {
            (true, out) => Ok(out),
            (false, out) => Err(Error::Unavailable(format!("{what} failed: {out}"))),
        }
    }

    fn stop(&self, name: &str, force: bool) -> Result<i32> {
        self.resolve(name)?;
        if !self.running(name)? {
            eprintln!("machine {name:?} is not running");
            return Ok(0);
        }
        let d = distro(name);
        if !force {
            // `terminate` kills. Flushing first is what "clean" can mean here.
            let root = Session {
                user: Some("root"),
                dir: None,
            };
            let _ = self.wsl.capture(&d, root, &words(&["sync"]));
        }
        self.wsl.terminate(&d).map_err(from_wsl)?;
        eprintln!("machine {name:?} is stopped");
        Ok(0)
    }

    fn rm(&self, name: &str, force: bool) -> Result<i32> {
        let (paths, _) = self.resolve(name)?;
        if self.running(name)? && !force {
            return Err(Error::Conflict(format!(
                "machine {name:?} is running — stop it first, or `--force`"
            )));
        }
        let d = distro(name);
        if self.wsl.list(false).map_err(from_wsl)?.contains(&d) {
            self.wsl.unregister(&d).map_err(from_wsl)?;
        }
        std::fs::remove_dir_all(&paths.dir)?;
        eprintln!("removed machine {name:?}");
        Ok(0)
    }

    fn ls(&self) -> Result<i32> {
        println!("{:<20} {:<9} IMAGE", "NAME", "STATE");
        let running = self.wsl.list(true).map_err(from_wsl)?;
        let dir = self.root.join("machines");
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        names.sort();
        for n in names {
            let Ok((_, cfg)) = self.resolve(&n) else {
                continue;
            };
            let up = running.contains(&distro(&n));
            println!(
                "{n:<20} {:<9} {}",
                if up { "Running" } else { "Stopped" },
                cfg.image
            );
        }
        Ok(0)
    }

    fn status(&self, name: &str) -> Result<i32> {
        let (paths, cfg) = self.resolve(name)?;
        let up = self.running(name)?;
        println!("Name:         {name}");
        println!("State:        {}", if up { "Running" } else { "Stopped" });
        println!("Distribution: {}", distro(name));
        println!("Image:        {}", cfg.image);
        println!("Disk:         {}", paths.dir.display());
        println!(
            "Provisioned:  {}",
            if cfg.seeded { "yes" } else { "no (`start`)" }
        );
        Ok(0)
    }

    fn doctor(&self) -> Result<i32> {
        let mut bad = false;
        let mut row = |what: &str, r: std::result::Result<String, String>| {
            bad |= r.is_err();
            let (mark, said) = match r {
                Ok(s) => ("ok  ", s),
                Err(s) => ("MISS", s),
            };
            println!("  {mark}  {what:<22} {said}");
        };
        row("WSL", self.wsl.version().map_err(|e| e.to_string()));
        row(
            "guest image",
            rootfs_for(std::env::consts::ARCH)
                .map(|r| r.name.to_string())
                .ok_or_else(|| format!("none for {}", std::env::consts::ARCH)),
        );
        for tool in ["curl.exe", "certutil.exe"] {
            // Any answer proves it is there; what it answers does not matter.
            let r = Command::new(tool).arg("-?").output();
            row(tool, r.map(|_| "found".into()).map_err(|e| e.to_string()));
        }
        Ok(if bad { 69 } else { 0 })
    }

    fn forward(&self, name: &str, argv: &[String]) -> Result<i32> {
        let (_, cfg) = self.resolve(name)?;
        let full = linux::engine_argv(&engine_command(&cfg), &translate_volumes(argv));
        let code = self.run(name, &full)?;
        if code == 0 {
            if let Some(hint) = linux::host_kubectl_hint(argv) {
                eprintln!("{hint}");
            }
        }
        Ok(code)
    }

    fn run(&self, name: &str, argv: &[String]) -> Result<i32> {
        let (_, cfg) = self.resolve(name)?;
        if !self.running(name)? {
            return Err(machine_not_running(name));
        }
        let dir = std::env::current_dir().ok();
        let s = Session {
            user: Some(&cfg.guest_user),
            dir: dir.as_deref(),
        };
        self.wsl.run(&distro(name), s, argv).map_err(from_wsl)
    }
}

fn words(w: &[&str]) -> Vec<String> {
    w.iter().map(|s| s.to_string()).collect()
}

/// Download the rootfs once and verify it, with the tools Windows ships.
fn ensure_rootfs(root: &Path, r: &Rootfs) -> Result<PathBuf> {
    let dir = root.join("machine-images");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(r.name);
    if !path.exists() {
        eprintln!("downloading {}", r.url);
        let part = path.with_extension("part");
        let st = Command::new("curl.exe")
            .args(["-fL", "--retry", "3", "-C", "-", "-o"])
            .arg(&part)
            .arg(r.url)
            .status()?;
        if !st.success() {
            return Err(Error::Unavailable(format!("could not download {}", r.url)));
        }
        std::fs::rename(&part, &path)?;
    }
    let out = Command::new("certutil.exe")
        .arg("-hashfile")
        .arg(&path)
        .arg("SHA256")
        .output()?;
    if !hash_matches(&String::from_utf8_lossy(&out.stdout), r.sha256) {
        // Left behind, the next run would find it and fail the same way.
        std::fs::remove_file(&path)?;
        return Err(Error::Unavailable(format!(
            "{} does not match its pinned SHA-256; it was deleted",
            path.display()
        )));
    }
    Ok(path)
}

/// `certutil` prints a translated heading, the digest on a line of its own (with
/// spaces between bytes on old versions), and a translated footer.
fn hash_matches(certutil: &str, want: &str) -> bool {
    certutil
        .lines()
        .any(|l| l.replace(' ', "").trim().eq_ignore_ascii_case(want))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::exit_code_for;

    #[test]
    fn both_architectures_have_a_pinned_image_of_their_own() {
        let (a, b) = (
            rootfs_for("x86_64").unwrap(),
            rootfs_for("aarch64").unwrap(),
        );
        assert!(a.name.contains("amd64") && b.name.contains("arm64"));
        assert_ne!(a.sha256, b.sha256);
        for r in [a, b] {
            assert!(r.url.starts_with("https://") && r.url.ends_with(r.name));
            assert_eq!(r.sha256.len(), 64);
        }
        assert!(rootfs_for("x86").is_none());
    }

    #[test]
    fn only_the_host_side_of_a_volume_is_translated() {
        let got = translate_volumes(&words(&[
            "run",
            "-v",
            r"C:\src:/src:ro",
            r"--volume=D:\d:/d",
            "-v",
            "named:/data",
            "img",
            r"C:\left\alone",
        ]));
        assert_eq!(
            got,
            [
                "run",
                "-v",
                "/mnt/c/src:/src:ro",
                "--volume=/mnt/d/d:/d",
                "-v",
                "named:/data",
                "img",
                r"C:\left\alone"
            ]
        );
    }

    #[test]
    fn a_digest_is_found_whatever_language_certutil_speaks() {
        let d = rootfs_for("x86_64").unwrap().sha256;
        assert!(hash_matches(&format!("Hash SHA256 de x:\r\n{d}\r\nOK"), d));
        let spaced: String = d
            .as_bytes()
            .chunks(2)
            .map(|c| format!("{} ", String::from_utf8_lossy(c)))
            .collect();
        assert!(hash_matches(&format!("SHA256:\r\n{spaced}\r\n"), d));
        assert!(!hash_matches("SHA256:\r\n00\r\n", d));
    }

    #[test]
    fn the_guest_gets_systemd_and_an_account_of_its_own() {
        let s = provision_script("delonix");
        assert!(s.contains("systemd=true") && s.contains("default=delonix"));
        assert!(s.contains("uidmap") && s.contains("slirp4netns"));
    }

    /// A child another test forks while the file is being written holds it open for
    /// writing until its own `exec`, and until then Linux refuses to run it
    /// (`ETXTBSY`). Seen in CI, as an exit code of 1 where 69 was expected.
    #[cfg(unix)]
    fn wait_until_executable(script: &Path) {
        for _ in 0..200 {
            match Command::new(script).arg("--list").output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ => return,
            }
        }
        panic!("{} is still busy after 2 s", script.display());
    }

    /// Measured on a Windows 11 without WSL: 394 MB were downloaded first.
    #[cfg(unix)]
    #[test]
    fn init_without_wsl_is_refused_before_anything_is_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        // `false` answers like a `wsl.exe` with nothing behind it, and is not a
        // file this test has just written (see `wait_until_executable`).
        let h = Host {
            wsl: Wsl::at("false"),
            root: root.clone(),
        };
        let e = h.init("t", "delonix", true, Amd64::Off).unwrap_err();
        assert_eq!(exit_code_for(&e), 69);
        assert!(e.to_string().contains("asking WSL for its version"), "{e}");
        assert!(!root.exists(), "something was written before the refusal");
    }

    /// The life of a guest against a stand-in for `wsl.exe` that records what it
    /// was asked and remembers whether the guest is up.
    #[cfg(unix)]
    #[test]
    fn a_guest_is_prepared_restarted_held_used_and_deleted_in_that_order() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        let script = format!(
            "#!/bin/sh\ncd {d}\n[ \"$1\" = --list ] || echo \"$*\" >> log\n\
             case \"$*\" in\n\
             *--running) echo Ubuntu; [ -e up ] && echo delonix-t; exit 0;;\n\
             --list*) echo Ubuntu; echo delonix-t;;\n\
             --terminate*) rm -f up;;\n\
             *infinity) touch up;;\n\
             *uname*) echo 6.6.87.2-microsoft-standard-WSL2;;\n\
             *exit-7) exit 7;;\nesac\n",
            d = dir.path().display()
        );
        std::fs::write(at("wsl"), script).unwrap();
        std::fs::set_permissions(at("wsl"), std::fs::Permissions::from_mode(0o755)).unwrap();
        wait_until_executable(&at("wsl"));
        let h = Host {
            wsl: Wsl::at(at("wsl")),
            root: dir.path().into(),
        };
        let paths = Paths::new(dir.path(), "t");
        std::fs::create_dir_all(&paths.dir).unwrap();
        let record = r#"{"name":"t","cpus":0,"memory_bytes":0,"disk_bytes":0,"mac":"",
            "guest_user":"delonix","image":"i"}"#;
        std::fs::write(paths.config(), record).unwrap();
        let name = || "t".to_string();

        assert_eq!(h.dispatch(MachineCmd::Start { name: name() }).unwrap(), 0);
        for _ in 0..200 {
            if h.running("t").unwrap() {
                break; // `hold` does not wait for its child
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(h.resolve("t").unwrap().1.seeded);
        // The guest command's own exit code comes back.
        assert_eq!(h.forward("t", &words(&["exit-7"])).unwrap(), 7);
        let refused = h.dispatch(MachineCmd::Rm {
            name: name(),
            force: false,
        });
        assert_eq!(exit_code_for(&refused.unwrap_err()), 5);
        h.dispatch(MachineCmd::Stop {
            name: name(),
            force: false,
        })
        .unwrap();
        let stopped = h.forward("t", &words(&["ps"])).unwrap_err();
        assert_eq!(exit_code_for(&stopped), 3);
        h.dispatch(MachineCmd::Rm {
            name: name(),
            force: false,
        })
        .unwrap();
        assert!(!paths.dir.exists());

        let said = std::fs::read_to_string(at("log")).unwrap();
        let steps: Vec<&str> = [
            "useradd",
            "--terminate delonix-t",
            "install.sh",
            "exit-7",
            "--exec sync",
            "--unregister delonix-t",
        ]
        .into_iter()
        .filter(|s| said.contains(s))
        .collect();
        let mut from = 0;
        for s in &steps {
            from += said[from..]
                .find(s)
                .unwrap_or_else(|| panic!("{s} is out of order in:\n{said}"));
        }
        assert_eq!(steps.len(), 6, "{said}");
        // The held session runs beside the rest, so all it owes is to start after
        // the restart: before it, the restart would have ended it.
        let first = |s: &str| said.find(s).unwrap_or_else(|| panic!("no {s} in:\n{said}"));
        assert!(first("--terminate delonix-t") < first("infinity"), "{said}");
        // Never the operator's own distribution.
        assert!(!said.contains("Ubuntu"), "{said}");
    }
}
