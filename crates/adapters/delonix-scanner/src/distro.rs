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

const OSV_EXPORTS: &str = "https://osv-vulnerabilities.storage.googleapis.com";

/// The OSV export a scan of an image of `release` should sync from: the
/// distribution's LIVE one (`Debian/all.zip`), which carries every release.
/// Not the per-release `Debian:12/all.zip` — OSV still serves those, but
/// their newest record is from 2024-10-04 (measured 2026-12-10), and
/// `Alpine:v3.24/all.zip` does not exist at all (404).
pub fn feed_url(release: &str) -> String {
    let distro = release.split(':').next().unwrap_or(release);
    format!("{OSV_EXPORTS}/{distro}/all.zip")
}

/// What `image scan --update` syncs when no feed is named: the live Debian
/// (92 MB) and Alpine (10 MB) exports. Ubuntu's is 965 MB — over the 256 MiB
/// a feed download may take — so it is synced from a file the operator
/// fetched (`--feed <file>`).
pub fn default_feeds() -> [String; 2] {
    [feed_url("Debian"), feed_url("Alpine")]
}

/// When `source` is one of OSV's FROZEN per-release exports
/// (`…/Debian:12/all.zip`), the live export that replaces it.
pub fn live_replacement(source: &str) -> Option<String> {
    let path = source.strip_prefix(OSV_EXPORTS)?.strip_prefix('/')?;
    let eco = path.strip_suffix("/all.zip")?;
    let (distro, _) = eco.split_once(':')?;
    matches!(distro, "Debian" | "Alpine" | "Ubuntu").then(|| feed_url(distro))
}

/// A feed whose newest record is more than this many days older than the
/// moment it was synced is not being updated any more. Debian's and Alpine's
/// live exports change every day.
pub const FROZEN_AFTER_DAYS: u64 = 30;

/// How many days the newest record of a feed (`newest_modified`, RFC 3339)
/// predates the moment it was synced — the age of what the database knows,
/// as opposed to how long ago it was synced. `None` when the date is not one.
pub fn feed_lag_days(newest_modified: &str, synced_unix: u64) -> Option<u64> {
    let record = rfc3339_day(newest_modified)?;
    let synced = i64::try_from(synced_unix / 86_400).ok()?;
    Some(u64::try_from(synced - record).unwrap_or(0))
}

/// The day number (days since 1970-01-01) of an RFC 3339 timestamp's date.
fn rfc3339_day(ts: &str) -> Option<i64> {
    let date = ts.get(..10)?;
    let mut it = date.split('-');
    let (y, m, d): (i64, i64, i64) = (
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    );
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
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
    fn the_feed_named_is_the_live_one_never_a_frozen_per_release_export() {
        let live = "https://osv-vulnerabilities.storage.googleapis.com/Debian/all.zip";
        assert_eq!(feed_url("Debian:12"), live);
        assert_eq!(
            feed_url("Alpine:v3.24"),
            "https://osv-vulnerabilities.storage.googleapis.com/Alpine/all.zip"
        );
        assert_eq!(
            live_replacement(
                "https://osv-vulnerabilities.storage.googleapis.com/Debian:12/all.zip"
            )
            .as_deref(),
            Some(live)
        );
        // The live one, a local file and another ecosystem need no replacing.
        assert_eq!(live_replacement(live), None);
        assert_eq!(live_replacement("/tmp/Debian:12/all.zip"), None);
        assert_eq!(
            live_replacement("https://osv-vulnerabilities.storage.googleapis.com/PyPI/all.zip"),
            None
        );
    }

    #[test]
    fn feed_lag_counts_days_between_the_newest_record_and_the_sync() {
        // The frozen Debian:12 export, synced on 2026-12-10 (1796892391).
        assert_eq!(
            feed_lag_days("2024-10-04T14:58:33.558742Z", 1_796_892_391),
            Some(797)
        );
        // The live one, the same morning.
        assert_eq!(
            feed_lag_days("2026-12-10T09:00:26.27Z", 1_796_892_391),
            Some(0)
        );
        assert_eq!(rfc3339_day("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339_day("2000-03-01"), Some(11_017));
        assert_eq!(feed_lag_days("yesterday", 1_796_892_391), None);
        assert_eq!(feed_lag_days("2026-13-01T00:00:00Z", 1_796_892_391), None);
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
