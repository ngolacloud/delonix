//! The login of an appliance VM (ADR-0146): what the image's `login` key says,
//! and — for `password=file:<path>` (D1) — the password `delonix appliance`
//! makes, keeps and hands in.
//!
//! D1, in the ADR's order:
//! 1. 24 random characters, or the file `--admin-password-file` names. Never
//!    argv: a password on a command line is in every `ps` of the host.
//! 2. A `kind: Secret` named `<vm>-admin`, key `password`.
//! 3. `credentials: {user, password: {secret: <vm>-admin, key: password}}` on
//!    the VM record — the REFERENCE, never the value (ADR-0048 D4), so
//!    `vm ls --credentials --reveal` prints it and `vm describe` cannot.
//! 4. The file inside the guest, written once from the seed it already builds
//!    ([`delonix_vm::cloudinit::SeedFile`] says why from `bootcmd`).
//!
//! The pure parts (the grammar, the alphabet, the checks of a given password,
//! the judgement of a secret that is already there) are functions of their
//! inputs and tested here; the store, the record and `/dev/urandom` are the
//! thin rest.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use delonix_compute::credentials::{CredentialsSpec, SecretKeyRef};
use delonix_model::{Error, Result};

/// The key of `<vm>-admin` that holds the password.
pub(crate) const PASSWORD_KEY: &str = "password";

/// The key of `<vm>-admin` that says THIS verb made the secret, and for which
/// VM. Without it a re-create after `vm rm` could not tell its own leftover
/// secret from a person's secret that happens to be called `glpi-admin`: the
/// first may be replaced, the second must never be.
pub(crate) const OWNER_KEY: &str = "appliance_vm";

/// A generated password: 24 characters (D1) from 62, about 143 bits.
const GENERATED_LEN: usize = 24;

/// The shortest given password. Every image that takes one today (glpi,
/// monitoring, freepbx) refuses a shorter one on its first boot, INSIDE the
/// guest, where nobody running this verb reads the log: refusing it here is
/// the same rule said where it can be acted on.
const MIN_GIVEN: usize = 12;

/// The longest given password: a password, not a document.
const MAX_GIVEN: usize = 256;

const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Where the password comes from, as the contract's `login` key says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    /// D1: the image reads it from this path on its first boot.
    File(String),
    /// D2: the image makes it and leaves it at this path.
    Generated(String),
    /// D3: every copy of the image shares it.
    BuildDefault(String),
}

/// The contract's `login` key, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Login {
    pub(crate) user: String,
    pub(crate) source: Source,
}

/// `user=<name>;password=<kind>:<value>`. `None` for anything else: the key
/// was validated when the image was published, so a value that does not parse
/// here is one this binary does not know, and guessing at it would be worse.
pub(crate) fn parse(login: &str) -> Option<Login> {
    let (user, password) = login.split_once(';')?;
    let user = user.strip_prefix("user=")?;
    let (kind, value) = password.strip_prefix("password=")?.split_once(':')?;
    let source = match kind {
        "file" => Source::File(value.to_string()),
        "generated" => Source::Generated(value.to_string()),
        "build-default" => Source::BuildDefault(value.to_string()),
        _ => return None,
    };
    (!user.is_empty()).then(|| Login {
        user: user.to_string(),
        source,
    })
}

/// The secret a VM's login is kept in.
///
/// `vm` is the VM's reference: `web` in `default` and `prod/web` are two VMs
/// with two passwords, so they get two secrets (`web-admin`, `prod-web-admin`).
/// The one name two VMs can still share, `prod-web` and `prod/web`, is refused
/// by [`judge`], which compares the whole reference.
pub(crate) fn secret_name(vm: &str) -> String {
    format!("{}-admin", vm.replace('/', "-"))
}

