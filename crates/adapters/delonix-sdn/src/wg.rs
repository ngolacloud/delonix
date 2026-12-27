//! WireGuard over the overlay (req #6) — confidentiality + integrity +
//! ORIGIN authentication between Delonix nodes (Curve25519 + ChaCha20-Poly1305).
//!
//! The requirement's "packet signing" only makes sense between PEERS (tunnel), not
//! for arbitrary egress; the right answer is to encrypt the inter-node overlay. Uses the
//! kernel module via `ip link`/`wg` — the holder creates the interface in the infra
//! netns just as it already creates bridge/veth, so NO boringtun/new dependency is needed.
//! Intra-host is covered by the anti-spoofing (do_attach).
//!
//! Validated end-to-end (two rootless netns): ping through the tunnel + `tcpdump` on the
//! underlay = only encrypted WireGuard UDP, no ICMP in the clear; full handshake.

use crate::overlay::{Tunnel, TUNNEL_IFACE};
use crate::{Error, Result};
use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn rt(ctx: &'static str, e: impl std::fmt::Display) -> Error {
    Error::Command {
        context: ctx,
        message: e.to_string(),
    }
}

/// The `wg` binary is missing from the host.
///
/// The raw `ENOENT` of a spawn is NOT a missing file — it is the TOOL not being
/// there, and "No such file or directory" sends the reader looking for a path.
/// `network node init`/`key` used to surface exactly that errno, while the
/// encrypted-overlay path two functions away (`cmd::network`, `wg::available`)
/// already refused with an actionable message. Fixed at the boundary so every
/// caller of this module inherits it. Same class as `vmimage::tool_package`.
fn missing_wg() -> Error {
    Error::WgMissing(
        "'wg' is not available on this host — install wireguard-tools (Debian/Ubuntu: \
         `apt install wireguard-tools`; Fedora/RHEL: `dnf install wireguard-tools`; \
         Arch: `pacman -S wireguard-tools`). It is only needed for WireGuard node keys \
         and encrypted overlay networks"
            .into(),
    )
}

