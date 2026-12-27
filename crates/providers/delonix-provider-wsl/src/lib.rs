//! WSL2 as a Delonix guest provider (ADR-0036 phase 1, ADR-0148).
//!
//! The Windows half of "run Delonix on a non-Linux laptop". Windows already
//! ships the hypervisor, the kernel and the integration with both, so this crate
//! drives `wsl.exe` and builds nothing of its own: the same posture the Linux
//! side takes with `virsh` and `qemu-img`.
//!
//! What WSL2 gives for free, and macOS needs code for: a port listening on the
//! guest's loopback is reachable on the host's, the host's drives are mounted
//! under `/mnt`, and a console attached to `wsl.exe` is a terminal in the guest.
//!
//! The crate compiles on every target. Only `wsl.exe` is missing off Windows,
//! and that is what the caller is told.

// One exception, `keep_own_streams`: std has no safe way to say it.
#![deny(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// What can go wrong, in this crate's own terms.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// There is no usable WSL2 on this host.
    #[error("{0}")]
    Unavailable(String),
    /// `wsl.exe` refused, in its own words.
    #[error("{context}: {detail}")]
    Refused { context: String, detail: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// A way to drive `wsl.exe`.
#[derive(Debug, Clone)]
pub struct Wsl {
    program: PathBuf,
}

impl Default for Wsl {
    fn default() -> Self {
        Self::at("wsl.exe")
    }
}

/// Who runs a command in the guest, and where.
#[derive(Debug, Clone, Copy, Default)]
pub struct Session<'a> {
    /// `None` is the distribution's own default account.
    pub user: Option<&'a str>,
    /// A directory of the HOST. `wsl.exe` translates it, and falls back to the
    /// guest's home when the drive is not mounted there.
    pub dir: Option<&'a Path>,
}

impl Wsl {
    /// Drive a specific executable. Tests give a stand-in.
    pub fn at(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    fn command<S: AsRef<std::ffi::OsStr>>(&self, args: &[S]) -> Command {
        let mut c = Command::new(&self.program);
        // Without it `wsl.exe` answers in UTF-16. An older one ignores the
        // variable, which is why `text` still recognises that form.
        c.env("WSL_UTF8", "1").args(args);
        c
    }

    fn output<S: AsRef<std::ffi::OsStr>>(&self, args: &[S]) -> Result<Output> {
        self.command(args)
            .stdin(Stdio::null())
            .output()
            .map_err(missing)
    }

    fn expect<S: AsRef<std::ffi::OsStr>>(&self, context: &str, args: &[S]) -> Result<String> {
        let out = self.output(args)?;
        if out.status.success() {
            return Ok(text(&out.stdout));
        }
        // `wsl.exe` writes its own failures to stdout.
        let said = [text(&out.stdout), text(&out.stderr)].join("\n");
        Err(Error::Refused {
            context: context.into(),
            detail: said.trim().into(),
        })
    }

    /// The version report of an installed WSL. Fails when there is none.
    pub fn version(&self) -> Result<String> {
        let all = self.expect("asking WSL for its version", &["--version"])?;
        Ok(all.lines().next().unwrap_or_default().trim().to_string())
    }

    /// Every registered distribution, or only the running ones.
    ///
    /// The `--quiet` forms, never the table: its STATE column is translated into
    /// the language of Windows.
    pub fn list(&self, running: bool) -> Result<Vec<String>> {
        let mut args = vec!["--list", "--quiet"];
        if running {
            args.push("--running");
        }
        // With nothing to list it exits non-zero, which is an answer.
        let out = self.output(&args)?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        Ok(text(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(Into::into)
            .collect())
    }

    /// Register `rootfs` as a WSL2 distribution whose disk lives in `dir`.
    pub fn import(&self, distro: &str, dir: &Path, rootfs: &Path) -> Result<()> {
        self.expect(
            "importing the guest into WSL",
            &[
                "--import".as_ref(),
                distro.as_ref(),
                dir.as_os_str(),
                rootfs.as_os_str(),
                "--version".as_ref(),
                "2".as_ref(),
            ],
        )
        .map(drop)
    }

    /// Stop one distribution. Its processes are killed, not asked.
    pub fn terminate(&self, distro: &str) -> Result<()> {
        self.expect("stopping the guest", &["--terminate", distro])
            .map(drop)
    }

    /// Delete one distribution AND its disk.
    pub fn unregister(&self, distro: &str) -> Result<()> {
        self.expect("deleting the guest", &["--unregister", distro])
            .map(drop)
    }

    /// Run a command in the guest on this process's own streams, and return its
    /// exit code.
    pub fn run(&self, distro: &str, s: Session, argv: &[String]) -> Result<i32> {
        let status = self
            .command(&exec_args(distro, s, argv))
            .status()
            .map_err(missing)?;
        Ok(status.code().unwrap_or(1))
    }

    /// Run a command in the guest and keep what it printed.
    pub fn capture(&self, distro: &str, s: Session, argv: &[String]) -> Result<(bool, String)> {
        let out = self.output(&exec_args(distro, s, argv))?;
        let mut said = text(&out.stdout);
        if !out.status.success() {
            said.push_str(&text(&out.stderr));
        }
        Ok((out.status.success(), said.trim().to_string()))
    }

    /// Keep the guest up after this process is gone.
    ///
    /// WSL shuts a distribution down once no `wsl.exe` is attached to it, and
    /// services running inside do not count: a detached container would die
    /// seconds after the command that started it. One idle, windowless session
    /// holds it, and `terminate` ends that session with the guest.
    pub fn hold(&self, distro: &str) -> Result<()> {
        let argv = ["sleep".to_string(), "infinity".to_string()];
        let mut c = self.command(&exec_args(distro, Session::default(), &argv));
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        }
        #[cfg(windows)]
        keep_own_streams()?;
        c.spawn().map_err(missing)?;
        Ok(())
    }
}

/// Stop the children of this process from inheriting its own standard streams.
///
/// Windows hands a child EVERY inheritable handle, not only the three it was
/// given. When this process's output is a pipe, the session `hold` leaves behind
/// kept that pipe open, and whoever captured `delonix machine start` waited for an
/// end that never came. A child that is meant to share these streams still does:
/// std duplicates them for it.
#[cfg(windows)]
#[allow(unsafe_code)]
fn keep_own_streams() -> Result<()> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    const HANDLE_FLAG_INHERIT: u32 = 1;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }
    for h in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        // A process without a console has none of them.
        if h.is_null() {
            continue;
        }
        // SAFETY: `h` is this process's own standard handle, open for as long as
        // the process is, and the call only changes its inheritance flag.
        if unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// The arguments that run `argv` in a guest.
