//! A `--tmpfs target[:options]` spec, split into what `mount(2)` takes as FLAGS
//! and what it takes as tmpfs DATA. PURE.
//!
//! The init handed the whole option string to `mount(2)` as data, so every
//! option that is a mount flag — `exec`, `noexec`, `nosuid`, `ro`, `noatime` —
//! failed with `EINVAL` and the container exited 126 (issue #1079). Docker and
//! Podman accept them, so a command line that works there did not start here,
//! and a `noexec` tmpfs could not be asked for at all.
//!
//! The split is decided here, once, and read by two places that must agree: the
//! preflight (`check_run_opts`), which refuses an unknown word BY NAME before
//! anything exists, and the init (`delonix-linux`), which turns the result into
//! `MsFlags`.

/// What a `--tmpfs` spec asks of the mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmpfsMount {
    /// The path inside the container.
    pub target: String,
    /// `noexec` asked (the default, and `exec`, leave execution allowed).
    pub noexec: bool,
    /// `ro` asked (`rw` is the default).
    pub readonly: bool,
    /// The access-time flag asked, if any (the kernel's default is `relatime`).
    pub atime: Option<Atime>,
    /// `nodiratime` asked.
    pub nodiratime: bool,
    /// The tmpfs data options (`size=`, `mode=`, `uid=`, …), comma-joined in
    /// the order written. Never a flag word.
    pub data: String,
}

/// The access-time mount flag a spec asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Atime {
    /// `noatime`.
    NoAtime,
    /// `relatime`.
    RelAtime,
    /// `strictatime`.
    StrictAtime,
}

/// The tmpfs data keys the kernel understands (`mm/shmem.c`). A key outside
/// this list is refused rather than handed over to fail as `EINVAL` inside the
/// container's init.
const DATA_KEYS: &[&str] = &[
    "size",
    "nr_blocks",
    "nr_inodes",
    "mode",
    "uid",
    "gid",
    "huge",
    "mpol",
    "inode32",
    "inode64",
];

/// Parses `target[:options]`. Without options the mount is `mode=1777`, which is
/// what the engine always mounted. An unknown option, a `suid`/`dev` (the engine
/// always mounts a tmpfs `nosuid,nodev`) and an empty target are refused, each by
/// name.
pub fn parse_tmpfs(spec: &str) -> Result<TmpfsMount, String> {
    let (target, opts) = match spec.split_once(':') {
        Some((t, o)) => (t, Some(o)),
        None => (spec, None),
    };
    if target.is_empty() || !target.starts_with('/') {
        return Err(format!(
            "--tmpfs {spec}: the target must be an absolute path"
        ));
    }
    let mut m = TmpfsMount {
        target: target.to_string(),
        noexec: false,
        readonly: false,
        atime: None,
        nodiratime: false,
        data: String::new(),
    };
    let Some(opts) = opts else {
        m.data = "mode=1777".to_string();
        return Ok(m);
    };
    let mut data: Vec<&str> = Vec::new();
    for word in opts.split(',').filter(|w| !w.is_empty()) {
        match word {
            "exec" => m.noexec = false,
            "noexec" => m.noexec = true,
            "rw" => m.readonly = false,
            "ro" => m.readonly = true,
            // Always on: the engine mounts every tmpfs nosuid,nodev.
            "nosuid" | "nodev" => {}
            "suid" | "dev" => {
                return Err(format!(
                    "--tmpfs {target}: '{word}' is not allowed — the engine always mounts a \
                     tmpfs nosuid,nodev"
                ))
            }
            "noatime" => m.atime = Some(Atime::NoAtime),
            "relatime" => m.atime = Some(Atime::RelAtime),
            "strictatime" => m.atime = Some(Atime::StrictAtime),
            "nodiratime" => m.nodiratime = true,
            _ => {
                let key = word.split_once('=').map_or(word, |(k, _)| k);
                if !DATA_KEYS.contains(&key) {
                    return Err(format!(
                        "--tmpfs {target}: unknown option '{word}' (flags: exec, noexec, ro, rw, \
                         nosuid, nodev, noatime, relatime, strictatime, nodiratime; data: {})",
                        DATA_KEYS.join(", ")
                    ));
                }
                data.push(word);
            }
        }
    }
    m.data = data.join(",");
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_target_keeps_the_mode_the_engine_always_mounted() {
        let m = parse_tmpfs("/tmp").unwrap();
        assert_eq!(m.data, "mode=1777");
        assert!(!m.noexec && !m.readonly);
    }

    #[test]
    fn flag_words_leave_the_data_and_become_flags() {
        let m = parse_tmpfs("/tmp:rw,noexec,nosuid,size=1g").unwrap();
        assert!(m.noexec);
        assert!(!m.readonly);
        assert_eq!(m.data, "size=1g", "a flag word reached the tmpfs data");
    }

    #[test]
    fn exec_clears_an_earlier_noexec_and_ro_is_a_flag() {
        let m = parse_tmpfs("/x:noexec,exec,ro,mode=0700").unwrap();
        assert!(!m.noexec);
        assert!(m.readonly);
        assert_eq!(m.data, "mode=0700");
    }

    #[test]
    fn the_atime_words_are_flags() {
        let m = parse_tmpfs("/x:noatime,nodiratime").unwrap();
        assert_eq!(m.atime, Some(Atime::NoAtime));
        assert!(m.nodiratime);
        assert_eq!(m.data, "");
    }

    #[test]
    fn suid_dev_and_unknown_words_are_refused_by_name() {
        for (spec, word) in [
            ("/x:suid", "suid"),
            ("/x:dev", "dev"),
            ("/x:bogus=1", "bogus=1"),
        ] {
            let e = parse_tmpfs(spec).unwrap_err();
            assert!(e.contains(&format!("'{word}'")), "{spec}: {e}");
        }
    }

    #[test]
    fn a_relative_or_empty_target_is_refused() {
        assert!(parse_tmpfs(":size=1g").is_err());
        assert!(parse_tmpfs("tmp").is_err());
    }
}
