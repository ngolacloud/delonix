//! The run contract an appliance image carries in its own manifest
//! (ADR-0145 D2): what the product is, what it serves, when it is ready, how
//! its login is set and where its management address comes from.
//!
//! One spelling travels end to end. The recipe declares it in `contract:` of
//! its `vm.yaml`, the image record keeps it, `vm image push` writes it as
//! `io.delonix.appliance.<key>` annotations, `vm image pull` reads it back,
//! and `vm image describe` shows it. The engine holds no table of products:
//! everything it knows about one is in here.
//!
//! The recipe is fail-closed: a key whose value does not parse is refused by
//! name. A pulled manifest is not: a malformed key is dropped and the rest is
//! kept, as for `io.delonix.vmimage.*`, because a bad `title` must not make an
//! otherwise good image unusable. Only `product` decides whether an image is
//! an appliance at all, so without a valid `product` nothing is kept.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Prefix of every key on the manifest.
pub(crate) const PREFIX: &str = "io.delonix.appliance.";

/// The contract. Every value is kept in its annotation form, already checked,
/// so the record, the manifest and `describe` say the same text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Contract {
    /// `glpi`: the short name `delonix appliance --image` takes.
    pub(crate) product: String,
    /// The product's own version, `11.0.9`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) version: Option<String>,
    /// One line for `appliance ls`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    /// `web=443/tcp,api=55000/tcp`. The first is the one shown as the URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ports: Option<String>,
    /// `https:web:/`, `http:web:/login` or `tcp:api`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ready: Option<String>,
    /// `900s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ready_timeout: Option<String>,
    /// `user=admin;password=file:/etc/delonix/admin-password` (ADR-0146).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) login: Option<String>,
    /// `dhcp` or `static:192.168.1.1/24`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) management: Option<String>,
    /// `40G`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) min_disk: Option<String>,
}

/// The annotation keys, in the order `describe` shows them.
pub(crate) const KEYS: &[&str] = &[
    "product",
    "version",
    "title",
    "ports",
    "ready",
    "ready-timeout",
    "login",
    "management",
    "min-disk",
];

impl Contract {
    fn get(&self, key: &str) -> Option<&str> {
        match key {
            "product" => Some(self.product.as_str()),
            "version" => self.version.as_deref(),
            "title" => self.title.as_deref(),
            "ports" => self.ports.as_deref(),
            "ready" => self.ready.as_deref(),
            "ready-timeout" => self.ready_timeout.as_deref(),
            "login" => self.login.as_deref(),
            "management" => self.management.as_deref(),
            "min-disk" => self.min_disk.as_deref(),
            _ => None,
        }
    }

    fn slot(&mut self, key: &str) -> Option<&mut Option<String>> {
        match key {
            "version" => Some(&mut self.version),
            "title" => Some(&mut self.title),
            "ports" => Some(&mut self.ports),
            "ready" => Some(&mut self.ready),
            "ready-timeout" => Some(&mut self.ready_timeout),
            "login" => Some(&mut self.login),
            "management" => Some(&mut self.management),
            "min-disk" => Some(&mut self.min_disk),
            _ => None,
        }
    }

    /// `(key, value)` for every key this contract states, in [`KEYS`] order.
    pub(crate) fn entries(&self) -> Vec<(&'static str, &str)> {
        KEYS.iter()
            .filter_map(|k| self.get(k).map(|v| (*k, v)))
            .collect()
    }

    /// Every key, checked. The first bad one is named, with its value.
    pub(crate) fn validate(&self) -> std::result::Result<(), String> {
        for (k, v) in self.entries() {
            check(k, v, self.ports.as_deref()).map_err(|why| format!("{k} '{v}': {why}"))?;
        }
        Ok(())
    }

    /// The manifest annotations, `io.delonix.appliance.<key>`.
    pub(crate) fn to_annotations(&self, into: &mut BTreeMap<String, String>) {
        for (k, v) in self.entries() {
            into.insert(format!("{PREFIX}{k}"), v.to_string());
        }
    }

    /// The contract a pulled manifest states. `None` without a valid
    /// `product`: an image with no `io.delonix.appliance.*` key is not an
    /// appliance. Any other key that does not parse is dropped, and so is a
    /// `ready` naming a port the kept `ports` do not have.
    pub(crate) fn from_annotations(a: &BTreeMap<String, String>) -> Option<Self> {
        let get = |k: &str| a.get(&format!("{PREFIX}{k}")).map(String::as_str);
        let product = get("product").filter(|p| check("product", p, None).is_ok())?;
        let mut c = Contract {
            product: product.to_string(),
            ..Default::default()
        };
        // `ports` first: `ready` is checked against what was kept of it.
        for k in KEYS.iter().skip(1) {
            if let Some(v) = get(k) {
                if check(k, v, c.ports.as_deref()).is_ok() {
                    *c.slot(k).expect("every key but product has a slot") = Some(v.to_string());
                }
            }
        }
        Some(c)
    }
}

