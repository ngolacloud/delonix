//! ADR-0130 D2 for a libvirt VM on a `nat` or `bridge` network: its published
//! ports are forwarded by a small relay of this engine's own, one per VM, that
//! listens on the host and connects to the guest's address.
//!
//! Not a DNAT, which is what the ADR first named, for two reasons measured on
//! the reference host (2026-12-14):
//!
//! - a rootless engine cannot write the host's nftables at all (`nft list
//!   tables` → `Operation not permitted (you must be root)`), and the VM's
//!   network is libvirt's `virbr0`, in the HOST network namespace — not the
//!   holder's, where the cloud-hypervisor path installs its DNAT;
//! - even as root, a DNAT that serves `127.0.0.1` (the default bind address,
//!   ADR-0130 D1) needs `net.ipv4.conf.*.route_localnet=1`, a host-wide sysctl
//!   that is `0` there and that this engine has no business flipping.
//!
//! The host does route to the guest (`192.168.122.0/24 dev virbr0`), so an
//! ordinary process in the host namespace reaches it: the same shape as the
//! `ingress-proxy` this engine already runs on the host, and as the `passt`
//! libvirt itself runs per VM in user mode.
//!
//! The relay is `delonix vm-port-forward --config <file>`, started by `boot`
//! through the launcher the `delonix` binary registers (`PortRelayLauncher`)
//! BEFORE the domain starts (so a port already taken fails the boot with
//! nothing running) and killed by `stop`. It binds every port or none, and
//! asks for the guest's address when a connection arrives, not when it starts:
//! a nat guest gets its address from DHCP after it boots.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use delonix_compute::vm_error::Error;

/// The hidden subcommand of the `delonix` binary that runs [`run`].
pub const SUBCOMMAND: &str = "vm-port-forward";

/// How long an address read from libvirt is trusted before it is read again.
const ADDRESS_TTL: Duration = Duration::from_secs(10);
/// How long a UDP client may stay silent before its upstream socket is closed.
const UDP_IDLE: Duration = Duration::from_secs(60);
/// How long `boot` waits for the relay to say it holds every port.
const READY_WAIT: Duration = Duration::from_secs(5);

/// Which VM the relay forwards to: what [`resolve`] needs to read its address.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Target {
    pub uri: String,
    pub name: String,
    pub mac: String,
    pub lease_floor: Option<String>,
    pub static_ip: Option<String>,
}

/// One published port, read from the canonical `addr:host:guest/proto` spec.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Forward {
    pub listen: SocketAddr,
    pub guest: u16,
    pub udp: bool,
}

/// The canonical specs → forwards. A spec that does not parse is an error, not
/// a port silently left out. **Pure.**
pub(crate) fn forwards(ports: &[String]) -> Result<Vec<Forward>, String> {
    ports
        .iter()
        .map(|spec| {
            let (addr, host, guest, proto) = crate::canonical_publish(spec)
                .ok_or_else(|| format!("'{spec}' is not a canonical published port"))?;
            let ip: IpAddr = addr
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse()
                .map_err(|_| format!("'{spec}': '{addr}' is not an IP address"))?;
            Ok(Forward {
                listen: SocketAddr::new(ip, host),
                guest,
                udp: proto == "udp",
            })
        })
        .collect()
}

/// `{name}.port-forward.{json,pid,log}` in the backend's VM directory.
fn files(vmdir: &Path, name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let f = |ext: &str| vmdir.join(format!("{name}.port-forward.{ext}"));
    (f("json"), f("pid"), f("log"))
}

fn config_json(target: &Target, ports: &[String]) -> serde_json::Value {
    serde_json::json!({
        "uri": target.uri,
        "name": target.name,
        "mac": target.mac,
        "lease_floor": target.lease_floor,
        "static_ip": target.static_ip,
        "ports": ports,
    })
}

