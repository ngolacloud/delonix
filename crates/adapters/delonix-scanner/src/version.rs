//! Version ordering as the package managers themselves define it.
//!
//! A vulnerability matches when the installed version is LOWER than the first
//! fixed one, so the comparison decides every finding. The generic
//! [`crate::version_lt`] (numbers as numbers, the rest as text) is close enough
//! for PyPI/Go/Cargo, but it is wrong for the two OS package managers in ways
//! that show up on real feeds: measured against `dpkg --compare-versions` on
//! 6000 version pairs from the OSV Debian export, it disagreed on 2.1% — the
//! epoch (`2:23.0.0-3` read as lower than `2013.2.3-1`) and the tilde
//! (`1.0~rc1` read as higher than `1.0`). Both directions: missed findings and
//! false ones.
//!
//! - [`deb_cmp`] is dpkg's algorithm (Debian Policy §5.6.12): epoch, then
//!   upstream and revision with `verrevcmp` — `~` sorts before everything, even
//!   the end of the string; letters sort before other symbols.
//! - [`apk_cmp`] is apk-tools' order: dotted numbers, an optional letter,
//!   `_alpha|_beta|_pre|_rc` BEFORE the release and `_cvs|_svn|_git|_hg|_p`
//!   after it, then the `-rN` package revision. A version apk itself would not
//!   parse returns `None`, and the caller falls back to the generic order.

use std::cmp::Ordering;

/// dpkg's per-character weight inside the non-digit part: `~` below the end of
/// the string, the end (and digits, which end the run) at 0, letters by their
/// code, everything else after all letters.
fn deb_order(c: Option<u8>) -> i32 {
    match c {
        None => 0,
        Some(b'~') => -1,
        Some(c) if c.is_ascii_digit() => 0,
        Some(c) if c.is_ascii_alphabetic() => i32::from(c),
        Some(c) => i32::from(c) + 256,
    }
}

/// dpkg's `verrevcmp`: alternating non-digit and digit runs, the former by
/// [`deb_order`], the latter numerically (leading zeros ignored).
fn verrevcmp(a: &[u8], b: &[u8]) -> Ordering {
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        while a.get(i).is_some_and(|c| !c.is_ascii_digit())
            || b.get(j).is_some_and(|c| !c.is_ascii_digit())
        {
            let (ac, bc) = (deb_order(a.get(i).copied()), deb_order(b.get(j).copied()));
            if ac != bc {
                return ac.cmp(&bc);
            }
            i += 1;
            j += 1;
        }
        while a.get(i) == Some(&b'0') {
            i += 1;
        }
        while b.get(j) == Some(&b'0') {
            j += 1;
        }
        let mut first_diff = Ordering::Equal;
        while a.get(i).is_some_and(u8::is_ascii_digit) && b.get(j).is_some_and(u8::is_ascii_digit) {
            if first_diff == Ordering::Equal {
                first_diff = a[i].cmp(&b[j]);
            }
            i += 1;
            j += 1;
        }
        if a.get(i).is_some_and(u8::is_ascii_digit) {
            return Ordering::Greater;
        }
        if b.get(j).is_some_and(u8::is_ascii_digit) {
            return Ordering::Less;
        }
        if first_diff != Ordering::Equal {
            return first_diff;
        }
    }
    Ordering::Equal
}

/// Splits `[epoch:]upstream[-revision]`. The epoch is only an epoch when it is
/// all digits; the revision is whatever follows the LAST hyphen.
fn deb_split(v: &str) -> (u64, &str, &str) {
    let (epoch, rest) = match v.split_once(':') {
        Some((e, r)) if !e.is_empty() && e.bytes().all(|c| c.is_ascii_digit()) => {
            (e.parse().unwrap_or(0), r)
        }
        _ => (0, v),
    };
    match rest.rsplit_once('-') {
        Some((up, rev)) => (epoch, up, rev),
        None => (epoch, rest, ""),
    }
}

/// Orders two Debian package versions exactly as `dpkg --compare-versions`.
pub fn deb_cmp(a: &str, b: &str) -> Ordering {
    let (ea, ua, ra) = deb_split(a.trim());
    let (eb, ub, rb) = deb_split(b.trim());
    ea.cmp(&eb)
        .then_with(|| verrevcmp(ua.as_bytes(), ub.as_bytes()))
        .then_with(|| verrevcmp(ra.as_bytes(), rb.as_bytes()))
}

/// apk's suffix rank: the pre-release ones below a bare release (0), the
/// post-release ones above it.
fn apk_suffix_rank(s: &str) -> Option<i32> {
    Some(match s {
        "alpha" => -4,
        "beta" => -3,
        "pre" => -2,
        "rc" => -1,
        "cvs" => 1,
        "svn" => 2,
        "git" => 3,
        "hg" => 4,
        "p" => 5,
        _ => return None,
    })
}

/// One parsed apk version.
#[derive(Debug, PartialEq, Eq)]
struct ApkVersion {
    numbers: Vec<u64>,
    letter: Option<u8>,
    suffixes: Vec<(i32, u64)>,
    revision: u64,
}

