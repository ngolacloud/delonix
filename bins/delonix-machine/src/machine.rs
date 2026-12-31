//! Where a machine's state lives, and what it is.
//!
//! One directory per machine under the engine's own state root, so a macOS
//! install keeps its guest beside everything else Delonix owns instead of
//! inventing a second home. Nothing here talks to the hypervisor.

use std::path::{Path, PathBuf};

use delonix_model::Error;
use serde::{Deserialize, Serialize};

type Result<T> = std::result::Result<T, Error>;

/// The machine a bare command acts on, so the common case needs no `--name`.
pub const DEFAULT_NAME: &str = "default";

/// The engine's state root, honouring `DELONIX_ROOT` exactly as the Linux side
/// does. The default is the same `~/.local/share/delonix` a rootless Linux
/// install uses — one layout, two platforms.
pub fn state_root() -> Result<PathBuf> {
    // Windows has no HOME of its own; a shell that sets one (Git Bash) must not
    // move the state away from where PowerShell looks for it.
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    resolve_state_root(std::env::var_os("DELONIX_ROOT"), std::env::var_os(home))
}

/// The decision behind [`state_root`], over values instead of the environment.
///
/// Split out so it can be exercised as data: a test that had to `set_var` to
/// reach this would be writing to the process environment, which is shared
/// state every other test in the binary can see.
fn resolve_state_root(
    root: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    if let Some(r) = root {
        let p = PathBuf::from(r);
        if p.as_os_str().is_empty() {
            // An empty value is a sloppy `DELONIX_ROOT=` in a script, not a
            // request to use `/`. Refusing beats silently writing to the root.
            return Err(Error::Invalid(
                "DELONIX_ROOT is set but empty; unset it or give it a path".into(),
            ));
        }
        return Ok(p);
    }
    let home = home.ok_or_else(|| {
        Error::Invalid("HOME is unset, so the state root cannot be resolved".into())
    })?;
    Ok(PathBuf::from(home).join(".local/share/delonix"))
}

/// The names of the machines on this host, sorted.
pub fn names(root: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(root.join("machines"))
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| Paths::new(root, n).config().is_file())
        .collect();
    v.sort();
    v
}

/// A machine name has to be safe as a single path component: it names a
/// directory under the state root, and `..` there would escape it.
pub fn valid_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "not a usable machine name: {name:?} (letters, digits, '-', '_' and '.'; \
             no leading '-', not '.' or '..')"
        )))
    }
}

/// The paths of one machine. Derived, never stored, so moving the state root
/// moves everything with it.
#[derive(Debug, Clone)]
pub struct Paths {
    pub dir: PathBuf,
}

impl Paths {
    pub fn new(root: &Path, name: &str) -> Self {
        Self {
            dir: root.join("machines").join(name),
        }
    }
    /// The machine's declared shape.
    pub fn config(&self) -> PathBuf {
        self.dir.join("machine.json")
    }
    /// The guest's root disk: a raw image, which is all the framework attaches.
    pub fn disk(&self) -> PathBuf {
        self.dir.join("disk.raw")
    }
    /// The one-time cloud-init seed, dropped after first boot.
    pub fn seed(&self) -> PathBuf {
        self.dir.join("seed.iso")
    }
    /// EFI variables, so boot entries survive a restart.
    pub fn nvram(&self) -> PathBuf {
        self.dir.join("nvram.bin")
    }
    /// The serial console, appended across boots.
    pub fn console(&self) -> PathBuf {
        self.dir.join("console.log")
    }
    /// The supervisor process holding the guest.
    pub fn pid(&self) -> PathBuf {
        self.dir.join("vmm.pid")
    }
    /// What the supervisor itself printed — distinct from the guest's console.
    /// What the supervisor has published on this host, for `machine ports`.
    pub fn ports(&self) -> PathBuf {
        self.dir.join("ports.json")
    }

    /// The engine's Docker API, when `Config::docker_api` asks for it.
    pub fn docker_sock(&self) -> PathBuf {
        self.dir.join("docker.sock")
    }

    pub fn vmm_log(&self) -> PathBuf {
        self.dir.join("vmm.log")
    }
    /// The key this machine is reached with. Per machine, never a user key: a
    /// guest is disposable and must not be able to use the operator's identity.
    pub fn key(&self) -> PathBuf {
        self.dir.join("id_ed25519")
    }
}