fn parse_config(v: &serde_json::Value) -> Option<(Target, Vec<String>)> {
    let s = |k: &str| v.get(k)?.as_str().map(str::to_string);
    let target = Target {
        uri: s("uri")?,
        name: s("name")?,
        mac: s("mac")?,
        lease_floor: s("lease_floor"),
        static_ip: s("static_ip"),
    };
    let ports = v
        .get("ports")?
        .as_array()?
        .iter()
        .map(|p| p.as_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    Some((target, ports))
}

/// Starts the relay for `target` and returns once it holds every port in
/// `ports`, or with the reason it could not. Any relay left from an earlier
/// boot of the same VM is stopped first. Nothing to forward: nothing started.
pub(crate) fn spawn(vmdir: &Path, target: &Target, ports: &[String]) -> Result<(), Error> {
    stop(vmdir, &target.name);
    if ports.is_empty() {
        return Ok(());
    }
    let fail = |message: String| Error::Command {
        context: "vm",
        message: format!(
            "VM '{}': publishing {} on the host: {message}",
            target.name,
            ports.join(", ")
        ),
    };
    // Refused here, in the caller, with the spec named — not in a child that
    // can only say so through a pipe.
    forwards(ports).map_err(fail)?;
    let (cfg_path, pid_path, log_path) = files(vmdir, &target.name);
    let body = serde_json::to_vec(&config_json(target, ports)).map_err(|e| fail(e.to_string()))?;
    delonix_host::write_atomic_mode(&cfg_path, &body, Some(0o600))
        .map_err(|e| fail(format!("writing {}: {e}", cfg_path.display())))?;
    let Some(launcher) = delonix_compute::vm_registry::port_relay() else {
        let _ = std::fs::remove_file(&cfg_path);
        return Err(fail(format!(
            "this process cannot start the relay (only the `delonix` CLI runs `{SUBCOMMAND}`)"
        )));
    };
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| fail(format!("{}: {e}", log_path.display())))?;
    let mut child = launcher
        .launch(&cfg_path, log)
        .map_err(|e| fail(format!("{SUBCOMMAND}: {e}")))?;
    let Some(out) = child.stdout.take() else {
        let _ = child.kill();
        return Err(fail("no pipe to the relay".into()));
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(out).read_line(&mut line);
        let _ = tx.send(line);
    });
    let said = rx.recv_timeout(READY_WAIT).unwrap_or_default();
    let said = said.trim();
    if said != "ready" {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&cfg_path);
        return Err(fail(if said.is_empty() {
            format!("the relay did not start — see {}", log_path.display())
        } else {
            said.trim_start_matches("error:").trim().to_string()
        }));
    }
    std::fs::write(&pid_path, child.id().to_string())
        .map_err(|e| fail(format!("{}: {e}", pid_path.display())))?;
    Ok(())
}

/// The relay's log, kept by [`stop`] for a look after the fact, goes with the
/// VM (`destroy`).
pub(crate) fn forget(vmdir: &Path, name: &str) {
    stop(vmdir, name);
    let _ = std::fs::remove_file(files(vmdir, name).2);
}

/// Whether `pid` is the relay started with `cfg_path` — a pid file outlives a
/// reboot, and its number may by then be any other process.
fn is_our_relay(pid: i32, cfg_path: &Path) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
    let cfg = cfg_path.as_os_str().as_encoded_bytes();
    args.contains(&SUBCOMMAND.as_bytes()) && args.contains(&cfg)
}

/// Stops the VM's relay, if one runs, and removes its files. Idempotent.
pub(crate) fn stop(vmdir: &Path, name: &str) {
    let (cfg_path, pid_path, _) = files(vmdir, name);
    let pid = std::fs::read_to_string(&pid_path)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok());
    if let Some(pid) = pid.filter(|p| *p > 1 && is_our_relay(*p, &cfg_path)) {
        // SAFETY: plain kill(2) on a pid just checked to be this VM's relay.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        // Its ports must be free when this returns: a `restart` binds them
        // again a moment later.
        let deadline = Instant::now() + Duration::from_secs(2);
        while is_our_relay(pid, &cfg_path) && !is_zombie(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = std::fs::remove_file(&pid_path);
    let _ = std::fs::remove_file(&cfg_path);
}

fn is_zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, r)| r.trim_start().starts_with('Z'))
        })
        .unwrap_or(true)
}

/// The guest's address as the backend reads it for `vm ls`, then the static
/// one the VM was given. `None` while a nat guest has no lease yet.
fn resolve(t: &Target) -> Option<IpAddr> {
    use crate::LeasePick;
    let ip = match crate::LibvirtBackend::ip_from_leases(
        &t.uri,
        &t.name,
        &t.mac,
        t.lease_floor.as_deref(),
    ) {
        LeasePick::Current(ip) => Some(ip),
        LeasePick::OnlyStale | LeasePick::NoLeaseForMac => None,
        LeasePick::TableUnreadable => crate::LibvirtBackend.ip_uri(&t.uri, &t.name),
    }
    .or_else(|| t.static_ip.clone())?;
    ip.parse().ok()
}