/// `n` characters of [`ALPHABET`] from `bytes`, by rejection: a byte of 248 or
/// more is skipped, because 248 is the largest multiple of 62 under 256 and
/// keeping it would make the first eight letters likelier than the rest.
/// Returns fewer than `n` when `bytes` runs out.
fn from_bytes(bytes: &[u8], n: usize) -> String {
    let limit = (256 / ALPHABET.len() * ALPHABET.len()) as u8;
    bytes
        .iter()
        .filter(|b| **b < limit)
        .take(n)
        .map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char)
        .collect()
}

/// A new password, from the kernel's random source — no `rand` crate, as
/// `node_enroll` and `cluster` already do.
pub(crate) fn generate() -> Result<String> {
    let mut f = std::fs::File::open("/dev/urandom").map_err(|e| Error::Runtime {
        context: "/dev/urandom",
        message: e.to_string(),
    })?;
    let mut out = String::new();
    while out.len() < GENERATED_LEN {
        let mut b = [0u8; 64];
        f.read_exact(&mut b).map_err(|e| Error::Runtime {
            context: "/dev/urandom",
            message: e.to_string(),
        })?;
        out.push_str(&from_bytes(&b, GENERATED_LEN - out.len()));
    }
    Ok(out)
}

/// Why a given password is refused, or `None`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    TooShort(usize),
    TooLong,
    ControlCharacter,
    SecondLine,
}

/// A given password's text, as the file holds it: ONE trailing newline is the
/// file's, not the password's (`echo pw > file` writes one), and is dropped.
/// Anything else is kept or refused, never trimmed: a password that silently
/// lost a character would not log in, and nobody could tell why.
pub(crate) fn given(raw: &str) -> std::result::Result<String, Refused> {
    let pw = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw);
    if pw.contains('\n') {
        return Err(Refused::SecondLine);
    }
    if pw.chars().any(char::is_control) {
        return Err(Refused::ControlCharacter);
    }
    let n = pw.chars().count();
    if n < MIN_GIVEN {
        return Err(Refused::TooShort(n));
    }
    if n > MAX_GIVEN {
        return Err(Refused::TooLong);
    }
    Ok(pw.to_string())
}

/// Reads `--admin-password-file`.
pub(crate) fn read_given(path: &Path) -> Result<String> {
    let shown = path.display().to_string();
    let raw = std::fs::read_to_string(path).map_err(|e| {
        Error::Invalid(super::po::tf(
            "--admin-password-file {path}: {err}",
            &[("path", &shown), ("err", &e.to_string())],
        ))
    })?;
    given(&raw).map_err(|why| {
        Error::Invalid(match why {
            Refused::TooShort(n) => super::po::tf(
                "--admin-password-file {path}: the password has {n} characters, and the images that take one refuse fewer than 12 on their first boot",
                &[("path", &shown), ("n", &n.to_string())],
            ),
            Refused::TooLong => super::po::tf(
                "--admin-password-file {path}: the password is longer than 256 characters",
                &[("path", &shown)],
            ),
            Refused::ControlCharacter => super::po::tf(
                "--admin-password-file {path}: the password has a control character",
                &[("path", &shown)],
            ),
            Refused::SecondLine => super::po::tf(
                "--admin-password-file {path}: the file has more than one line, and a password is one",
                &[("path", &shown)],
            ),
        })
    })
}

/// What is already called `<vm>-admin`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Existing {
    Nothing,
    /// Made by this verb for a VM of this name — which no longer exists, since
    /// a password is only made for a VM about to be created. Replaced.
    Ours,
    /// Somebody else's. Never touched.
    Theirs,
}

pub(crate) fn judge(existing: Option<&BTreeMap<String, String>>, vm: &str) -> Existing {
    match existing {
        None => Existing::Nothing,
        Some(data) if data.get(OWNER_KEY).map(String::as_str) == Some(vm) => Existing::Ours,
        Some(_) => Existing::Theirs,
    }
}