/// Parses `1.2.3[a][_rc1…][~hash][-r4]`; `None` for anything apk would refuse.
fn apk_parse(v: &str) -> Option<ApkVersion> {
    let v = v.trim();
    let (main, revision) = match v.rsplit_once("-r") {
        Some((m, r)) if !r.is_empty() && r.bytes().all(|c| c.is_ascii_digit()) => {
            (m, r.parse().ok()?)
        }
        _ => (v, 0),
    };
    // A `~<hash>` commit tag carries no order of its own.
    let main = main.split_once('~').map_or(main, |(m, _)| m);
    let mut parts = main.split('_');
    let head = parts.next()?;
    let (digits, letter) = match head.as_bytes().last() {
        Some(c) if c.is_ascii_lowercase() => (&head[..head.len() - 1], Some(*c)),
        _ => (head, None),
    };
    let numbers = digits
        .split('.')
        .map(|n| {
            if n.is_empty() || !n.bytes().all(|c| c.is_ascii_digit()) {
                None
            } else {
                n.parse().ok()
            }
        })
        .collect::<Option<Vec<u64>>>()?;
    let mut suffixes = Vec::new();
    for s in parts {
        let split = s.find(|c: char| c.is_ascii_digit()).unwrap_or(s.len());
        let (name, level) = s.split_at(split);
        let rank = apk_suffix_rank(name)?;
        let level = if level.is_empty() {
            0
        } else {
            level.parse().ok()?
        };
        suffixes.push((rank, level));
    }
    Some(ApkVersion {
        numbers,
        letter,
        suffixes,
        revision,
    })
}

/// Orders two Alpine package versions as apk does, or `None` when either is not
/// an apk version.
pub fn apk_cmp(a: &str, b: &str) -> Option<Ordering> {
    let (a, b) = (apk_parse(a)?, apk_parse(b)?);
    let n = a.numbers.len().max(b.numbers.len());
    for i in 0..n {
        match (a.numbers.get(i), b.numbers.get(i)) {
            (Some(x), Some(y)) if x != y => return Some(x.cmp(y)),
            (Some(_), None) => return Some(Ordering::Greater),
            (None, Some(_)) => return Some(Ordering::Less),
            _ => {}
        }
    }
    match a.letter.cmp(&b.letter) {
        Ordering::Equal => {}
        o => return Some(o),
    }
    // A missing suffix is a bare release: rank 0.
    let s = a.suffixes.len().max(b.suffixes.len());
    for i in 0..s {
        let x = a.suffixes.get(i).copied().unwrap_or((0, 0));
        let y = b.suffixes.get(i).copied().unwrap_or((0, 0));
        if x != y {
            return Some(x.cmp(&y));
        }
    }
    Some(a.revision.cmp(&b.revision))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Ordering::{Equal, Greater, Less};

    /// Every expectation below was checked with `dpkg --compare-versions` on
    /// Debian 12 — the reference, not a reading of the policy text. The first
    /// block is pairs the old generic order got wrong on the real OSV export.
    #[test]
    fn deb_cmp_matches_dpkg() {
        let cases: &[(&str, &str, Ordering)] = &[
            // epoch: always first
            ("2:23.0.0-3", "2013.2.3-1", Greater),
            ("1:7.0+dfsg-1", "1.7.0+dfsg-4", Greater),
            ("2012.1.1-4", "2:25.0.0-2", Less),
            ("2:26.0.0~rc1-3", "2012.1.1-15", Greater),
            // tilde: below everything, even the end of the string
            ("3.20240514.1", "3.20240514.1~deb11u1", Greater),
            ("1.0~rc1", "1.0", Less),
            ("1.0~~", "1.0~", Less),
            ("3.0.13-1~deb12u1", "3.0.13-1", Less),
            // the bookworm openssl and tar of the false positives
            ("3.0.22-1~deb12u2", "3.0.13-1~deb12u1", Greater),
            ("3.0.22-1~deb12u2", "3.1.5-1", Less),
            ("1.34+dfsg-1.2+deb12u1", "1.34+dfsg-1.2+deb12u1", Equal),
            ("1.34+dfsg-1.2+deb12u1", "1.34+dfsg-1+deb11u1", Greater),
            // letters before symbols, numbers numerically, leading zeros
            ("1.0a", "1.0+", Less),
            ("1.10", "1.9", Greater),
            ("1.001", "1.1", Equal),
            ("2.36-9", "2.37", Less),
            ("2.36-9+deb12u14", "2.36-9+deb12u4", Greater),
            ("1.0", "1.0-0", Equal),
        ];
        for (a, b, want) in cases {
            assert_eq!(deb_cmp(a, b), *want, "{a} vs {b}");
            assert_eq!(deb_cmp(b, a), want.reverse(), "{b} vs {a}");
        }
    }

    #[test]
    fn apk_cmp_follows_apk() {
        let cases: &[(&str, &str, Ordering)] = &[
            ("1.36.1-r20", "1.37.0", Less),
            ("1.3.1-r0", "1.3", Greater),
            ("3.1.8-r1", "3.1.8", Greater),
            ("1.2.3-r1", "1.2.3-r10", Less),
            ("3.0.0_rc1", "3.0.0", Less),
            ("3.0.0_alpha2", "3.0.0_beta1", Less),
            ("3.0.0", "3.0.0_p1", Less),
            ("1.2", "1.2a", Less),
            ("1.2", "1.2.1", Less),
            ("3.1.4-r3", "3.1.4-r3", Equal),
        ];
        for (a, b, want) in cases {
            assert_eq!(apk_cmp(a, b), Some(*want), "{a} vs {b}");
            assert_eq!(apk_cmp(b, a), Some(want.reverse()), "{b} vs {a}");
        }
        // Not an apk version: the caller falls back to the generic order.
        assert_eq!(apk_cmp("1.0+dfsg-1", "1.0"), None);
    }
}