/// The declared shape of a machine, written once by `init` and read by
/// everything else. `seeded` is the one mutable bit: it records that cloud-init
/// has already run, so the seed is not re-attached and the provisioning does
/// not run a second time.
/// A host directory shared into the guest over virtiofs (ADR-0111).
///
/// The `tag` is PERSISTED rather than derived on the fly: the guest's systemd
/// mount unit names it, so a tag that changed shape between releases would leave
/// a unit mounting a device that is no longer attached. Derived once, at the
/// moment the mount is declared, and unique within the machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    /// The virtiofs tag. Chosen by `tag_for`, validated by the framework.
    pub tag: String,
    /// The host directory, absolute.
    pub host: PathBuf,
    /// Where it appears inside the guest, absolute.
    pub guest: PathBuf,
    /// Writable from the guest. Absent in a record written before this existed,
    /// which is read-only — the conservative reading of an old record.
    #[serde(default)]
    pub writable: bool,
}

/// The longest virtiofs tag Virtualization.framework accepts, in bytes.
const TAG_MAX: usize = 36;

/// Replace every recorded tag the framework would refuse. True if one changed.
///
/// A record written before tags were bounded can hold one, and that machine
/// cannot boot; `mount rm` needs it booted, so nothing else could repair it.
/// The guest's unit follows, because `start` rewrites it from the record.
pub fn repair_tags(mounts: &mut [Mount]) -> bool {
    let mut changed = false;
    for i in 0..mounts.len() {
        if mounts[i].tag.len() > TAG_MAX {
            let taken: Vec<String> = mounts.iter().map(|m| m.tag.clone()).collect();
            mounts[i].tag = tag_for(&mounts[i].guest, &taken);
            changed = true;
        }
    }
    changed
}

/// What a tag keeps of a path: 36 bytes less `dlx-` and a suffix like `-999`.
const TAG_PATH_MAX: usize = 28;

/// A tag for a guest path: readable, stable, and unique against what is there.
///
/// Readable matters because it is what the operator sees in `findmnt` inside the
/// guest and in the unit's name. `/srv/code` becomes `dlx-srv-code`; a collision
/// (two guest paths that flatten the same way, `/a/b` against `/a-b`) takes a
/// numeric suffix rather than silently sharing a device with another mount.
pub fn tag_for(guest: &Path, taken: &[String]) -> String {
    let flat: String = guest
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    // Virtualization.framework refuses a tag over 36 bytes, and it does so at
    // BOOT: measured, one long path left the machine unable to start. The end of
    // the path is what tells two apart, so that is what is kept, with room for
    // the suffix below.
    let flat = flat.trim_matches('-');
    let flat = flat[flat.len().saturating_sub(TAG_PATH_MAX)..].trim_matches('-');
    let base = format!("dlx-{flat}");
    let base = if base == "dlx-" {
        "dlx-root".to_string()
    } else {
        base
    };
    if !taken.iter().any(|t| t == &base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|c| !taken.iter().any(|t| t == c))
        .unwrap_or(base)
}

/// Read a `--mount` value: `HOST:GUEST[:ro|:rw]`, read-only by default.
///
/// Both paths must be absolute. A relative one is refused rather than resolved,
/// because the value is PERSISTED and later read by a supervisor that does not
/// run in the directory the operator typed it from — the same reason the engine
/// anchors a manifest's relative bind before writing the re-exec spec.
pub fn parse_mount(value: &str) -> Result<(PathBuf, PathBuf, bool)> {
    let parts: Vec<&str> = value.split(':').collect();
    let (host, guest, mode) = match parts.as_slice() {
        [h, g] => (*h, *g, None),
        [h, g, m] => (*h, *g, Some(*m)),
        _ => {
            return Err(Error::Invalid(format!(
                "mount {value:?} is not HOST:GUEST[:ro|:rw]"
            )))
        }
    };
    if host.is_empty() || guest.is_empty() {
        return Err(Error::Invalid(format!("mount {value:?} has an empty path")));
    }
    let writable = match mode {
        None | Some("ro") => false,
        Some("rw") => true,
        Some(other) => {
            return Err(Error::Invalid(format!(
                "mount {value:?}: {other:?} is not a mode; use `ro` or `rw`"
            )))
        }
    };
    let (host, guest) = (PathBuf::from(host), PathBuf::from(guest));
    for (what, p) in [("host", &host), ("guest", &guest)] {
        if !p.is_absolute() {
            return Err(Error::Invalid(format!(
                "mount {value:?}: the {what} path must be absolute, got {}",
                p.display()
            )));
        }
    }
    Ok((host, guest, writable))
}

