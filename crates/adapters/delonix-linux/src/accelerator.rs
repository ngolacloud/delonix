//! Is the accelerator a workload holds doing anything?
//!
//! A GPU job can keep a card at 100 % and use almost no CPU, because the work
//! runs on the device. The usage ledger judged idleness by CPU alone, so such a
//! job read as idle and the reclaim pass could stop it in the middle of its
//! work. This module is the missing signal.
//!
//! **«Unmeasured» is an answer, and it is never «quiet».** Only NVIDIA cards
//! have a reading here (`nvidia-smi`). Any other accelerator (an AMD or Intel
//! GPU, an NPU under `/dev/accel`) answers `None`, and a workload whose
//! accelerator cannot be read is never called idle: keeping a workload that
//! could have slept costs memory, stopping one that was working costs the work.
//!
//! The reading is per CARD, not per process: a card shared by two containers
//! keeps both awake while either one uses it. It is also the driver's average
//! over its last sampling period (a second at most), so a burst between two
//! samples is not seen; an hour of quiet samples is what makes it evidence.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long `nvidia-smi` may take. A card that fell off the bus makes it hang,
/// and a metering pass must not hang with it.
const NVIDIA_SMI_DEADLINE: Duration = Duration::from_secs(5);

/// One reading of this node's accelerators, taken once per metering pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reading {
    /// Device minor (`N` of `/dev/nvidiaN`) → utilisation in percent. A card
    /// whose utilisation the driver does not report (MIG mode) is absent.
    nvidia: BTreeMap<u32, u32>,
}

/// The host path of a `host[:container]` device specification.
fn host_path(spec: &str) -> &str {
    spec.split(':').next().unwrap_or("")
}

fn is_accelerator(host: &str) -> bool {
    host.starts_with("/dev/nvidia")
        || host.starts_with("/dev/dri/")
        || host.starts_with("/dev/accel/")
        // The bare directories arrive as a bind mount (`-v /dev/dri:/dev/dri`).
        || matches!(host, "/dev/kfd" | "/dev/dri" | "/dev/accel")
}

/// The accelerator nodes a container was given, by `--device`/`--gpus`/CDI (the
/// record keeps those resolved to nodes) or by a bind mount of the node itself.
///
/// A mount of the whole `/dev` is not one of them: it says nothing about which
/// device the workload uses, and it would keep every such container awake on a
/// node with no accelerator at all.
pub fn held_by(container: &delonix_compute::Container) -> Vec<String> {
    let mounts = container.mounts.iter().map(|m| m.source.as_str());
    container
        .devices
        .iter()
        .map(|d| host_path(d))
        .chain(mounts)
        .filter(|p| is_accelerator(p.trim_end_matches('/')))
        .map(str::to_string)
        .collect()
}

/// The minor of a `/dev/nvidiaN` card node; `None` for `/dev/nvidiactl`,
/// `/dev/nvidia-uvm` and the other nodes that belong to no single card.
fn nvidia_minor(host: &str) -> Option<u32> {
    host.strip_prefix("/dev/nvidia")?.parse().ok()
}

/// Is this DRM node an NVIDIA card's? NVIDIA's own CDI spec lists the card's
/// `/dev/dri` nodes beside `/dev/nvidiaN`, and `nvidia-smi` already answers for
/// them.
fn dri_node_is_nvidia(host: &str, sys_drm: &Path) -> bool {
    host.strip_prefix("/dev/dri/")
        .and_then(|node| std::fs::read_to_string(sys_drm.join(node).join("device/vendor")).ok())
        .is_some_and(|vendor| vendor.trim().eq_ignore_ascii_case("0x10de"))
}

