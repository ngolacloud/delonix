//! What the guest listens on, published on the host's loopback (ADR-0148).
//!
//! `delonix run -p 8080:80` publishes on the GUEST's loopback, because the guest
//! is the Linux host the engine sees. Without this module `curl localhost:8080`
//! on the host is refused, which is the first thing anybody tries.
//!
//! # Shape
//!
//! A thread of the supervisor holds one dedicated ssh connection to the guest.
//! Over it, a small loop reports the guest's listening TCP sockets whenever they
//! change; every difference becomes an `ssh -O forward` or `-O cancel` on that
//! same connection. There is no agent in the guest and no new process on the
//! host that outlives the supervisor's job: when the guest stops, the connection
//! dies and every forward dies with it.
//!
//! The listening sockets are the source, not the engine's own records, so a port
//! published by a container, a pod, a cluster or a process started over
//! `machine ssh` all appear, with no second list to keep in step.
//!
//! # Always loopback
//!
//! A guest socket on `0.0.0.0` is still published on `127.0.0.1` only. The guest
//! cannot tell "the operator asked for every address" from "a daemon in here
//! binds the wildcard by default", and guessing wrong would put the second one
//! on the operator's network.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::machine::{Config, Paths};
use crate::{guest, linux};

/// Ports of the guest itself, never of a workload: its ssh, its resolver, LLMNR.
const GUEST_OWN: [u16; 3] = [22, 53, 5355];

/// Ports below this need privilege on macOS, but ONLY on a specific address:
/// measured on macOS 26.5 as an ordinary user, `127.0.0.1:81` is refused with
/// EACCES and `0.0.0.0:81` binds.
const PRIVILEGED_BELOW: u16 = 1024;

/// The loop the guest runs. It prints one line per change, and one every ten
/// seconds regardless, so a forward refused because the host port was taken is
/// tried again after the port is freed.
const WATCH: &str = "p=x; n=0; while :; do \
    c=$(ss -Hltn | awk '{print $4}' | sort -u | tr '\\n' ' '); n=$((n+1)); \
    if [ \"$c\" != \"$p\" ] || [ $n -ge 10 ]; then echo \"$c\" || exit 0; p=$c; n=0; fi; \
    sleep 1; done";

/// One published port, as `machine ports` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Published {
    pub port: u16,
    /// `None` when it is reachable; otherwise why it is not.
    #[serde(default)]
    pub refused: Option<String>,
}

/// Read one line of the watcher: the local addresses `ss` printed.
///
/// Returns port -> the address to dial INSIDE the guest. An address that is
/// neither a wildcard nor loopback is skipped: it belongs to a network inside
/// the guest and is not what a published port looks like.
pub fn parse_listeners(line: &str) -> BTreeMap<u16, &'static str> {
    let mut out = BTreeMap::new();
    for word in line.split_whitespace() {
        let Some((addr, port)) = word.rsplit_once(':') else {
            continue;
        };
        let Ok(port) = port.parse::<u16>() else {
            continue;
        };
        if port == 0 || GUEST_OWN.contains(&port) {
            continue;
        }
        // `ss` appends the interface to a scoped address (`127.0.0.53%lo`).
        let addr = addr.split('%').next().unwrap_or(addr);
        let addr = addr.trim_start_matches('[').trim_end_matches(']');
        let dial = match addr {
            "*" | "0.0.0.0" | "::" | "127.0.0.1" => "127.0.0.1",
            "::1" => "[::1]",
            _ => continue,
        };
        // IPv4 loopback wins when both families listen on the port.
        let slot = out.entry(port).or_insert(dial);
        if dial == "127.0.0.1" {
            *slot = dial;
        }
    }
    out
}