/// Build the persisted mounts from `--mount` values, assigning each a tag.
///
/// Refuses a duplicate guest path by name: two shares on one mount point is a
/// question with no right answer, and the kernel would simply let the second
/// hide the first.
pub fn mounts_from_args(values: &[String]) -> Result<Vec<Mount>> {
    let mut out: Vec<Mount> = Vec::with_capacity(values.len());
    for v in values {
        let (host, guest, writable) = parse_mount(v)?;
        if let Some(prev) = out.iter().find(|m| m.guest == guest) {
            return Err(Error::Invalid(format!(
                "two mounts share the guest path {}: {} and {}",
                guest.display(),
                prev.host.display(),
                host.display()
            )));
        }
        let taken: Vec<String> = out.iter().map(|m| m.tag.clone()).collect();
        out.push(Mount {
            tag: tag_for(&guest, &taken),
            host,
            guest,
            writable,
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub name: String,
    pub cpus: u32,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
    /// Stable across boots, because the host finds the guest by looking this up
    /// in the shared-network lease table.
    pub mac: String,
    pub guest_user: String,
    /// The base image this guest was built from, for the record.
    pub image: String,
    #[serde(default)]
    pub seeded: bool,
    /// Where the engine actually is INSIDE the guest, resolved once at install
    /// time.
    ///
    /// Not a PATH lookup, because there is no PATH to look in: measured on a
    /// Debian guest, a non-interactive `ssh host -- delonix` gets an **empty**
    /// `PATH` and fails with "command not found", while the binary sits in
    /// `~/.local/bin`. Recording the absolute path once is what makes the
    /// pass-through work without wrapping every command in a login shell —
    /// which would mean shell-quoting arbitrary user arguments.
    #[serde(default)]
    pub engine: String,
    /// Host directories shared into the guest. Absent in records written before
    /// ADR-0111, which is an empty list — the same shape as declaring none.
    #[serde(default)]
    pub mounts: Vec<Mount>,
    /// How the guest runs amd64 binaries. Absent in older records, which is
    /// `Off`: turning it on installs something in the guest, and that is not
    /// for an upgrade of the client to decide.
    #[serde(default)]
    pub amd64: Amd64,
    /// Serve the engine's Docker API on a socket of this host.
    #[serde(default)]
    pub docker_api: bool,
}

/// How an arm64 guest runs amd64 images (ADR-0148).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Amd64 {
    /// QEMU user-mode emulation, installed in the guest.
    Qemu,
    /// amd64 images do not run.
    #[default]
    Off,
}

impl Config {
    /// The guest's name for a host directory, when a share covers it.
    ///
    /// The DEEPEST share wins, because that is the one mounted on top.
    pub fn guest_dir(&self, host: &Path) -> Option<PathBuf> {
        self.mounts
            .iter()
            .filter_map(|m| Some((m, host.strip_prefix(&m.host).ok()?)))
            .max_by_key(|(m, _)| m.host.components().count())
            .map(|(m, rest)| {
                if rest.as_os_str().is_empty() {
                    m.guest.clone()
                } else {
                    m.guest.join(rest)
                }
            })
    }
}

impl Config {
    pub fn load(p: &Path) -> Result<Self> {
        let s = std::fs::read_to_string(p).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                Error::NotFound("machine (`delonix machine init` creates one)".to_string())
            }
            _ => Error::Io(e),
        })?;
        Ok(serde_json::from_str(&s)?)
    }

    /// Written whole, through a temporary file and a rename, so a crash midway
    /// never leaves a half-written config where a machine's identity lives.
    pub fn save(&self, p: &Path) -> Result<()> {
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, p)?;
        Ok(())
    }
}