impl Reading {
    /// Reads the node's accelerators, or nothing at all when no container in
    /// `held` has an NVIDIA node: a node with no GPU work runs no subprocess.
    pub fn take<'a>(held: impl IntoIterator<Item = &'a [String]>) -> Self {
        let wanted = held
            .into_iter()
            .flatten()
            .any(|d| nvidia_minor(host_path(d)).is_some());
        if !wanted {
            return Self::default();
        }
        let Some(csv) = nvidia_smi_utilisation() else {
            return Self::default();
        };
        Self {
            nvidia: by_minor(&csv, Path::new("/proc/driver/nvidia/gpus")),
        }
    }

    /// Is an accelerator among `devices` working? `Some(true)` when one is,
    /// `Some(false)` when every one was read and is at zero, `None` when there
    /// is none or at least one could not be read.
    pub fn busy(&self, devices: &[String]) -> Option<bool> {
        self.busy_in(devices, Path::new("/sys/class/drm"))
    }

    fn busy_in(&self, devices: &[String], sys_drm: &Path) -> Option<bool> {
        let (mut cards, mut unread) = (0usize, false);
        for host in devices.iter().map(|d| host_path(d)) {
            if let Some(minor) = nvidia_minor(host) {
                cards += 1;
                match self.nvidia.get(&minor) {
                    Some(0) => {}
                    Some(_) => return Some(true),
                    None => unread = true,
                }
            } else if is_accelerator(host)
                && !host.starts_with("/dev/nvidia")
                && !dri_node_is_nvidia(host, sys_drm)
            {
                unread = true;
            }
        }
        (cards > 0 && !unread).then_some(false)
    }
}

/// `pci.bus_id, utilization.gpu` per card, or `None` when the tool is missing,
/// fails, or does not answer in time.
fn nvidia_smi_utilisation() -> Option<String> {
    let mut child = Command::new("nvidia-smi")
        .args([
            "--query-gpu=pci.bus_id,utilization.gpu",
            "--format=csv,noheader,nounits",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => break,
            Ok(None) if started.elapsed() < NVIDIA_SMI_DEADLINE => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(Some(_)) => return None,
            // Out of time, or the wait itself failed. Killed and NOT waited for:
            // a process stuck in the driver does not die until the driver lets
            // it, and waiting here would be the hang this deadline exists for.
            _ => {
                let _ = child.kill();
                return None;
            }
        }
    }
    // A few dozen bytes per card: it fits the pipe, so reading after the exit
    // cannot have blocked the writer.
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    Some(out)
}

/// `nvidia-smi` names cards by PCI address and `/dev` by minor, and the two
/// orders need not agree. The driver's own `/proc` listing joins them.
fn by_minor(csv: &str, proc_gpus: &Path) -> BTreeMap<u32, u32> {
    csv.lines()
        .filter_map(|line| {
            let (bus, pct) = line.split_once(',')?;
            let pct = pct.trim().parse().ok()?;
            let info = proc_gpus.join(proc_bus_id(bus.trim())?).join("information");
            let minor = std::fs::read_to_string(info)
                .ok()?
                .lines()
                .find_map(|l| l.strip_prefix("Device Minor:")?.trim().parse().ok())?;
            Some((minor, pct))
        })
        .collect()
}

