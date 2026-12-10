//! Which distribution RELEASE an image is, and which release an advisory is for.
//!
//! An OSV record lists one `affected` entry per release, each with its own
//! fixed version: `CVE-2023-6129` is fixed in `3.0.13-1~deb12u1` for
//! `Debian:12` and in `3.1.5-1` for `Debian:13`. Reading both as plain "dpkg"
//! applied trixie's fix to a bookworm package (`3.0.22-1~deb12u2 < 3.1.5-1`), a
//! false positive for every image — measured: 10 of 10 findings on
//! `python:3.12-slim-bookworm` were that. So an advisory keeps its release, an
//! image reports its own from `/etc/os-release`, and the scan pairs the two.
//!
//! Both sides use OSV's spelling: `Debian:12`, `Ubuntu:24.04`, `Alpine:v3.20`.

/// What an advisory's `affected.package.ecosystem` says about its release.
#[derive(Debug, PartialEq, Eq)]
pub enum OsvRelease {
    /// A language ecosystem (PyPI, Go, crates.io): no release to pair.
    Unversioned,
    /// A distribution release, in OSV's spelling (`Debian:12`).
    Release(String),
    /// A distribution entry to DROP: Ubuntu Pro (ESM) fixes only exist in a
    /// subscription archive, so matching them against a plain image would call
    /// every package vulnerable.
    Skip,
}

/// The release an OSV `affected.package.ecosystem` names, for the
/// distributions this scanner reads.
pub fn osv_release(ecosystem: &str) -> OsvRelease {
    let mut parts = ecosystem.split(':');
    let distro = parts.next().unwrap_or("");
    match (distro, parts.next()) {
        ("Debian" | "Alpine", Some(r)) => OsvRelease::Release(format!("{distro}:{r}")),
        ("Ubuntu", Some("Pro")) => OsvRelease::Skip,
        // `Ubuntu:22.04:LTS` — the qualifier after the number is not part of
        // what `/etc/os-release` says.
        ("Ubuntu", Some(r)) => OsvRelease::Release(format!("Ubuntu:{r}")),
        // A distribution named without its release cannot be paired with an
        // image: skipped, not applied to every release.
        ("Debian" | "Alpine" | "Ubuntu", None) => OsvRelease::Skip,
        _ => OsvRelease::Unversioned,
    }
}

/// The OSV release of an image, from the text of its `os-release` file:
/// `ID=debian VERSION_ID="12"` → `Debian:12`, `ID=ubuntu VERSION_ID="24.04"` →
/// `Ubuntu:24.04`, `ID=alpine VERSION_ID=3.20.3` → `Alpine:v3.20`. `None` when
/// it is another distribution or carries no `VERSION_ID` (Debian testing/sid).
pub fn image_release_from_os_release(text: &str) -> Option<String> {
    let field = |key: &str| {
        text.lines().find_map(|l| {
            l.strip_prefix(key)
                .and_then(|v| v.strip_prefix('='))
                .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_string())
        })
    };
    let id = field("ID")?;
    let version = field("VERSION_ID").filter(|v| !v.is_empty())?;
    match id.as_str() {
        "debian" => Some(format!("Debian:{version}")),
        "ubuntu" => Some(format!("Ubuntu:{version}")),
        "alpine" => {
            let mut it = version.split('.');
            let (major, minor) = (it.next()?, it.next()?);
            Some(format!("Alpine:v{major}.{minor}"))
        }
        _ => None,
    }
}

/// The severity a Debian `ecosystem_specific.urgency` stands for. Debian's
/// records carry no CVSS label, so without this every one of them read as the
/// `Medium` default — `unimportant` ones included.
pub fn debian_urgency(urgency: &str) -> Option<crate::Severity> {
    let u = urgency.trim().trim_end_matches('*');
    match u {
        "unimportant" | "low" => Some(crate::Severity::Low),
        "medium" => Some(crate::Severity::Medium),
        "high" => Some(crate::Severity::High),
        _ => None,
    }
}

/// The OSV per-release export a scan of this image should sync from.
pub fn feed_url(release: &str) -> String {
    format!("https://osv-vulnerabilities.storage.googleapis.com/{release}/all.zip")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osv_release_keeps_the_release_and_drops_ubuntu_pro() {
        use OsvRelease::{Release, Skip, Unversioned};
        assert_eq!(osv_release("Debian:12"), Release("Debian:12".into()));
        assert_eq!(osv_release("Alpine:v3.20"), Release("Alpine:v3.20".into()));
        assert_eq!(
            osv_release("Ubuntu:22.04:LTS"),
            Release("Ubuntu:22.04".into())
        );
        assert_eq!(osv_release("Ubuntu:24.10"), Release("Ubuntu:24.10".into()));
        assert_eq!(osv_release("Ubuntu:Pro:18.04:LTS"), Skip);
        assert_eq!(osv_release("Debian"), Skip);
        assert_eq!(osv_release("PyPI"), Unversioned);
        assert_eq!(osv_release("crates.io"), Unversioned);
    }

    #[test]
    fn image_release_reads_os_release() {
        let deb = "PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\nNAME=\"Debian GNU/Linux\"\nVERSION_ID=\"12\"\nVERSION=\"12 (bookworm)\"\nID=debian\n";
        assert_eq!(
            image_release_from_os_release(deb).as_deref(),
            Some("Debian:12")
        );
        let ubu = "NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\nID_LIKE=debian\n";
        assert_eq!(
            image_release_from_os_release(ubu).as_deref(),
            Some("Ubuntu:24.04")
        );
        let alp = "NAME=\"Alpine Linux\"\nID=alpine\nVERSION_ID=3.20.3\n";
        assert_eq!(
            image_release_from_os_release(alp).as_deref(),
            Some("Alpine:v3.20")
        );
        // `ID_LIKE=debian` is not `ID=debian`, and sid has no VERSION_ID.
        assert_eq!(
            image_release_from_os_release("ID_LIKE=debian\nVERSION_ID=1\n"),
            None
        );
        let sid = "PRETTY_NAME=\"Debian GNU/Linux trixie/sid\"\nID=debian\n";
        assert_eq!(image_release_from_os_release(sid), None);
        assert_eq!(
            image_release_from_os_release("ID=fedora\nVERSION_ID=40\n"),
            None
        );
    }

    #[test]
    fn debian_urgency_maps_to_a_severity() {
        use crate::Severity;
        assert_eq!(debian_urgency("unimportant"), Some(Severity::Low));
        assert_eq!(debian_urgency("low**"), Some(Severity::Low));
        assert_eq!(debian_urgency("high"), Some(Severity::High));
        assert_eq!(debian_urgency("not yet assigned"), None);
        assert_eq!(debian_urgency("end-of-life"), None);
    }
}
