//! How a node snapshot names a volume's data (ADR-0155 D6).

/// The directory of the namespaces' volumes in an archive, as in the state root.
pub const NS_MEMBERS: &str = ".ns";

/// How the archive names a volume's data, without `volumes/` and `.tar.gz`.
pub fn volume_member(namespace: Option<&str>, name: &str) -> String {
    match namespace {
        Some(ns) => format!("{NS_MEMBERS}/{ns}/{name}"),
        None => name.to_string(),
    }
}

/// The volume a member names: the inverse of [`volume_member`], or `None` for
/// what no volume can be called. Both halves become path components.
pub fn parse_volume_member(member: &str) -> Option<(Option<&str>, &str)> {
    let (namespace, name) = match member.strip_prefix(".ns/") {
        Some(rest) => {
            let (ns, name) = rest.split_once('/')?;
            (Some(ns), name)
        }
        None => (None, member),
    };
    let ok =
        valid_volume_member(name) && namespace.is_none_or(delonix_storage::pool::valid_namespace);
    ok.then_some((namespace, name))
}

/// A volume's name, as the archive spells it.
///
/// The restore keeps the extraction inside its staging directory, but the name
/// ALSO becomes an argument to `VolumeStore::inspect` and, through it, a path
/// under `volumes/`: the store's own rule, and no leading `.`.
pub fn valid_volume_member(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_member_names_a_volume_or_nothing() {
        for (ns, name) in [(None, "db"), (Some("team-a"), "db"), (None, "team-a")] {
            let member = volume_member(ns, name);
            assert_eq!(parse_volume_member(&member), Some((ns, name)));
        }
        for bad in [
            "",
            ".ns",
            ".ns/",
            ".ns/a",
            ".ns//db",
            ".ns/../db",
            ".ns/a/",
            ".ns/a/..",
            ".ns/a/b/c",
            ".ns/-a/db",
            "a/b",
            "../db",
            "/db",
        ] {
            assert_eq!(parse_volume_member(bad), None, "{bad:?}");
        }
    }
}