/// Checks one key. `ports` is the contract's own list, which `ready` must
/// name a port of.
fn check(key: &str, v: &str, ports: Option<&str>) -> std::result::Result<(), String> {
    match key {
        "product" => name(v, 63),
        "version" => {
            if v.is_empty()
                || v.len() > 64
                || !v
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
            {
                return Err("letters, digits and . _ + - only, at most 64".into());
            }
            Ok(())
        }
        "title" => {
            if v.trim().is_empty() || v.chars().count() > 120 || v.chars().any(char::is_control) {
                return Err("one line of text, at most 120 characters".into());
            }
            Ok(())
        }
        "ports" => parse_ports(v).map(|_| ()),
        "ready" => check_ready(v, ports),
        "ready-timeout" => match v.strip_suffix('s').and_then(|n| n.parse::<u32>().ok()) {
            Some(n) if (1..=86_400).contains(&n) && !v.starts_with('+') => Ok(()),
            _ => Err("seconds, written <N>s, from 1s to 86400s".into()),
        },
        "login" => check_login(v),
        "management" => check_management(v),
        "min-disk" => match delonix_volume::parse_size_bytes(v) {
            Some(_) if v.ends_with(['K', 'M', 'G', 'T']) => Ok(()),
            _ => Err("a size such as 40G (K, M, G or T)".into()),
        },
        _ => Err("not a key of the appliance contract".into()),
    }
}

/// `[a-z0-9]` words joined by single `-`.
fn name(v: &str, max: usize) -> std::result::Result<(), String> {
    let ok = !v.is_empty()
        && v.len() <= max
        && v.split('-').all(|w| {
            !w.is_empty()
                && w.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        });
    if ok {
        Ok(())
    } else {
        Err(format!(
            "lower-case letters and digits, words joined by '-', at most {max}"
        ))
    }
}

/// `name=port/proto`, comma-separated: name, port and protocol of each.
pub(crate) fn parse_ports(v: &str) -> std::result::Result<Vec<(String, u16, String)>, String> {
    let mut out: Vec<(String, u16, String)> = Vec::new();
    for item in v.split(',') {
        let shape = || format!("'{item}' is not name=port/tcp or name=port/udp");
        let (n, rest) = item.split_once('=').ok_or_else(shape)?;
        let (port, proto) = rest.split_once('/').ok_or_else(shape)?;
        name(n, 32).map_err(|why| format!("port name '{n}': {why}"))?;
        let port: u16 = port
            .parse()
            .ok()
            .filter(|p| *p > 0 && !port.starts_with(['+', '0']))
            .ok_or_else(shape)?;
        if proto != "tcp" && proto != "udp" {
            return Err(shape());
        }
        if out.iter().any(|(m, _, _)| m == n) {
            return Err(format!("port name '{n}' appears twice"));
        }
        out.push((n.to_string(), port, proto.to_string()));
    }
    Ok(out)
}

fn check_ready(v: &str, ports: Option<&str>) -> std::result::Result<(), String> {
    let shape = "http:<port>:/<path>, https:<port>:/<path> or tcp:<port>";
    let (scheme, rest) = v.split_once(':').ok_or(shape)?;
    let port = match scheme {
        "http" | "https" => {
            let (port, path) = rest.split_once(':').ok_or(shape)?;
            if !path.starts_with('/') || path.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(shape.into());
            }
            port
        }
        "tcp" => rest,
        _ => return Err(shape.into()),
    };
    let declared = ports.map(parse_ports).transpose()?.unwrap_or_default();
    match declared.iter().find(|(n, _, _)| n == port) {
        Some((_, _, proto)) if proto == "tcp" => Ok(()),
        Some(_) => Err(format!("port '{port}' is udp, and a ready check needs tcp")),
        None => Err(format!(
            "'{port}' is not one of the ports this contract declares"
        )),
    }
}

/// `user=<name>;password=<source>` (ADR-0146): `file:/…`, `generated:/…` or
/// `build-default:<value>`.
fn check_login(v: &str) -> std::result::Result<(), String> {
    let shape = "user=<name>;password=file:/<path>, generated:/<path> or build-default:<value>";
    let (user, password) = v.split_once(';').ok_or(shape)?;
    let user = user.strip_prefix("user=").ok_or(shape)?;
    let password = password.strip_prefix("password=").ok_or(shape)?;
    if user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.@-".contains(c))
    {
        return Err(shape.into());
    }
    let (kind, value) = password.split_once(':').ok_or(shape)?;
    let ok = match kind {
        "file" | "generated" => {
            value.starts_with('/') && !value.chars().any(|c| c.is_whitespace() || c == ';')
        }
        "build-default" => !value.is_empty() && !value.chars().any(|c| c.is_control() || c == ';'),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(shape.into())
    }
}