/// The published ports recorded by the running supervisor.
pub fn read(paths: &Paths) -> Vec<Published> {
    std::fs::read(paths.ports())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_state(paths: &Paths, state: &BTreeMap<u16, Published>) {
    let list: Vec<&Published> = state.values().collect();
    let tmp = paths.ports().with_extension("json.tmp");
    let done = serde_json::to_vec_pretty(&list)
        .map_err(std::io::Error::other)
        .and_then(|b| std::fs::write(&tmp, b))
        .and_then(|()| std::fs::rename(&tmp, paths.ports()));
    if let Err(e) = done {
        log(&format!("cannot record the published ports: {e}"));
    }
}

/// The supervisor's stderr is `vmm.log`.
fn log(msg: &str) {
    let _ = writeln!(std::io::stderr(), "publish: {msg}");
}

/// Follow the guest for as long as this process lives. Never returns.
pub fn follow_guest(paths: &Paths, cfg: &Config) -> ! {
    loop {
        if let Ok(Some(ip)) = guest::address(cfg) {
            if guest::reachable(paths, cfg, &ip) {
                if let Err(e) = session(paths, cfg, &ip) {
                    log(&e.to_string());
                }
                // Whatever was published died with the connection.
                let _ = std::fs::remove_file(paths.ports());
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// The dedicated connection's control path. Not the one commands share: that one
/// expires seconds after the last command, and would take the forwards with it.
pub fn control(paths: &Paths) -> PathBuf {
    paths.dir.join("fwd.sock")
}

/// Kills the watcher (and with it the connection) on every way out.
struct Watcher(Child);

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn session(paths: &Paths, cfg: &Config, ip: &str) -> std::io::Result<()> {
    let ctl = control(paths);
    let _ = std::fs::remove_file(&ctl);
    let mut child = Watcher(
        Command::new("ssh")
            .args(guest::ssh_base_args(paths))
            .args(["-o", "ControlMaster=yes", "-o"])
            .arg(format!("ControlPath={}", ctl.display()))
            .args(["-o", "BatchMode=yes", "-o", "StreamLocalBindUnlink=yes"])
            .arg(format!("{}@{ip}", cfg.guest_user))
            .arg("--")
            .arg(WATCH)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let out = child
        .0
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("the watcher has no stdout"))?;

    let mut state: BTreeMap<u16, Published> = BTreeMap::new();
    let mut live: BTreeMap<u16, Forward> = BTreeMap::new();
    let mut docker_up = false;
    for line in BufReader::new(out).lines() {
        let line = line?;
        if cfg.docker_api && !docker_up {
            docker_up = docker_socket(paths, cfg, ip, &ctl);
        }
        let want = parse_listeners(&line);
        let gone: BTreeSet<u16> = state
            .keys()
            .filter(|p| !want.contains_key(p))
            .copied()
            .collect();
        for port in gone {
            state.remove(&port);
            if let Some(f) = live.remove(&port) {
                f.cancel(&ctl);
                log(&format!("withdrew 127.0.0.1:{port}"));
            }
        }
        for (port, dial) in want {
            if live.contains_key(&port) {
                continue;
            }
            let refused = match Forward::open(paths, &ctl, port, dial) {
                Ok(f) => {
                    live.insert(port, f);
                    log(&format!("published 127.0.0.1:{port}"));
                    None
                }
                Err(e) => Some(e.to_string()),
            };
            let now = Published { port, refused };
            // Said once per change of answer, not every heartbeat.
            if state.get(&port) != Some(&now) {
                if let Some(why) = &now.refused {
                    log(&format!("cannot publish 127.0.0.1:{port}: {why}"));
                }
                state.insert(port, now);
            }
        }
        write_state(paths, &state);
    }
    for f in live.into_values() {
        f.stop_listening();
    }
    Err(std::io::Error::other("the connection to the guest ended"))
}

/// One live forward, in the form that undoes it.
struct Forward {
    /// Exactly what was given to `-L`, which is what `-O cancel` wants back.
    spec: String,
    /// The host-side listener of a privileged port.
    low: Option<LowPort>,
}

impl Forward {
    fn open(paths: &Paths, ctl: &Path, port: u16, dial: &str) -> std::io::Result<Self> {
        if port < PRIVILEGED_BELOW {
            let sock = paths.dir.join(format!("p{port}.sock"));
            // The host port first: if it is taken there is nothing to forward.
            let low = LowPort::listen(port, sock.clone())?;
            let spec = format!("{}:{dial}:{port}", sock.display());
            if let Err(e) = mux(ctl, "forward", &spec) {
                low.stop();
                return Err(e);
            }
            return Ok(Self {
                spec,
                low: Some(low),
            });
        }
        // Asked before ssh is: ssh's own refusal does not say WHY.
        TcpListener::bind(("127.0.0.1", port))?;
        let spec = format!("127.0.0.1:{port}:{dial}:{port}");
        mux(ctl, "forward", &spec)?;
        Ok(Self { spec, low: None })
    }

    fn cancel(self, ctl: &Path) {
        if let Err(e) = mux(ctl, "cancel", &self.spec) {
            log(&format!("cancelling {}: {e}", self.spec));
        }
        self.stop_listening();
    }

    fn stop_listening(self) {
        if let Some(low) = self.low {
            low.stop();
        }
    }
}

/// Ask the running connection for something (`forward`, `cancel`).
fn mux(ctl: &Path, verb: &str, spec: &str) -> std::io::Result<()> {
    let out = Command::new("ssh")
        .arg("-S")
        .arg(ctl)
        .args(["-O", verb, "-L", spec, "guest"])
        .stdin(Stdio::null())
        .output()?;
    if out.status.success() {
        return Ok(());
    }
    Err(std::io::Error::other(
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

/// A host port below 1024, held without privilege.
///
/// macOS lets an ordinary user bind such a port on the wildcard only, so this
/// listens there and closes every connection that did not come from loopback
/// before reading a byte of it. The published port stays loopback-only, like all
/// the others.
struct LowPort {
    stop: Arc<AtomicBool>,
    port: u16,
}

impl LowPort {
    fn listen(port: u16, sock: PathBuf) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", port))?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                if !conn.peer_addr().is_ok_and(|a| from_loopback(&a)) {
                    continue;
                }
                let sock = sock.clone();
                std::thread::spawn(move || {
                    let _ = relay(conn, &sock);
                });
            }
        });
        Ok(Self { stop, port })
    }

    fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        // `accept` only looks at the flag when a connection wakes it.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn from_loopback(a: &SocketAddr) -> bool {
    a.ip().is_loopback()
}

/// Copy both ways, passing each side's end-of-stream on. A half-closed
/// connection is legitimate: a client may finish sending and still be reading.
fn relay(tcp: TcpStream, sock: &Path) -> std::io::Result<()> {
    let unix = UnixStream::connect(sock)?;
    let (mut tcp_in, mut unix_out) = (tcp.try_clone()?, unix.try_clone()?);
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut tcp_in, &mut unix_out);
        let _ = unix_out.shutdown(std::net::Shutdown::Write);
    });
    let (mut unix_in, mut tcp_out) = (unix, tcp);
    let _ = std::io::copy(&mut unix_in, &mut tcp_out);
    let _ = tcp_out.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
    Ok(())
}