/// Parse `4G` / `512M` / `2048` into bytes. Shared by `--memory` and `--disk`
/// so the two can never disagree about what `4G` means.
pub fn parse_size(s: &str) -> Result<u64> {
    let t = s.trim();
    if t.is_empty() || !t.is_ascii() {
        return Err(Error::Invalid(format!(
            "not a size: {s:?} (try 4G, 512M, 2048)"
        )));
    }
    // `4G`, `4GB` and `4GiB` all mean the same number here, because all three are
    // written in practice and none of them means anything different. The suffix
    // is normalised BEFORE the unit letter is read: reading the unit first makes
    // the `B` of `4GiB` the unit and loses the `G` entirely.
    let t = t.trim_end_matches(['B', 'b']);
    let t = t.trim_end_matches(['i', 'I']);
    let (digits, mult) = match t.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&t[..t.len() - 1], 1u64 << 10),
        Some('M') => (&t[..t.len() - 1], 1u64 << 20),
        Some('G') => (&t[..t.len() - 1], 1u64 << 30),
        Some('T') => (&t[..t.len() - 1], 1u64 << 40),
        _ => (t, 1),
    };
    let n: u64 = digits
        .trim()
        .parse()
        .map_err(|_| Error::Invalid(format!("not a size: {s:?} (try 4G, 512M, 2048)")))?;
    n.checked_mul(mult)
        .ok_or_else(|| Error::Invalid(format!("size overflows: {s:?}")))
}

/// Below this the guest's Debian has no room for the engine's packages, whatever
/// the hypervisor would accept.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MIN_MEMORY: u64 = 512 << 20;

/// A guest this host can boot: refused by name before anything is created or
/// downloaded, and by the same rule in `init` and in `set` (#1748).
/// `cpu_limits` and `memory_limits` are what the hypervisor takes, as (least, most).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn check_shape(
    cpus: u32,
    memory_bytes: u64,
    cpu_limits: (u32, u32),
    memory_limits: (u64, u64),
) -> Result<()> {
    let (least, most) = cpu_limits;
    if !(least..=most).contains(&cpus) {
        return Err(Error::Invalid(format!(
            "--cpus {cpus}: this host takes {least} to {most}"
        )));
    }
    let (least, most) = (memory_limits.0.max(MIN_MEMORY), memory_limits.1);
    if !(least..=most).contains(&memory_bytes) {
        return Err(Error::Invalid(format!(
            "--memory {memory_bytes} bytes: this host takes {}M to {}M",
            least >> 20,
            most >> 20
        )));
    }
    if !memory_bytes.is_multiple_of(1 << 20) {
        return Err(Error::Invalid(format!(
            "--memory {memory_bytes} bytes: give a whole number of MiB"
        )));
    }
    Ok(())
}

/// An account name cloud-init can create. Anything else boots a guest nobody can
/// log in to, and `start` waits for an ssh that never answers.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn check_guest_user(user: &str) -> Result<()> {
    let mut chars = user.chars();
    let first = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    let rest = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c));
    if first && rest && user.len() <= 32 {
        return Ok(());
    }
    Err(Error::Invalid(format!(
        "--guest-user {user:?}: lowercase letters, digits, `_` and `-`, starting with a letter \
         or `_`, at most 32 characters"
    )))
}