fn check_management(v: &str) -> std::result::Result<(), String> {
    let shape = "dhcp, or static:<address>/<prefix>";
    if v == "dhcp" {
        return Ok(());
    }
    let cidr = v.strip_prefix("static:").ok_or(shape)?;
    let (addr, prefix) = cidr.split_once('/').ok_or(shape)?;
    let addr: std::net::IpAddr = addr.parse().map_err(|_| shape)?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    match prefix.parse::<u8>() {
        Ok(p) if p <= max && !prefix.starts_with('+') => Ok(()),
        _ => Err(shape.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The contract the wazuh row of ADR-0145's C0 measured, written the way
    /// a recipe would.
    fn wazuh() -> Contract {
        Contract {
            product: "wazuh".into(),
            version: Some("4.14.11".into()),
            title: Some("Wazuh — SIEM and XDR".into()),
            ports: Some("web=443/tcp,api=55000/tcp,enrol=1515/tcp".into()),
            ready: Some("https:web:/".into()),
            ready_timeout: Some("900s".into()),
            login: Some("user=admin;password=generated:/root/wazuh-passwords.txt".into()),
            management: Some("dhcp".into()),
            min_disk: Some("40G".into()),
        }
    }

    #[test]
    fn a_whole_contract_round_trips_through_the_annotations() {
        let c = wazuh();
        c.validate().unwrap();
        let mut a = BTreeMap::new();
        c.to_annotations(&mut a);
        assert_eq!(a.len(), KEYS.len());
        assert_eq!(a["io.delonix.appliance.ready-timeout"], "900s");
        assert_eq!(a["io.delonix.appliance.min-disk"], "40G");
        assert_eq!(Contract::from_annotations(&a), Some(c));
    }

    #[test]
    fn no_product_means_not_an_appliance() {
        let mut a = BTreeMap::new();
        assert_eq!(Contract::from_annotations(&a), None);
        // Every other key, and still no product: still not an appliance.
        let mut c = wazuh();
        c.to_annotations(&mut a);
        a.remove("io.delonix.appliance.product");
        assert_eq!(Contract::from_annotations(&a), None);
        // A product that does not parse decides nothing either.
        a.insert("io.delonix.appliance.product".into(), "Wazuh".into());
        assert_eq!(Contract::from_annotations(&a), None);
        c.product = "Wazuh".into();
        assert!(c.validate().unwrap_err().starts_with("product 'Wazuh'"));
    }

    #[test]
    fn a_pulled_key_that_does_not_parse_is_dropped_and_the_rest_kept() {
        let mut a = BTreeMap::new();
        wazuh().to_annotations(&mut a);
        a.insert("io.delonix.appliance.ready-timeout".into(), "15m".into());
        a.insert(
            "io.delonix.appliance.management".into(),
            "static:192.168.1.1".into(),
        );
        let c = Contract::from_annotations(&a).unwrap();
        assert_eq!(c.ready_timeout, None);
        assert_eq!(c.management, None);
        assert_eq!(c.ready.as_deref(), Some("https:web:/"));
        assert_eq!(c.version.as_deref(), Some("4.14.11"));
    }

    #[test]
    fn ready_must_name_a_declared_tcp_port() {
        let mut c = wazuh();
        c.ready = Some("http:ui:/".into());
        assert!(c
            .validate()
            .unwrap_err()
            .contains("'ui' is not one of the ports"));
        c.ready = Some("tcp:api".into());
        c.validate().unwrap();
        c.ports = Some("web=443/tcp,syslog=514/udp".into());
        c.ready = Some("tcp:syslog".into());
        assert!(c.validate().unwrap_err().contains("udp"));
        // Pulled, a `ready` whose port was dropped goes too.
        let mut a = BTreeMap::new();
        let mut w = wazuh();
        w.ready = Some("tcp:api".into());
        w.to_annotations(&mut a);
        a.insert("io.delonix.appliance.ports".into(), "web=443/tcp".into());
        let back = Contract::from_annotations(&a).unwrap();
        assert_eq!(back.ports.as_deref(), Some("web=443/tcp"));
        assert_eq!(back.ready, None);
    }

    #[test]
    fn each_key_refuses_what_it_does_not_mean() {
        let bad: &[(&str, &str)] = &[
            ("product", "glpi_11"),
            ("product", "-glpi"),
            ("version", "11 0"),
            ("title", "two\nlines"),
            ("ports", "web=443"),
            ("ports", "web=0/tcp"),
            ("ports", "web=70000/tcp"),
            ("ports", "web=443/sctp"),
            ("ports", "web=443/tcp,web=80/tcp"),
            ("ready", "ftp:web:/"),
            ("ready", "https:web:login"),
            ("ready-timeout", "900"),
            ("ready-timeout", "0s"),
            ("login", "admin:secret"),
            ("login", "user=admin;password=env:X"),
            ("login", "user=admin;password=file:relative"),
            ("management", "static"),
            ("management", "static:192.168.1.1/33"),
            ("min-disk", "lots"),
            ("min-disk", "40"),
        ];
        for (k, v) in bad {
            assert!(
                check(k, v, Some("web=443/tcp")).is_err(),
                "{k}={v:?} should be refused"
            );
        }
        let good: &[(&str, &str)] = &[
            ("ready", "http:web:/login"),
            ("login", "user=root@pam;password=build-default:unknown"),
            ("management", "static:192.168.1.1/24"),
            ("management", "static:fd00::1/64"),
            ("min-disk", "1T"),
        ];
        for (k, v) in good {
            assert!(check(k, v, Some("web=443/tcp")).is_ok(), "{k}={v:?}");
        }
    }
}