/// The shell that starts the API unit once and prints its socket. The unit needs
/// what [`linux::engine_argv`] gives a forwarded command, for the same reasons.
fn docker_api_script(engine: &str) -> String {
    format!(
        "u=delonix-docker-api; s=$XDG_RUNTIME_DIR/$u.sock; \
         systemctl --user is-active -q $u || {{ systemctl --user reset-failed $u 2>/dev/null; \
         systemd-run --user -q --collect --unit=$u --setenv=PATH={path} \
           --property=Delegate=yes {engine} serve docker-api --addr unix://$s; }}; \
         i=0; while [ ! -S $s ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; \
         [ -S $s ] && echo $s",
        path = linux::ENGINE_PATH
    )
}

/// Serve the engine's Docker API slice in the guest and bring its socket here.
///
/// `systemd-run --user` with a fixed unit name, so a reconnection finds the one
/// that is already serving instead of starting a second. Opt-in
/// (`Config::docker_api`): it is a resident process, and the engine has none by
/// default.
fn docker_socket(paths: &Paths, cfg: &Config, ip: &str, ctl: &Path) -> bool {
    let script = docker_api_script(&crate::linux::engine_command(cfg));
    let remote = match guest::capture_in_guest(paths, cfg, ip, &["sh", "-c", &script]) {
        Ok((true, path)) if !path.is_empty() => path,
        Ok(_) => {
            log("the guest's Docker API did not start");
            return false;
        }
        Err(e) => {
            log(&format!("the guest's Docker API: {e}"));
            return false;
        }
    };
    let local = paths.docker_sock();
    let _ = std::fs::remove_file(&local);
    match mux(ctl, "forward", &format!("{}:{remote}", local.display())) {
        Ok(()) => {
            log(&format!("Docker API at {}", local.display()));
            true
        }
        Err(e) => {
            log(&format!("the Docker API socket: {e}"));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn the_docker_api_unit_can_reach_nft_and_set_limits() {
        let s = docker_api_script("/bin/dlx");
        assert!(
            s.contains(&format!("--setenv=PATH={}", linux::ENGINE_PATH)),
            "{s}"
        );
        assert!(s.contains("--property=Delegate=yes /bin/dlx serve"), "{s}");
    }

    #[test]
    fn the_guests_own_services_are_never_published() {
        let got = parse_listeners("0.0.0.0:22 [::]:22 127.0.0.53%lo:53 127.0.0.1:8080");
        assert_eq!(got.into_iter().collect::<Vec<_>>(), [(8080, "127.0.0.1")]);
    }

    #[test]
    fn an_address_on_a_network_inside_the_guest_is_not_a_published_port() {
        assert!(parse_listeners("10.88.0.1:5000 192.168.64.3:9000 garbage").is_empty());
    }

    #[test]
    fn a_port_on_both_families_is_dialled_once_over_ipv4() {
        for line in ["[::1]:80 127.0.0.1:80", "127.0.0.1:80 [::1]:80"] {
            let got = parse_listeners(line);
            assert_eq!(got.into_iter().collect::<Vec<_>>(), [(80, "127.0.0.1")]);
        }
        assert_eq!(parse_listeners("[::1]:81").get(&81), Some(&"[::1]"));
        assert_eq!(parse_listeners("*:82").get(&82), Some(&"127.0.0.1"));
    }

    #[test]
    fn a_connection_from_the_network_is_not_loopback() {
        assert!(from_loopback(&"127.0.0.1:5".parse().unwrap()));
        assert!(!from_loopback(&"192.168.1.20:5".parse().unwrap()));
    }

    /// The reply must arrive after the client has finished sending: a relay that
    /// closes both ways on the first end-of-stream loses it.
    #[test]
    fn a_relay_passes_a_half_close_on_and_still_returns_the_reply() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s");
        let server = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let echo = std::thread::spawn(move || {
            let (mut c, _) = server.accept().unwrap();
            let mut all = String::new();
            c.read_to_string(&mut all).unwrap();
            write!(c, "got {all}").unwrap();
        });
        let front = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(front.local_addr().unwrap()).unwrap();
        let (accepted, _) = front.accept().unwrap();
        let relay = std::thread::spawn(move || relay(accepted, &sock));
        client.write_all(b"ping").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "got ping");
        echo.join().unwrap();
        relay.join().unwrap().unwrap();
    }
}