/// The address to connect to, read again after [`ADDRESS_TTL`] or after a
/// connection to the cached one failed.
struct Address {
    read: Box<dyn Fn() -> Option<IpAddr> + Send + Sync>,
    cached: Mutex<Option<(IpAddr, Instant)>>,
}

impl Address {
    fn new(read: Box<dyn Fn() -> Option<IpAddr> + Send + Sync>) -> Self {
        Self {
            read,
            cached: Mutex::new(None),
        }
    }

    fn get(&self, fresh: bool) -> Option<IpAddr> {
        let mut c = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((ip, at)) = *c {
            if !fresh && at.elapsed() < ADDRESS_TTL {
                return Some(ip);
            }
        }
        let ip = (self.read)();
        *c = ip.map(|ip| (ip, Instant::now()));
        ip
    }
}

enum Bound {
    Tcp(TcpListener, u16),
    Udp(UdpSocket, u16),
}

/// Binds every forward, or none: the first that fails drops the ones bound
/// before it and names itself.
fn bind_all(fwds: &[Forward]) -> Result<Vec<Bound>, String> {
    let mut bound = Vec::with_capacity(fwds.len());
    for f in fwds {
        let proto = if f.udp { "udp" } else { "tcp" };
        let b = if f.udp {
            UdpSocket::bind(f.listen).map(|s| Bound::Udp(s, f.guest))
        } else {
            TcpListener::bind(f.listen).map(|s| Bound::Tcp(s, f.guest))
        };
        bound.push(b.map_err(|e| format!("{}/{proto}: {e}", f.listen))?);
    }
    Ok(bound)
}

/// Serves every bound port until the process is killed.
fn serve(bound: Vec<Bound>, addr: Arc<Address>) {
    let threads: Vec<_> = bound
        .into_iter()
        .map(|b| {
            let addr = addr.clone();
            std::thread::spawn(move || match b {
                Bound::Tcp(l, guest) => serve_tcp(l, guest, addr),
                Bound::Udp(s, guest) => serve_udp(s, guest, addr),
            })
        })
        .collect();
    for t in threads {
        let _ = t.join();
    }
}

fn connect(addr: &Address, guest: u16) -> std::io::Result<TcpStream> {
    let mut last =
        std::io::Error::new(std::io::ErrorKind::NotFound, "the guest has no address yet");
    // The cached address first; on failure, once more with a fresh one — a
    // nat guest that rebooted may have taken another lease.
    for fresh in [false, true] {
        let Some(ip) = addr.get(fresh) else { continue };
        match TcpStream::connect_timeout(&SocketAddr::new(ip, guest), Duration::from_secs(3)) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn serve_tcp(l: TcpListener, guest: u16, addr: Arc<Address>) {
    for client in l.incoming().flatten() {
        let addr = addr.clone();
        std::thread::spawn(move || {
            let upstream = match connect(&addr, guest) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(guest, error = %e, "tcp: no connection to the guest");
                    return;
                }
            };
            let (Ok(c2), Ok(u2)) = (client.try_clone(), upstream.try_clone()) else {
                return;
            };
            let up = std::thread::spawn(move || pipe(c2, u2));
            pipe(upstream, client);
            let _ = up.join();
        });
    }
}

/// Copies `from` into `to` until `from` ends, then ends `to`'s writing half.
fn pipe(mut from: TcpStream, mut to: TcpStream) {
    let _ = std::io::copy(&mut from, &mut to);
    let _ = to.shutdown(Shutdown::Write);
}

