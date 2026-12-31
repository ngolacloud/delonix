//! Fetching a release and proving it is ours.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use crate::{Error, Result, Version};

/// Where releases are published.
pub const REPO_URL: &str = "https://github.com/ngolacloud/delonix";

/// The release key. The same one `install.sh` and `install.ps1` carry;
/// `scripts/test_client_installers.py` fails when they differ.
pub const PUBLIC_KEY: &str = "RWSiOqlKAnVVB+pJLQxgYHq/kdN6RbBQdlL5gOcZ6H/xkwSAPIqTo+GB";

const SUMS: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.minisig";

/// Where the files of a release come from.
#[derive(Debug, Clone)]
pub enum Source {
    /// The published releases.
    Published,
    /// A directory holding a release's own files, for a host with no internet.
    /// Verified exactly as a download is.
    Dir(PathBuf),
}

/// A release whose `SHA256SUMS` carries a valid signature for its version.
#[derive(Debug)]
pub struct Release {
    version: Version,
    source: Source,
    sums: BTreeMap<String, String>,
    /// Private to this user, and gone with this value.
    work: tempfile::TempDir,
}

/// The version of the newest published release.
///
/// Read from where `releases/latest` redirects to, which needs no API and so has
/// no rate limit to run into.
pub fn latest() -> Result<Version> {
    let url = format!("{REPO_URL}/releases/latest");
    let out = curl()
        .args(["-sS", "-o"])
        .arg(if cfg!(windows) { "NUL" } else { "/dev/null" })
        .args(["-w", "%{redirect_url}", &url])
        .output()
        .map_err(no_curl)?;
    let to = String::from_utf8_lossy(&out.stdout);
    match to.trim().rsplit_once("/tag/") {
        Some((_, tag)) => tag.parse(),
        None => Err(Error::Unreachable(format!(
            "could not ask {url} for the newest release: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
    }
}

impl Release {
    /// Open a release and verify its signature. `wanted` is the version it has to
    /// be; without it, the signature says which one it is (only for [`Source::Dir`]).
    pub fn open(source: Source, wanted: Option<Version>) -> Result<Self> {
        Self::open_signed_by(PUBLIC_KEY, source, wanted)
    }

    fn open_signed_by(key: &str, source: Source, wanted: Option<Version>) -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let work = tmp.path();
        let sums = std::fs::read(get(&source, wanted, SUMS, work, false)?)?;
        let signature = std::fs::read_to_string(get(&source, wanted, SIGNATURE, work, false)?)?;
        let version = verify(key, &sums, &signature)?;
        if let Some(w) = wanted.filter(|w| *w != version) {
            // An old release is signed too: without this, whoever serves the files
            // could answer a request for a fixed version with a vulnerable one.
            return Err(Error::Unverified(format!(
                "asked for release {w} and was given the signed files of {version}"
            )));
        }
        Ok(Self {
            version,
            source,
            sums: parse_sums(&String::from_utf8_lossy(&sums)),
            work: tmp,
        })
    }

    pub fn version(&self) -> Version {
        self.version
    }

    /// The published digest of a file, when this release has it.
    pub fn digest(&self, asset: &str) -> Option<&str> {
        self.sums.get(asset).map(String::as_str)
    }

    /// A file of this release, on disk and matching its signed digest. It is
    /// deleted when this value is dropped.
    pub fn fetch(&self, asset: &str) -> Result<PathBuf> {
        let want = self.digest(asset).ok_or_else(|| Error::NoSuchFile {
            asset: asset.to_string(),
            version: self.version,
        })?;
        let path = get(
            &self.source,
            Some(self.version),
            asset,
            self.work.path(),
            true,
        )?;
        if sha256(&path)? != want {
            return Err(Error::Unverified(format!(
                "{asset} does not match its signed SHA-256"
            )));
        }
        Ok(path)
    }
}

/// Check the signature and say which version it was made for.
fn verify(key: &str, sums: &[u8], signature: &str) -> Result<Version> {
    let refuse = |e: minisign_verify::Error| {
        Error::Unverified(format!(
            "{SUMS} is NOT signed by the Delonix release key ({e}). Report it at {REPO_URL}/security"
        ))
    };
    let key = minisign_verify::PublicKey::from_base64(key).map_err(refuse)?;
    let sig = minisign_verify::Signature::decode(signature).map_err(refuse)?;
    key.verify(sums, &sig, false).map_err(refuse)?;
    // Covered by the signature, unlike the first line of the file.
    let comment = sig.trusted_comment();
    comment
        .split_whitespace()
        .last()
        .and_then(|t| t.parse().ok())
        .ok_or_else(|| Error::Unverified(format!("the signature names no version ({comment:?})")))
}

fn parse_sums(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let (digest, name) = l.split_once(char::is_whitespace)?;
            Some((name.trim().to_string(), digest.to_string()))
        })
        .collect()
}