/// Every shared directory exists on this host: a missing one is found out at boot,
/// after the disk was created.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn check_mount_sources(mounts: &[Mount]) -> Result<()> {
    match mounts.iter().find(|m| !m.host.is_dir()) {
        Some(m) => Err(Error::Invalid(format!(
            "--mount {}: no such directory on this host",
            m.host.display()
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shape_the_host_cannot_boot_is_refused() {
        let check = |c, m| check_shape(c, m, (1, 18), (4 << 20, 48 << 30));
        assert!(check(1, 512 << 20).is_ok());
        assert!(check(18, 48 << 30).is_ok());
        for (c, m) in [
            (0, 2 << 30),
            (999, 2 << 30),
            (2, 0),
            (2, 1 << 20),
            (2, 900 << 30),
            (2, (2 << 30) + 1),
        ] {
            assert!(check(c, m).is_err(), "must refuse {c} cpus, {m} bytes");
        }
    }

    #[test]
    fn a_guest_user_is_an_account_name() {
        for good in ["delonix", "_svc", "a-b_2"] {
            assert!(check_guest_user(good).is_ok(), "{good}");
        }
        for bad in ["", "a b;c", "Root", "1a", "-x", "a\nb", &"a".repeat(33)] {
            assert!(check_guest_user(bad).is_err(), "must refuse {bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_directory_has_to_exist() {
        let some = mounts_from_args(&["/:/x".to_string()]).unwrap();
        assert!(check_mount_sources(&some).is_ok());
        let none = mounts_from_args(&["/nonexistent:/x".to_string()]).unwrap();
        assert!(check_mount_sources(&none).is_err());
    }

    // The `--mount` tests are for Unix hosts: a Windows one refuses the option
    // before parsing it (WSL mounts the drives), and `/Users` is not absolute there.
    #[cfg(unix)]
    #[test]
    fn a_mount_is_read_only_unless_it_says_otherwise() {
        let (h, g, w) = parse_mount("/Users/me/code:/srv/code").unwrap();
        assert_eq!(
            (h, g, w),
            (
                PathBuf::from("/Users/me/code"),
                PathBuf::from("/srv/code"),
                false
            )
        );
        assert!(!parse_mount("/a:/b:ro").unwrap().2);
        assert!(
            parse_mount("/a:/b:rw").unwrap().2,
            "rw is the only writable spelling"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_mount_that_cannot_be_rebuilt_later_is_refused_now() {
        // A relative path is refused rather than resolved: the value is persisted
        // and read back by a supervisor that never runs in the caller's directory.
        for bad in [
            "code:/srv/code",
            "/Users/me/code:srv/code",
            "/a:/b:rx",
            "/a",
            "/a:/b:ro:extra",
            ":/b",
            "/a:",
        ] {
            assert!(parse_mount(bad).is_err(), "must refuse {bad:?}");
        }
    }

    #[test]
    fn a_tag_is_readable_and_never_shared_by_two_mounts() {
        assert_eq!(tag_for(Path::new("/srv/code"), &[]), "dlx-srv-code");
        assert_eq!(tag_for(Path::new("/"), &[]), "dlx-root");
        // `/a/b` and `/a-b` flatten the same way; the second takes a suffix
        // instead of silently sharing the first one's device.
        let first = tag_for(Path::new("/a/b"), &[]);
        let second = tag_for(Path::new("/a-b"), std::slice::from_ref(&first));
        assert_eq!(first, "dlx-a-b");
        assert_eq!(second, "dlx-a-b-2");
        assert_ne!(first, second);
    }

    #[test]
    fn a_long_path_still_gives_a_tag_the_framework_accepts() {
        let long = Path::new("/private/tmp/work/one/of/those/really/long/paths/share");
        let one = tag_for(long, &[]);
        assert!(one.len() <= 36 && one.ends_with("-paths-share"), "{one}");
        // Two that share their ending stay two devices.
        let other = Path::new("/elsewhere/work/one/of/those/really/long/paths/share");
        let two = tag_for(other, std::slice::from_ref(&one));
        assert!(two.len() <= 36 && two != one, "{two}");
        // Cut between characters, whatever the path is written in.
        assert!(tag_for(Path::new("/Users/josé/Área de trabalho/projecção"), &[]).len() <= 36);
    }

    #[test]
    fn a_recorded_tag_too_long_to_boot_is_replaced_and_a_good_one_is_kept() {
        let mount = |tag: &str, guest: &str| Mount {
            tag: tag.into(),
            host: "/h".into(),
            guest: guest.into(),
            writable: true,
        };
        let long = "/private/tmp/work/one/of/those/really/long/paths/share";
        let mut mounts = vec![
            mount("dlx-srv-code", "/srv/code"),
            mount(
                "dlx-private-tmp-work-one-of-those-really-long-paths-share",
                long,
            ),
        ];
        assert!(repair_tags(&mut mounts));
        assert_eq!(mounts[0].tag, "dlx-srv-code");
        assert!(mounts[1].tag.len() <= TAG_MAX, "{}", mounts[1].tag);
        assert!(!repair_tags(&mut mounts), "a second pass changes nothing");
    }

    #[cfg(unix)]
    #[test]
    fn two_mounts_on_one_guest_path_are_refused_by_name() {
        let err = mounts_from_args(&["/one:/srv/x".to_string(), "/two:/srv/x".to_string()])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("/srv/x"),
            "the message must name the path: {err}"
        );
        assert!(
            err.contains("/one") && err.contains("/two"),
            "and both sides: {err}"
        );
    }

    #[test]
    fn a_record_written_before_mounts_existed_still_loads() {
        // The field is `#[serde(default)]`, so an old config is an empty list and
        // not a parse error — the same guarantee every other added field here has.
        let old = r#"{"name":"d","cpus":2,"memory_bytes":1,"disk_bytes":1,
            "mac":"a","guest_user":"delonix","image":"i"}"#;
        let cfg: Config = serde_json::from_str(old).expect("an old record must still load");
        assert!(cfg.mounts.is_empty());
        assert!(!cfg.seeded);
    }

    #[cfg(unix)]
    #[test]
    fn a_host_directory_is_named_by_the_deepest_share_that_covers_it() {
        let cfg = |mounts: &[&str]| {
            let mounts: Vec<String> = mounts.iter().map(|s| s.to_string()).collect();
            let old = r#"{"name":"d","cpus":2,"memory_bytes":1,"disk_bytes":1,
                "mac":"m","guest_user":"u","image":"i"}"#;
            let mut c: Config = serde_json::from_str(old).unwrap();
            assert_eq!((c.amd64, c.docker_api), (Amd64::Off, false));
            c.mounts = mounts_from_args(&mounts).unwrap();
            c
        };
        let c = cfg(&["/Users/a:/Users/a:rw", "/Users/a/src:/src"]);
        let at = |p: &str| c.guest_dir(Path::new(p));
        assert_eq!(at("/Users/a/x"), Some("/Users/a/x".into()));
        assert_eq!(at("/Users/a/src/y"), Some("/src/y".into()));
        assert_eq!(at("/Users/a/src"), Some("/src".into()));
        // A sibling that merely starts with the same letters is not covered.
        assert_eq!(at("/Users/ab"), None);
    }

    #[test]
    fn a_machine_name_cannot_escape_the_state_root() {
        for bad in ["..", ".", "", "../../etc", "a/b", "-x", "a b"] {
            assert!(valid_name(bad).is_err(), "must refuse {bad:?}");
        }
        for good in ["default", "dev-1", "my_vm", "v0.2"] {
            assert!(valid_name(good).is_ok(), "must accept {good:?}");
        }
    }

    #[test]
    fn sizes_parse_in_the_two_spellings_people_actually_write() {
        assert_eq!(parse_size("4G").unwrap(), 4 << 30);
        assert_eq!(parse_size("4GiB").unwrap(), 4 << 30);
        assert_eq!(parse_size("4GB").unwrap(), 4 << 30);
        assert_eq!(parse_size("4g").unwrap(), 4 << 30);
        assert_eq!(parse_size("512M").unwrap(), 512 << 20);
        assert_eq!(parse_size("2048").unwrap(), 2048);
        assert!(parse_size("").is_err());
        assert!(parse_size("lots").is_err());
    }

    #[test]
    fn an_empty_delonix_root_is_refused_rather_than_read_as_the_filesystem_root() {
        // Measured trap on the Linux side too: `DELONIX_ROOT=` in a script is a
        // mistake, and treating it as `/` would write machine state to the root.
        let err = resolve_state_root(Some("".into()), Some("/home/x".into()))
            .expect_err("empty DELONIX_ROOT must be refused");
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[test]
    fn the_state_root_is_the_same_layout_a_rootless_linux_install_uses() {
        let p = resolve_state_root(None, Some("/home/x".into())).unwrap();
        assert_eq!(p, PathBuf::from("/home/x/.local/share/delonix"));
        // An explicit root wins, verbatim.
        let p = resolve_state_root(Some("/srv/dlx".into()), Some("/home/x".into())).unwrap();
        assert_eq!(p, PathBuf::from("/srv/dlx"));
        // With neither, there is nowhere to put state and that is said.
        assert!(resolve_state_root(None, None).is_err());
    }

    /// The payload is the noun, because the Display adds "no such ". Nothing
    /// shows this text today — both callers either replace it with one that
    /// knows the machine's name or discard it — which is exactly why it is
    /// pinned here instead of left as a trap for the next caller.
    #[test]
    fn loading_a_missing_config_gives_the_noun_and_not_a_sentence() {
        let e = Config::load(Path::new("/nonexistent/delonix-machine/config.json")).unwrap_err();
        assert_eq!(
            e.to_string(),
            "no such machine (`delonix machine init` creates one)"
        );
    }
}