fn serve_udp(s: UdpSocket, guest: u16, addr: Arc<Address>) {
    let s = Arc::new(s);
    // One upstream socket per client, so each client's replies find it.
    let sessions: Arc<Mutex<HashMap<SocketAddr, Arc<UdpSocket>>>> = Arc::default();
    let mut buf = vec![0u8; 65536];
    loop {
        let Ok((n, client)) = s.recv_from(&mut buf) else {
            continue;
        };
        let known = sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&client)
            .cloned();
        let upstream = match known {
            Some(u) => u,
            None => {
                let Some(ip) = addr.get(false) else {
                    tracing::warn!(guest, "udp: the guest has no address yet");
                    continue;
                };
                let local: SocketAddr = if ip.is_ipv4() {
                    (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
                } else {
                    (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
                };
                let Ok(u) = UdpSocket::bind(local) else {
                    continue;
                };
                if u.connect(SocketAddr::new(ip, guest)).is_err() {
                    continue;
                }
                let _ = u.set_read_timeout(Some(UDP_IDLE));
                let u = Arc::new(u);
                sessions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(client, u.clone());
                let (s2, u2, sessions2) = (s.clone(), u.clone(), sessions.clone());
                std::thread::spawn(move || {
                    let mut rbuf = vec![0u8; 65536];
                    // Ends when the guest has been silent for UDP_IDLE.
                    while let Ok(m) = u2.recv(&mut rbuf) {
                        let _ = s2.send_to(&rbuf[..m], client);
                    }
                    sessions2
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&client);
                });
                u
            }
        };
        let _ = upstream.send(&buf[..n]);
    }
}

/// A relay that holds every port of its VM and has not started serving yet.
pub struct Relay {
    bound: Vec<Bound>,
    target: Target,
    ports: Vec<String>,
}

/// The first half of `delonix vm-port-forward --config <file>`: reads the
/// configuration `boot` wrote and binds every port, or none — the reason is
/// what the CLI hands back to `boot` on stdout.
pub fn prepare(config: &Path) -> Result<Relay, String> {
    let raw = std::fs::read(config).map_err(|e| format!("{}: {e}", config.display()))?;
    let (target, ports) = serde_json::from_slice(&raw)
        .ok()
        .and_then(|v: serde_json::Value| parse_config(&v))
        .ok_or_else(|| format!("{}: not a relay configuration", config.display()))?;
    let bound = forwards(&ports).and_then(|f| bind_all(&f))?;
    Ok(Relay {
        bound,
        target,
        ports,
    })
}