/// The password a run of the verb hands in, decided before anything is pulled
/// so that a bad file or a taken secret costs no download.
#[derive(Debug)]
pub(crate) struct Delivery {
    pub(crate) user: String,
    pub(crate) path: String,
    pub(crate) password: String,
    pub(crate) secret: String,
}

/// Decides [`Delivery`] for a VM about to be CREATED. `None` when the image's
/// login is not `file:` (D2, D3 and D4 hand nothing in). A VM that already
/// exists keeps the login it was given on its own first boot, so the caller
/// does not ask.
pub(crate) fn plan(
    login: Option<&str>,
    vm: &str,
    given: Option<&Path>,
) -> Result<Option<Delivery>> {
    let parsed = login.and_then(parse);
    let (user, path) = match parsed {
        Some(Login {
            user,
            source: Source::File(path),
        }) => (user, path),
        _ => {
            if given.is_some() {
                return Err(Error::Invalid(
                    super::po::t(
                        "--admin-password-file: this image does not read an admin password from a file (its login is not `password=file:`), so there is nowhere to hand one in",
                    )
                    .into(),
                ));
            }
            return Ok(None);
        }
    };
    let secret = secret_name(vm);
    if !delonix_model::secret::valid_name(&secret) {
        return Err(Error::Invalid(super::po::tf(
            "the VM name '{vm}' is too long to keep its login in a secret named '{secret}' (at most 64 characters) — give a shorter --name",
            &[("vm", vm), ("secret", &secret)],
        )));
    }
    let existing = delonix_state::SecretStore::open_existing(super::util::state_root())?
        .and_then(|s| s.load(&secret).ok());
    if judge(existing.as_ref().map(|s| &s.data), vm) == Existing::Theirs {
        return Err(Error::Invalid(super::po::tf(
            "a secret named '{secret}' already exists and was not made by `delonix appliance` for this VM — give this VM another --name, or remove it with `delonix secret rm {secret}`",
            &[("secret", &secret)],
        )));
    }
    let password = match given {
        Some(p) => read_given(p)?,
        None => generate()?,
    };
    Ok(Some(Delivery {
        user,
        path,
        password,
        secret,
    }))
}

/// Step 2: the `kind: Secret`.
pub(crate) fn keep(d: &Delivery, vm: &str) -> Result<()> {
    let store = delonix_state::SecretStore::open(super::util::state_root())?;
    let mut data = BTreeMap::new();
    data.insert(PASSWORD_KEY.to_string(), d.password.clone());
    data.insert(OWNER_KEY.to_string(), vm.to_string());
    store.save(&delonix_model::secret::Secret {
        name: d.secret.clone(),
        data,
        updated_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        version: 0,
    })?;
    Ok(())
}

/// Undoes [`keep`] after a create that failed: a secret naming a VM that does
/// not exist is a password nobody can use.
pub(crate) fn forget(d: &Delivery) {
    if let Ok(store) = delonix_state::SecretStore::open(super::util::state_root()) {
        let _ = store.remove(&d.secret);
    }
}

/// Step 3's block.
pub(crate) fn credentials(d: &Delivery) -> CredentialsSpec {
    CredentialsSpec {
        user: Some(d.user.clone()),
        password: Some(SecretKeyRef {
            secret: d.secret.clone(),
            key: PASSWORD_KEY.to_string(),
        }),
        note: None,
    }
}

/// D2: an image that makes its own login keeps it where it made it, and the
/// engine copies nothing out of the guest (L2). The record gets the user and
/// WHERE the password is, never a password — `CredentialsSpec` already has
/// `password` optional and a `note`, so this is the same field D1 fills.
/// `None` for every other kind of login.
pub(crate) fn pointer(login: Option<&str>) -> Option<CredentialsSpec> {
    match login.and_then(parse)? {
        Login {
            user,
            source: Source::Generated(path),
        } => Some(CredentialsSpec {
            user: Some(user),
            password: None,
            note: Some(format!("on the VM: {path}")),
        }),
        _ => None,
    }
}

