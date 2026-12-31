//! A release version, `MAJOR.MINOR.PATCH`.

use crate::Error;

/// Ordered as numbers: `0.10.0` is newer than `0.9.0`.
///
/// Parsed into numbers and never kept as text on purpose: it is written into a
/// URL and into a script that runs in a guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u32, u32, u32);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl std::str::FromStr for Version {
    type Err = Error;

    /// Accepts `0.3.0` and the tag's `v0.3.0`.
    fn from_str(s: &str) -> Result<Self, Error> {
        let bad = || Error::NotAVersion(s.to_string());
        let mut parts = s.strip_prefix('v').unwrap_or(s).split('.').map(|p| {
            // `parse` alone would take "+1".
            p.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| p.parse::<u32>().ok())
                .flatten()
        });
        let mut next = || parts.next().flatten().ok_or_else(bad);
        let v = Version(next()?, next()?, next()?);
        match parts.next() {
            None => Ok(v),
            Some(_) => Err(bad()),
        }
    }
}

/// The version in the first line of a `--version`: `delonix 0.3.0`.
pub fn from_banner(text: &str) -> Option<Version> {
    text.lines().next()?.split_whitespace().last()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_as_numbers() {
        let v = |s: &str| s.parse::<Version>().unwrap();
        assert!(v("0.10.0") > v("v0.9.9"));
        assert_eq!(v("v0.3.0"), v("0.3.0"));
        assert_eq!(v("v1.2.3").to_string(), "1.2.3");
    }

    #[test]
    fn what_is_not_a_version_never_reaches_a_url_or_a_script() {
        for s in [
            "",
            "v",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "+1.2.3",
            "1.2.3; rm -rf /",
            "../1.2.3",
            "latest",
        ] {
            assert!(s.parse::<Version>().is_err(), "{s:?} was accepted");
        }
    }

    #[test]
    fn the_banner_gives_its_first_line() {
        let b = "delonix 0.2.1\ndaemonless engine\ncommit: 9f8745b70";
        assert_eq!(from_banner(b), "0.2.1".parse().ok());
        assert_eq!(from_banner("bash: delonix: not found"), None);
        assert_eq!(from_banner(""), None);
    }
}
