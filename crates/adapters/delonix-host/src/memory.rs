//! A place for what must not be written to disk (ADR-0157).

use std::io::Read;
use std::path::PathBuf;

/// A directory on a memory filesystem that this user can write to. Checked, not
/// assumed: `/run` is an ordinary directory in many containers. Shared with
/// other users where it is `/dev/shm`, so whoever creates something in it gives
/// it a name nobody can guess and a mode of its own.
pub fn memory_dir() -> Option<PathBuf> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let own = if uid == 0 {
        "/run".to_string()
    } else {
        format!("/run/user/{uid}")
    };
    [own, "/dev/shm".to_string()]
        .into_iter()
        .map(PathBuf::from)
        .find(|d| in_memory(d) && writable(d))
}

#[cfg(target_os = "linux")]
fn in_memory(dir: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    const TMPFS: i64 = 0x0102_1994;
    const RAMFS: i64 = 0x8584_58f6;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is NUL-terminated and `st` is a plain struct the call fills.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let ok = unsafe { libc::statfs(path.as_ptr(), &mut st) } == 0;
    // Masked: a 32-bit magic number, in a field whose width and sign vary.
    ok && [TMPFS, RAMFS].contains(&(st.f_type as i64 & 0xffff_ffff))
}

#[cfg(not(target_os = "linux"))]
fn in_memory(_dir: &std::path::Path) -> bool {
    false
}

fn writable(dir: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(dir.as_os_str().as_bytes())
        // SAFETY: `p` is NUL-terminated and outlives the call.
        .is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::W_OK | libc::X_OK) } == 0)
}

/// `N` bytes from the kernel's random source.
pub fn random_bytes<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut b = [0u8; N];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_disk_is_not_memory() {
        assert!(!in_memory(std::path::Path::new("/proc")));
        assert!(!in_memory(std::path::Path::new("/nowhere")));
        if let Some(d) = memory_dir() {
            assert!(in_memory(&d) && d.is_dir(), "{}", d.display());
        }
    }

    #[test]
    fn two_draws_differ() {
        assert_ne!(random_bytes::<16>().unwrap(), random_bytes::<16>().unwrap());
    }
}