/// The command that prints a D2 password: `vm ssh` as the image's own user,
/// who may `sudo` (every appliance's `90-delonix`), and `cat` of the path.
///
/// `vm ssh` hands what follows `--` to the guest's shell joined by spaces, so
/// a word of the path that is not plain needs TWO layers of quotes: one for
/// the shell this line is pasted into, one for the guest's. A plain path is
/// printed as it is, because that is the command a person would type.
pub(crate) fn reveal_command(vm: &str, path: &str) -> String {
    let plain = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-+@:".contains(&b))
    };
    let word = |s: &str| match plain(s) {
        true => s.to_string(),
        false => super::remote::shell_quote(&super::remote::shell_quote(s)),
    };
    format!("delonix vm ssh {} -- sudo cat {}", word(vm), word(path))
}

/// Step 3: the reference on the VM record.
pub(crate) fn record(vm: &str, spec: &CredentialsSpec) -> Result<()> {
    super::vm::annotate(vm, |a| {
        a.insert(
            super::credentials::ANNOTATION.to_string(),
            super::credentials::encode(spec),
        );
    })
}

/// The `credentials:` a VM record carries, if any.
pub(crate) fn recorded(vm: &str) -> Option<CredentialsSpec> {
    super::credentials::declared_on(&super::vm::recorded(vm)?.annotations)
}

/// Step 4's document: the engine's own seed for this VM, plus the file.
/// `ssh_keys` arrive resolved. The whole document is the engine's — a
/// `--user-data` replaces everything, so the account, the keys and the
/// console's autologin are built here by the same function the engine uses.
pub(crate) fn user_data(vm: &str, ssh_keys: &[String], d: &Delivery) -> Result<String> {
    let file = delonix_vm::cloudinit::SeedFile::new(&d.path, &d.password)
        .map_err(|why| Error::Invalid(super::po::t_dyn(&why)))?;
    Ok(delonix_vm::cloudinit::build_user_data_with_files(
        vm,
        delonix_vm::cloudinit::DEFAULT_CI_USER,
        ssh_keys,
        &[],
        &[file],
    ))
}

