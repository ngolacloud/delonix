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
    resolve_state_root(std::env::var_os("DELONIX_ROOT"), std::env::var_os("HOME"))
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

#[cfg(test)]
mod tests {
    use super::*;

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