/// The SHA-256 of a file, in lowercase hex.
pub fn sha256(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Bring one file of a release into `work`. NOT verified yet.
///
/// Copied even from a local directory: what is hashed has to be what is installed,
/// and a directory on a share can change between the two.
fn get(
    source: &Source,
    version: Option<Version>,
    name: &str,
    work: &Path,
    show: bool,
) -> Result<PathBuf> {
    let to = work.join(name);
    match (source, version) {
        (Source::Dir(dir), _) => {
            let from = dir.join(name);
            std::fs::copy(&from, &to).map_err(|e| {
                Error::Unreachable(format!("could not read {}: {e}", from.display()))
            })?;
        }
        (Source::Published, Some(v)) => {
            let url = format!("{REPO_URL}/releases/download/v{v}/{name}");
            // `curl` draws its own bar, for a file somebody waits for at a terminal.
            let bar = show && std::io::stderr().is_terminal();
            let mut c = curl();
            if bar {
                c.arg("--progress-bar").stderr(Stdio::inherit());
            } else {
                c.arg("-sS");
            }
            let out = c
                .args([
                    "-fL",
                    "--retry",
                    "3",
                    "--speed-limit",
                    "1",
                    "--speed-time",
                    "60",
                    "-o",
                ])
                .arg(&to)
                .arg(&url)
                .output()
                .map_err(no_curl)?;
            if !out.status.success() {
                return Err(Error::Unreachable(format!(
                    "could not download {url}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
        (Source::Published, None) => {
            return Err(Error::NotAVersion(String::new()));
        }
    }
    Ok(to)
}

/// `curl` ships with macOS, with Windows 10 and later, and is what installed the
/// engine on Linux. Using it keeps an HTTP and TLS stack out of the client.
fn curl() -> Command {
    let mut c = Command::new("curl");
    // Redirects included: a release is never fetched in the clear.
    c.args(["--proto", "=https", "--connect-timeout", "20"]);
    c
}

fn no_curl(e: std::io::Error) -> Error {
    match e.kind() {
        std::io::ErrorKind::NotFound => {
            Error::Unreachable("curl is needed to download a release and is not installed".into())
        }
        _ => Error::Io(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUMS_030: &[u8] = include_bytes!("../tests/data/SHA256SUMS");
    const SIG_030: &str = include_str!("../tests/data/SHA256SUMS.minisig");

    /// A directory with the real signed files of v0.3.0, as `--from-dir` takes it.
    fn release_dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(SUMS), SUMS_030).unwrap();
        std::fs::write(d.path().join(SIGNATURE), SIG_030).unwrap();
        d
    }

    fn open(dir: &Path, wanted: Option<&str>) -> Result<Release> {
        Release::open(
            Source::Dir(dir.to_path_buf()),
            wanted.map(|w| w.parse().unwrap()),
        )
    }

    #[test]
    fn a_real_release_is_accepted_and_says_its_version() {
        let d = release_dir();
        let r = open(d.path(), None).unwrap();
        assert_eq!(r.version().to_string(), "0.3.0");
        assert_eq!(r.digest("delonix-aarch64-macos").unwrap().len(), 64);
        assert!(r.digest("delonix").is_none(), "a name is matched whole");
    }

    #[test]
    fn one_changed_digest_breaks_the_signature() {
        let d = release_dir();
        let mut sums = SUMS_030.to_vec();
        sums[0] ^= 1;
        std::fs::write(d.path().join(SUMS), sums).unwrap();
        let e = open(d.path(), None).unwrap_err();
        assert!(matches!(e, Error::Unverified(_)), "{e}");
        assert!(e.to_string().contains("NOT signed"), "{e}");
    }

    #[test]
    fn a_signature_of_another_key_is_refused() {
        let d = release_dir();
        // Same key id, another key.
        let other = "RWSiOqlKAnVVBwAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let e = Release::open_signed_by(other, Source::Dir(d.path().into()), None).unwrap_err();
        assert!(matches!(e, Error::Unverified(_)), "{e}");
    }

    #[test]
    fn an_older_signed_release_cannot_stand_in_for_the_one_asked_for() {
        let d = release_dir();
        let e = open(d.path(), Some("0.4.0")).unwrap_err();
        assert!(matches!(e, Error::Unverified(_)), "{e}");
        assert!(e.to_string().contains("0.4.0") && e.to_string().contains("0.3.0"));
    }

    #[test]
    fn a_file_that_is_not_the_signed_one_is_refused() {
        let d = release_dir();
        std::fs::write(d.path().join("install.sh"), "echo hello").unwrap();
        let r = open(d.path(), None).unwrap();
        assert!(matches!(
            r.fetch("install.sh").unwrap_err(),
            Error::Unverified(_)
        ));
        assert!(matches!(
            r.fetch("delonix-sparc-linux").unwrap_err(),
            Error::NoSuchFile { .. }
        ));
    }

    #[test]
    fn a_digest_is_the_one_sha256sum_prints() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "abc").unwrap();
        assert_eq!(
            sha256(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