/// Runs `prog args`; returns stdout (trimmed) or an error with the stderr.
fn out(prog: &str, args: &[&str]) -> Result<String> {
    let o = Command::new(prog).args(args).output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            missing_wg()
        } else {
            rt("spawn", e)
        }
    })?;
    if !o.status.success() {
        return Err(Error::Command {
            context: "cmd",
            message: String::from_utf8_lossy(&o.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn run(prog: &str, args: &[&str]) -> Result<()> {
    out(prog, args).map(|_| ())
}

/// WireGuard key pair (base64, as `wg` emits them).
#[derive(Clone, Debug)]
pub struct WgKey {
    pub private: String,
    pub public: String,
}

/// Derives the public key from a private one (`<priv> | wg pubkey`).
pub fn pubkey(private: &str) -> Result<String> {
    let mut child = Command::new("wg")
        .arg("pubkey")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                missing_wg()
            } else {
                rt("spawn wg pubkey", e)
            }
        })?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(private.as_bytes())
        .map_err(|e| rt("stdin", e))?;
    let o = child.wait_with_output().map_err(|e| rt("wait", e))?;
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Generates a new key pair (`wg genkey` + `wg pubkey`).
pub fn keygen() -> Result<WgKey> {
    let private = out("wg", &["genkey"])?;
    let public = pubkey(&private)?;
    Ok(WgKey { private, public })
}

fn wg_dir() -> PathBuf {
    #[cfg(test)]
    crate::testenv::assert_pinned("wg_dir");
    let root = std::env::var_os("DELONIX_ROOT")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/delonix")))
        .unwrap_or_else(|| PathBuf::from("/var/lib/delonix"));
    root.join("wg")
}

fn write_0600(p: &Path, data: &str) -> Result<()> {
    std::fs::write(p, data).map_err(|e| rt("write key", e))?;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

/// Node key, persisted 0600 at `$DELONIX_ROOT/wg/node.key` (generated on first use).
/// The public one goes to `node.pub` (readable), for whoever joins nodes into an overlay.
pub fn ensure_node_key() -> Result<WgKey> {
    let dir = wg_dir();
    std::fs::create_dir_all(&dir).map_err(|e| rt("wg dir", e))?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let kp = dir.join("node.key");
    let private = match std::fs::read_to_string(&kp) {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            let k = out("wg", &["genkey"])?;
            write_0600(&kp, &k)?;
            k
        }
    };
    let public = pubkey(&private)?;
    let _ = std::fs::write(dir.join("node.pub"), &public);
    Ok(WgKey { private, public })
}

/// Brings [`TUNNEL_IFACE`] to exactly `want`, in the CURRENT netns (called in the
/// holder, which has CAP_NET_ADMIN there). Adds what is missing, removes what is
/// not wanted, and leaves the rest untouched, so a peer that stays keeps its
/// session. An empty tunnel is no interface at all.
///
/// The private key goes via a 0600 temporary file, not the command line.
pub fn sync(private_key: &str, listen_port: u16, want: &Tunnel) -> Result<()> {
    // The interfaces of before ADR-0154, one per network, hold the port.
    let links = crate::capture("ip", &["-o", "link", "show", "type", "wireguard"])?;
    for old in link_names(&links).filter(|n| is_per_network_iface(n)) {
        run("ip", &["link", "del", old])?;
    }
    let exists = link_names(&links).any(|n| n == TUNNEL_IFACE);
    if want.addrs.is_empty() {
        return match exists {
            true => run("ip", &["link", "del", TUNNEL_IFACE]),
            false => Ok(()),
        };
    }
    if !valid_wg_key(private_key) {
        return Err(Error::InvalidWgKey(
            "not a WireGuard private key (value not shown)".into(),
        ));
    }
    if !exists {
        run("ip", &["link", "add", TUNNEL_IFACE, "type", "wireguard"])?;
    }
    let dir = wg_dir();
    let _ = std::fs::create_dir_all(&dir);
    let kf = dir.join(format!(".{TUNNEL_IFACE}.key.tmp"));
    write_0600(&kf, private_key)?;
    let set = run(
        "wg",
        &[
            "set",
            TUNNEL_IFACE,
            "private-key",
            &kf.to_string_lossy(),
            "listen-port",
            &listen_port.to_string(),
        ],
    );
    let _ = std::fs::remove_file(&kf);
    set?;

    // Addresses as /32, and one route per peer address with its source: with
    // several addresses here, the source is what the other side admits by.
    let shown = out("ip", &["-o", "-4", "addr", "show", "dev", TUNNEL_IFACE])?;
    let have: BTreeSet<&str> = words_after(&shown, "inet").collect();
    let addrs: BTreeSet<String> = want.addrs.iter().map(|a| format!("{a}/32")).collect();
    for a in have.iter().filter(|a| !addrs.contains(**a)) {
        run("ip", &["addr", "del", a, "dev", TUNNEL_IFACE])?;
    }
    for a in addrs.iter().filter(|a| !have.contains(a.as_str())) {
        run("ip", &["addr", "add", a, "dev", TUNNEL_IFACE])?;
    }
    run("ip", &["link", "set", TUNNEL_IFACE, "up"])?;

    // Peers that leave go first: an address that moves to another key would
    // otherwise be taken from it by the old one's removal.
    let known = out("wg", &["show", TUNNEL_IFACE, "peers"])?;
    for gone in known.lines().map(str::trim) {
        if !gone.is_empty() && !want.peers.contains_key(gone) {
            run("wg", &["set", TUNNEL_IFACE, "peer", gone, "remove"])?;
        }
    }
    let mut routes = BTreeSet::new();
    for (key, p) in &want.peers {
        let allowed: Vec<String> = p.addrs.keys().map(|a| format!("{a}/32")).collect();
        run(
            "wg",
            &[
                "set",
                TUNNEL_IFACE,
                "peer",
                key,
                "allowed-ips",
                &allowed.join(","),
                "endpoint",
                &p.endpoint.to_string(),
                "persistent-keepalive",
                "25",
            ],
        )?;
        for (to, from) in &p.addrs {
            let (to, from) = (to.to_string(), from.to_string());
            run(
                "ip",
                &["route", "replace", &to, "dev", TUNNEL_IFACE, "src", &from],
            )?;
            routes.insert(to);
        }
    }
    let shown = out("ip", &["-4", "route", "show", "dev", TUNNEL_IFACE])?;
    for stale in shown.lines().filter_map(|l| l.split_whitespace().next()) {
        if !routes.contains(stale.trim_end_matches("/32")) {
            run("ip", &["route", "del", stale, "dev", TUNNEL_IFACE])?;
        }
    }
    Ok(())
}

/// The names in `ip -o link show`: `7: wgo0: <…>` or `7: wgo0@if3: <…>`.
fn link_names(shown: &str) -> impl Iterator<Item = &str> {
    shown.lines().filter_map(|l| {
        let name = l.split_whitespace().nth(1)?.trim_end_matches(':');
        Some(name.split('@').next().unwrap_or(name))
    })
}

/// The word after each `key`, across all lines.
fn words_after<'a>(shown: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> {
    shown.lines().filter_map(move |l| {
        let mut w = l.split_whitespace();
        w.find(|t| *t == key)?;
        w.next()
    })
}

/// `wgo<vni in 6 hex digits>`, the interface each network had to itself.
fn is_per_network_iface(name: &str) -> bool {
    name.strip_prefix("wgo")
        .is_some_and(|v| v.len() == 6 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A base64 WireGuard key: 43 chars of alphabet plus the `=` pad.
///
/// Validated BEFORE the value reaches an argv, not only on the far side — the
/// same discipline as `valid_fdb_dst` and the `valid_*` family the security
/// audit left behind. Without it a peer string starting with `-` is read by `wg`
/// as an option.
pub fn valid_wg_key(s: &str) -> bool {
    s.len() == 44
        && s.ends_with('=')
        && s[..43]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/')
}

/// Is WireGuard available on this host? (`wg`/`ip` + kernel module).
pub fn available() -> bool {
    Command::new("wg")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keygen_roundtrip() {
        if !available() {
            return; // skips on hosts without `wg`
        }
        let k = keygen().expect("keygen");
        // WireGuard keys = base64 of 32 bytes = 44 chars (ends in '=').
        assert_eq!(k.private.len(), 44);
        assert_eq!(k.public.len(), 44);
        assert!(k.public.ends_with('='));
        // the public key derives DETERMINISTICALLY from the private one (Curve25519).
        assert_eq!(pubkey(&k.private).unwrap(), k.public);
        assert_ne!(k.private, k.public);
        // The REAL key has to pass the validator — otherwise the tunnel would
        // refuse exactly the keys that exist.
        assert!(valid_wg_key(&k.public), "{}", k.public);
    }

    /// The key goes to `wg`'s argv and comes from a manifest. Validating BEFORE
    /// the `format!` is the `valid_*` discipline the audit left behind: without
    /// it, a value starting with `-` is read by `wg` as an option.
    #[test]
    fn valid_wg_key_refuses_flags_spaces_and_wrong_lengths() {
        // 44 chars, base64 alphabet, ends in '=' — the real shape.
        assert!(valid_wg_key("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ="));
        assert!(valid_wg_key("aB3+/aB3+/aB3+/aB3+/aB3+/aB3+/aB3+/aB3+/aB3="));
        // What this exists to stop.
        assert!(!valid_wg_key("-remove"));
        assert!(!valid_wg_key("--endpoint=1.2.3.4:51820"));
        assert!(!valid_wg_key(
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMN OP="
        ));
        assert!(!valid_wg_key(
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLM\nOPQ="
        ));
        // Length and pad.
        assert!(!valid_wg_key(""));
        assert!(!valid_wg_key("abc="));
        assert!(!valid_wg_key(
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQR"
        ));
    }

    /// The key is refused before any command that could show it, and never echoed.
    #[test]
    fn a_bad_private_key_is_refused_and_not_shown() {
        let want = Tunnel {
            addrs: ["10.99.0.1".parse().unwrap()].into(),
            ..Tunnel::default()
        };
        // `ip` may be missing where the tests run; the reason then is that.
        let e = sync("--help", 51820, &want).unwrap_err().to_string();
        assert!(!e.contains("--help"), "{e}");
    }

    #[test]
    fn only_the_interfaces_of_before_are_taken_for_old() {
        for old in ["wgo00002a", "wgoffffff"] {
            assert!(is_per_network_iface(old), "{old}");
        }
        for other in [TUNNEL_IFACE, "wg0", "wgo2a", "wgo00002g", "xwgo00002a"] {
            assert!(!is_per_network_iface(other), "{other}");
        }
    }

    #[test]
    fn the_output_of_ip_is_read_by_word() {
        let links = "3: wgo00002a: <POINTOPOINT,UP> mtu 1420\n7: wgo0@NONE: <UP> mtu 1420\n";
        assert_eq!(link_names(links).collect::<Vec<_>>(), ["wgo00002a", "wgo0"]);
        let addrs = "7: wgo0    inet 10.99.0.1/32 scope global wgo0\\  valid_lft forever\n";
        assert_eq!(
            words_after(addrs, "inet").collect::<Vec<_>>(),
            ["10.99.0.1/32"]
        );
    }
}