/// Writes the document for `vm create --user-data`, mode 0600 from its first
/// byte (`vm create` copies it with its mode into the VM's seed directory).
/// The caller removes it once `vm create` returns.
pub(crate) fn write_user_data(vm: &str, doc: &str) -> Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path =
        super::util::state_root().join(format!(".appliance-{}-user-data", vm.replace('/', "-")));
    // A leftover of a run that was killed between the write and the removal:
    // ours by its name, and in the state root, which only this user can open.
    let _ = std::fs::remove_file(&path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    f.write_all(doc.as_bytes())?;
    f.sync_all()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two VMs of one name in two namespaces are two logins: the second run
    /// used to find `<name>-admin`, take it for its own and replace the
    /// password of the first.
    #[test]
    fn the_same_name_in_two_namespaces_keeps_two_secrets() {
        assert_eq!(secret_name("web"), "web-admin");
        assert_eq!(secret_name("prod/web"), "prod-web-admin");
        assert!(delonix_model::secret::valid_name(&secret_name("prod/web")));
        // `prod-web` in `default` shares the name, not the owner.
        let theirs = BTreeMap::from([(OWNER_KEY.to_string(), "prod-web".to_string())]);
        assert_eq!(judge(Some(&theirs), "prod/web"), Existing::Theirs);
        assert_eq!(judge(Some(&theirs), "prod-web"), Existing::Ours);
    }

    #[test]
    fn the_three_sources_parse_and_anything_else_does_not() {
        assert_eq!(
            parse("user=glpi;password=file:/etc/delonix/admin-password"),
            Some(Login {
                user: "glpi".into(),
                source: Source::File("/etc/delonix/admin-password".into())
            })
        );
        assert_eq!(
            parse("user=wazuh;password=generated:/root/wazuh-passwords.txt").map(|l| l.source),
            Some(Source::Generated("/root/wazuh-passwords.txt".into()))
        );
        assert_eq!(
            parse("user=root@pam;password=build-default:unknown").map(|l| l.source),
            Some(Source::BuildDefault("unknown".into()))
        );
        for bad in [
            "admin:secret",
            "user=admin;password=env:X",
            "user=;password=file:/x",
            "user=admin",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    /// Every character of the alphabet is reachable, none outside it is, and a
    /// byte at or above 248 is skipped rather than folded onto `A`..`H`.
    #[test]
    fn the_generated_alphabet_is_62_characters_with_no_bias() {
        let all: Vec<u8> = (0..=255).collect();
        let s = from_bytes(&all, 300);
        assert_eq!(s.len(), 248, "{s}");
        for c in ALPHABET {
            assert_eq!(s.matches(*c as char).count(), 4, "{}", *c as char);
        }
        assert_eq!(from_bytes(&[248, 255, 0], 1), "A");
    }

    #[test]
    fn two_generated_passwords_are_24_characters_and_differ() {
        let (a, b) = (generate().unwrap(), generate().unwrap());
        assert_eq!(a.len(), GENERATED_LEN);
        assert!(a.bytes().all(|c| ALPHABET.contains(&c)), "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn a_given_password_loses_one_newline_and_nothing_else() {
        assert_eq!(
            given("correct horse battery\n").unwrap(),
            "correct horse battery"
        );
        assert_eq!(
            given("correct horse battery\r\n").unwrap(),
            "correct horse battery"
        );
        // Spaces are the password's: trimming them would make a password that
        // does not log in.
        assert_eq!(given(" twelve chars \n").unwrap(), " twelve chars ");
        assert_eq!(given("eleven-char"), Err(Refused::TooShort(11)));
        assert_eq!(given("a-long-password\n\n"), Err(Refused::SecondLine));
        assert_eq!(given("first-line-here\nsecond"), Err(Refused::SecondLine));
        assert_eq!(given("tab\tinside-the-pw"), Err(Refused::ControlCharacter));
        assert_eq!(given(&"x".repeat(257)), Err(Refused::TooLong));
        // Counted in characters, not bytes: twelve letters of ç is twelve.
        assert!(given(&"ç".repeat(12)).is_ok());
    }

    /// A secret this verb made for a VM of this name is its own to replace; a
    /// secret of the same name without the mark is a person's, even when it
    /// has a `password` key.
    #[test]
    fn only_a_secret_made_for_this_vm_is_replaced() {
        let ours = BTreeMap::from([
            (PASSWORD_KEY.to_string(), "x".to_string()),
            (OWNER_KEY.to_string(), "itsm".to_string()),
        ]);
        let theirs = BTreeMap::from([(PASSWORD_KEY.to_string(), "x".to_string())]);
        assert_eq!(judge(None, "itsm"), Existing::Nothing);
        assert_eq!(judge(Some(&ours), "itsm"), Existing::Ours);
        assert_eq!(judge(Some(&ours), "other"), Existing::Theirs);
        assert_eq!(judge(Some(&theirs), "itsm"), Existing::Theirs);
    }

    /// D2 records the user and where the password is — and no password, so
    /// `vm ls --credentials --reveal` has nothing to open and nothing stale.
    #[test]
    fn a_generated_login_records_where_it_is_and_no_password() {
        let p = pointer(Some(
            "user=admin;password=generated:/root/wazuh-passwords.txt",
        ))
        .unwrap();
        assert_eq!(p.user.as_deref(), Some("admin"));
        assert_eq!(p.password, None);
        assert_eq!(
            p.note.as_deref(),
            Some("on the VM: /root/wazuh-passwords.txt")
        );
        for other in [
            None,
            Some("user=glpi;password=file:/etc/delonix/admin-password"),
            Some("user=root;password=build-default:unknown"),
            Some("not a login"),
        ] {
            assert_eq!(pointer(other), None, "{other:?}");
        }
    }

    /// The printed command is run by a shell, so it is checked by one: `sh`
    /// splits it as the person's shell would, and the guest's half is split
    /// again as `vm ssh` hands it on. The path must come out of BOTH as one
    /// word, the same bytes it went in as.
    #[test]
    fn the_reveal_command_survives_both_shells() {
        assert_eq!(
            reveal_command("siem", "/root/wazuh-passwords.txt"),
            "delonix vm ssh siem -- sudo cat /root/wazuh-passwords.txt"
        );
        for path in [
            "/root/wazuh-passwords.txt",
            "/root/a b/it's here",
            "/tmp/$(id)",
        ] {
            let line = reveal_command("siem", path);
            let words = |script: &str| -> Vec<String> {
                let out = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(format!("for w in {script}; do printf '%s\\0' \"$w\"; done"))
                    .output()
                    .unwrap();
                String::from_utf8(out.stdout)
                    .unwrap()
                    .split('\0')
                    .filter(|w| !w.is_empty())
                    .map(str::to_string)
                    .collect()
            };
            // The person's shell.
            let local = words(&line);
            let guest_half = local[local.iter().position(|w| w == "--").unwrap() + 1..].join(" ");
            // The guest's shell, given the words joined by spaces.
            let remote = words(&guest_half);
            assert_eq!(remote, ["sudo", "cat", path], "{line}");
        }
    }

    /// `--admin-password-file` on an image that reads no file is refused
    /// before anything else is looked at, and an image that declares no
    /// `file:` login hands nothing in.
    #[test]
    fn a_given_password_is_refused_where_the_image_reads_none() {
        let f = Path::new("/nonexistent/never-read");
        for login in [
            None,
            Some("user=wazuh;password=generated:/root/wazuh-passwords.txt"),
            Some("user=root;password=build-default:unknown"),
        ] {
            assert!(plan(login, "itsm", Some(f)).is_err(), "{login:?}");
            assert!(plan(login, "itsm", None).unwrap().is_none(), "{login:?}");
        }
    }

    /// The document `vm create --user-data` gets is valid YAML, keeps the
    /// engine's account and keys, and its one added `bootcmd` item is a shell
    /// line that names the path and carries the password inside one quoted
    /// word — read back through a YAML parser, not by substring.
    #[test]
    fn the_user_data_is_the_engines_seed_plus_one_bootcmd_line() {
        let d = Delivery {
            user: "glpi".into(),
            path: "/etc/delonix/admin-password".into(),
            password: "it's-a: #secret".into(),
            secret: "itsm-admin".into(),
        };
        let doc = user_data("itsm", &["ssh-ed25519 AAAA k".into()], &d).unwrap();
        assert!(doc.starts_with("#cloud-config\n"), "{doc}");
        let v: serde_yaml::Value = serde_yaml::from_str(&doc).unwrap();
        assert_eq!(v["hostname"].as_str(), Some("itsm"));
        assert_eq!(
            v["users"][1]["ssh_authorized_keys"][0].as_str(),
            Some("ssh-ed25519 AAAA k")
        );
        assert!(v.get("write_files").is_none(), "{doc}");
        let boot = v["bootcmd"].as_sequence().unwrap();
        let last = boot.last().unwrap().as_str().unwrap();
        assert!(last.contains(" > '/etc/delonix/admin-password' "), "{last}");
        assert!(last.contains(r"'it'\''s-a: #secret'"), "{last}");
        // Only the last item is new: the console's autologin is still there.
        assert!(boot[..boot.len() - 1].iter().any(|i| i
            .as_str()
            .is_some_and(|s| s.contains("--autologin delonix"))));
    }
}