///
/// `--exec` and not `--`: the second hands the words to a shell that parses them
/// again, and an argument with a space or a `$` arrives as something else.
fn exec_args(distro: &str, s: Session, argv: &[String]) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = vec!["--distribution".into(), distro.into()];
    if let Some(u) = s.user {
        a.extend(["--user".into(), u.into()]);
    }
    if let Some(d) = s.dir {
        a.extend(["--cd".into(), d.into()]);
    }
    // With no command it opens the account's shell.
    if !argv.is_empty() {
        a.push("--exec".into());
        a.extend(argv.iter().map(Into::into));
    }
    a
}

fn missing(e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        Error::Unavailable(
            "there is no `wsl.exe` on this host. On Windows 10 2004 or later, `wsl --install \
             --no-distribution` in an administrator's terminal adds it."
                .into(),
        )
    } else {
        Error::Io(e)
    }
}

/// Decode what `wsl.exe` printed: UTF-8, or UTF-16LE from one too old to be told.
fn text(b: &[u8]) -> String {
    let b = b.strip_prefix(&[0xff, 0xfe]).unwrap_or(b);
    if b.len() >= 2 && b.len().is_multiple_of(2) && b.contains(&0) {
        let units: Vec<u16> = b
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(b).into_owned()
}

/// A Windows path as the guest sees it: `C:\src` is `/mnt/c/src`.
///
/// `None` for anything that is not an absolute path on a drive letter. A network
/// path (`\\server\share`) is one of those: WSL does not mount it.
pub fn guest_path(host: &str) -> Option<String> {
    let mut c = host.chars();
    let drive = c.next().filter(char::is_ascii_alphabetic)?;
    if c.next()? != ':' {
        return None;
    }
    let rest = c.as_str();
    if !rest.starts_with(['\\', '/']) {
        return None;
    }
    let rest = rest.replace('\\', "/");
    let rest = rest.trim_end_matches('/');
    Some(format!("/mnt/{}{rest}", drive.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_path_is_translated_and_nothing_else_is() {
        assert_eq!(
            guest_path(r"C:\Users\Ana Rita\src").as_deref(),
            Some("/mnt/c/Users/Ana Rita/src")
        );
        assert_eq!(guest_path("d:/data/").as_deref(), Some("/mnt/d/data"));
        assert_eq!(guest_path(r"C:\").as_deref(), Some("/mnt/c"));
        for other in ["/srv", "data", r"C:relative", r"\\server\share", "", "C:"] {
            assert_eq!(guest_path(other), None, "{other}");
        }
    }

    #[test]
    fn a_command_never_goes_through_a_shell() {
        let argv = ["/bin/dlx".to_string(), "a b".into(), "$HOME".into()];
        let s = Session {
            user: Some("delonix"),
            dir: Some(Path::new(r"C:\src")),
        };
        assert_eq!(
            exec_args("d", s, &argv),
            [
                "--distribution",
                "d",
                "--user",
                "delonix",
                "--cd",
                r"C:\src",
                "--exec",
                "/bin/dlx",
                "a b",
                "$HOME"
            ]
        );
        assert_eq!(
            exec_args("d", Session::default(), &[]),
            ["--distribution", "d"]
        );
    }

    #[test]
    fn both_encodings_of_wsls_output_read_the_same() {
        let utf16: Vec<u8> = "Ubuntu\r\ndelonix\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(text(&utf16), "Ubuntu\r\ndelonix\r\n");
        assert_eq!(text(b"Ubuntu\r\n"), "Ubuntu\r\n");
        assert_eq!(text(b""), "");
    }

    #[test]
    fn a_host_without_wsl_is_told_how_to_get_it() {
        let e = Wsl::at("/nonexistent/wsl.exe").version().unwrap_err();
        assert!(e.to_string().contains("wsl --install"), "{e}");
    }
}