/// `00000000:01:00.0` (nvidia-smi) → `0000:01:00.0` (`/proc`, sysfs).
fn proc_bus_id(bus: &str) -> Option<String> {
    let (domain, rest) = bus.split_once(':')?;
    let short = domain.get(domain.len().checked_sub(4)?..)?;
    Some(format!("{short}:{rest}").to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devs(d: &[&str]) -> Vec<String> {
        d.iter().map(|s| s.to_string()).collect()
    }

    fn reading(cards: &[(u32, u32)]) -> Reading {
        Reading {
            nvidia: cards.iter().copied().collect(),
        }
    }

    #[test]
    fn only_accelerator_nodes_count_as_one() {
        let held = |devices: &[&str], mount: Option<&str>| {
            let mut c = delonix_compute::Container::new(
                "x".into(),
                "x".into(),
                "x".into(),
                Vec::new(),
                "max".into(),
            );
            c.devices = devs(devices);
            c.mounts.extend(mount.map(|m| delonix_compute::Mount {
                source: m.into(),
                target: m.into(),
                readonly: false,
                propagation: None,
                optional: false,
            }));
            held_by(&c)
        };
        for d in [
            "/dev/nvidia0:/dev/nvidia0",
            "/dev/dri/renderD128",
            "/dev/accel/accel0",
            "/dev/kfd",
        ] {
            assert_eq!(held(&[d], None).len(), 1, "{d}");
        }
        assert!(held(&["/dev/fuse", "/dev/net/tun"], None).is_empty());
        // Given as a volume, it is the same card.
        assert_eq!(held(&[], Some("/dev/dri")), ["/dev/dri"]);
        assert!(held(&[], Some("/dev")).is_empty());
        assert!(held(&[], Some("/srv/data")).is_empty());
    }

    #[test]
    fn a_card_answers_for_its_own_holder_and_not_for_the_other_card() {
        let r = reading(&[(0, 97), (1, 0)]);
        let ctl = "/dev/nvidiactl:/dev/nvidiactl";
        assert_eq!(
            r.busy(&devs(&[ctl, "/dev/nvidia0:/dev/nvidia0"])),
            Some(true)
        );
        assert_eq!(
            r.busy(&devs(&[ctl, "/dev/nvidia1:/dev/nvidia1"])),
            Some(false)
        );
        assert_eq!(r.busy(&devs(&["/dev/nvidia0", "/dev/nvidia1"])), Some(true));
    }

    /// The fail-safe half: what cannot be read is never reported as quiet.
    #[test]
    fn an_accelerator_nobody_can_read_is_unmeasured_and_never_quiet() {
        let r = reading(&[(0, 0)]);
        assert_eq!(r.busy(&devs(&["/dev/nvidia3"])), None);
        assert_eq!(r.busy(&devs(&["/dev/nvidia0", "/dev/nvidia3"])), None);
        assert_eq!(r.busy(&devs(&["/dev/accel/accel0"])), None);
        assert_eq!(r.busy(&devs(&["/dev/nvidia0", "/dev/accel/accel0"])), None);
        assert_eq!(r.busy(&devs(&["/dev/nvidiactl"])), None);
        assert_eq!(Reading::default().busy(&devs(&["/dev/nvidia0"])), None);
        // A busy card settles it whatever the others say.
        let hot = reading(&[(0, 5)]);
        assert_eq!(hot.busy(&devs(&["/dev/nvidia0", "/dev/kfd"])), Some(true));
    }

    /// NVIDIA's CDI spec hands the card's DRM nodes over too. Counting them as
    /// an unread accelerator would keep every GPU container awake for good.
    #[test]
    fn the_nvidia_drm_nodes_are_covered_by_the_card_and_an_intel_one_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        for (node, vendor) in [("renderD128", "0x10de\n"), ("renderD129", "0x8086\n")] {
            let d = tmp.path().join(node).join("device");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("vendor"), vendor).unwrap();
        }
        let r = reading(&[(0, 0)]);
        assert_eq!(
            r.busy_in(&devs(&["/dev/nvidia0", "/dev/dri/renderD128"]), tmp.path()),
            Some(false)
        );
        assert_eq!(
            r.busy_in(&devs(&["/dev/nvidia0", "/dev/dri/renderD129"]), tmp.path()),
            None
        );
    }

    /// Bus order and minor order differ on purpose here: a reading matched by
    /// position would give each card the other one's number.
    #[test]
    fn cards_are_joined_by_bus_address_and_an_unreported_one_is_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        for (bus, minor) in [
            ("0000:01:00.0", 1),
            ("0000:c1:00.0", 0),
            ("0000:c2:00.0", 2),
        ] {
            let d = tmp.path().join(bus);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("information"),
                format!("Model: \t\t NVIDIA L4\nDevice Minor: \t {minor}\n"),
            )
            .unwrap();
        }
        let csv = "00000000:01:00.0, 88\n00000000:C1:00.0, 0\n00000000:C2:00.0, [N/A]\n";
        assert_eq!(by_minor(csv, tmp.path()), BTreeMap::from([(1, 88), (0, 0)]));
    }

    #[test]
    fn a_node_with_no_nvidia_container_is_not_probed() {
        let none: Vec<String> = devs(&["/dev/dri/card0"]);
        assert_eq!(Reading::take([none.as_slice()]), Reading::default());
    }
}