impl Relay {
    /// Serves every port until the process is killed.
    pub fn serve(self) {
        tracing::info!(vm = %self.target.name, ports = %self.ports.join(", "), "forwarding");
        let target = self.target;
        serve(
            self.bound,
            Arc::new(Address::new(Box::new(move || resolve(&target)))),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn echo_tcp() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut b = [0u8; 64];
                    while let Ok(n) = c.read(&mut b) {
                        if n == 0 || c.write_all(&b[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        a
    }

    /// One forward to `guest`, bound on a port the kernel picks, and that port.
    ///
    /// Never ask for a free port and bind it afterwards: between the two, another
    /// test takes it, and the bind fails with `Address already in use`.
    fn bound_on_any_port(guest: u16, udp: bool) -> (Vec<Bound>, u16) {
        let listen = "127.0.0.1:0".parse().unwrap();
        let b = bind_all(&[Forward { listen, guest, udp }]).unwrap();
        let port = match &b[0] {
            Bound::Tcp(l, _) => l.local_addr(),
            Bound::Udp(s, _) => s.local_addr(),
        }
        .unwrap()
        .port();
        (b, port)
    }

    fn fixed(ip: &str) -> Arc<Address> {
        let ip: IpAddr = ip.parse().unwrap();
        Arc::new(Address::new(Box::new(move || Some(ip))))
    }

    #[test]
    fn the_canonical_specs_become_listeners_on_the_host_port() {
        let f = forwards(&[
            "127.0.0.1:8080:80/tcp".into(),
            "0.0.0.0:5353:53/udp".into(),
            "::1:9090:90/tcp".into(),
        ])
        .unwrap();
        assert_eq!(f[0].listen, "127.0.0.1:8080".parse().unwrap());
        assert_eq!((f[0].guest, f[0].udp), (80, false));
        assert_eq!(f[1].listen, "0.0.0.0:5353".parse().unwrap());
        assert_eq!((f[1].guest, f[1].udp), (53, true));
        assert_eq!(f[2].listen, "[::1]:9090".parse().unwrap());
        let e = forwards(&["8080:80".into()]).unwrap_err();
        assert!(e.contains("'8080:80'"), "{e}");
    }

    #[test]
    fn the_configuration_round_trips() {
        let t = Target {
            uri: "qemu:///system".into(),
            name: "web".into(),
            mac: "52:54:00:aa:bb:cc".into(),
            lease_floor: None,
            static_ip: Some("192.168.122.50".into()),
        };
        let ports = vec!["127.0.0.1:8080:80/tcp".to_string()];
        assert_eq!(parse_config(&config_json(&t, &ports)), Some((t, ports)));
    }

    #[test]
    fn a_tcp_connection_reaches_the_guest_port() {
        let guest = echo_tcp();
        let (b, host) = bound_on_any_port(guest.port(), false);
        std::thread::spawn(move || serve(b, fixed("127.0.0.1")));
        let mut c = TcpStream::connect(("127.0.0.1", host)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(b"ping").unwrap();
        let mut got = [0u8; 4];
        c.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ping");
    }

    #[test]
    fn a_udp_datagram_reaches_the_guest_port_and_its_reply_comes_back() {
        let guest = UdpSocket::bind("127.0.0.1:0").unwrap();
        let gport = guest.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut b = [0u8; 64];
            while let Ok((n, from)) = guest.recv_from(&mut b) {
                let _ = guest.send_to(&b[..n], from);
            }
        });
        let (b, host) = bound_on_any_port(gport, true);
        std::thread::spawn(move || serve(b, fixed("127.0.0.1")));
        let c = UdpSocket::bind("127.0.0.1:0").unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.send_to(b"dns?", ("127.0.0.1", host)).unwrap();
        let mut got = [0u8; 4];
        let (n, from) = c.recv_from(&mut got).unwrap();
        assert_eq!((&got[..n], from.port()), (&b"dns?"[..], host));
    }

    #[test]
    fn a_taken_port_binds_none_and_is_named() {
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let tport = taken.local_addr().unwrap().port();
        // The same number on another loopback address: no other test binds there.
        let e = bind_all(
            &forwards(&[
                format!("127.0.0.2:{tport}:80/tcp"),
                format!("127.0.0.1:{tport}:81/tcp"),
            ])
            .unwrap(),
        )
        .err()
        .unwrap();
        assert!(e.starts_with(&format!("127.0.0.1:{tport}/tcp:")), "{e}");
        // The port bound before the failure was let go.
        TcpListener::bind(("127.0.0.2", tport)).expect("the first port is free again");
    }

    #[test]
    fn a_connection_after_the_address_moved_reads_it_again() {
        let guest = echo_tcp();
        // First read: an address nothing listens on (the old lease); the
        // second read gives the current one.
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let r2 = reads.clone();
        let addr = Arc::new(Address::new(Box::new(move || {
            let n = r2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(
                if n == 0 { "127.0.0.2" } else { "127.0.0.1" }
                    .parse()
                    .unwrap(),
            )
        })));
        let (b, host) = bound_on_any_port(guest.port(), false);
        std::thread::spawn(move || serve(b, addr));
        let mut c = TcpStream::connect(("127.0.0.1", host)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(b"pong").unwrap();
        let mut got = [0u8; 4];
        c.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"pong");
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A process that registered no launcher (the node API's binary, a test)
    /// refuses the ports by name and leaves no configuration behind.
    #[test]
    fn without_a_registered_launcher_the_relay_is_refused_by_name() {
        let dir = std::env::temp_dir().join(format!("dlx-pf-nl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let t = Target {
            uri: "qemu:///system".into(),
            name: "web".into(),
            mac: "52:54:00:aa:bb:cc".into(),
            lease_floor: None,
            static_ip: None,
        };
        let e = spawn(&dir, &t, &["127.0.0.1:8080:80/tcp".into()])
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("cannot start the relay") && e.contains("127.0.0.1:8080:80/tcp"),
            "{e}"
        );
        assert!(!files(&dir, "web").0.exists());
        // Nothing to forward: nothing asked of the launcher.
        spawn(&dir, &t, &[]).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pid_file_naming_another_process_kills_nothing() {
        let dir = std::env::temp_dir().join(format!("dlx-pf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cfg, pid, _) = files(&dir, "web");
        // This test's own pid: alive, and not a relay.
        std::fs::write(&pid, std::process::id().to_string()).unwrap();
        std::fs::write(&cfg, b"{}").unwrap();
        assert!(!is_our_relay(std::process::id() as i32, &cfg));
        stop(&dir, "web");
        assert!(!pid.exists() && !cfg.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
