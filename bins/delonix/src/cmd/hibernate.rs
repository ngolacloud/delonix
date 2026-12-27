//! Putting workloads to sleep and waking them (ADR-0150).
//!
//! [`crate::cmd::container`] owns the activation of ONE container (ADR-0129 F5);
//! this module owns what is new when the unit is a pod, and what both share:
//!
//! * the pod verb, `pod activate`, and the units that call it: one socket per
//!   published port, all of them waking the whole pod;
//! * the stop that means «asleep» and not «stopped by somebody»;
//! * the wake that finds its memory taken, makes room and waits.

use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

use delonix_compute::{ActivatedPort, Container};
use delonix_linux::{finops_advice, finops_reclaim, wake};
use delonix_model::records::Status;
use delonix_model::{Error, Result};
use delonix_state::Store;

use super::container::{self, Published};
use super::util::{open_stores, state_root};
use super::{po, pod, system};

/// Held by whoever is putting a workload to sleep or starting one that sleeps, one
/// at a time on the node.
///
/// Without it a pass could stop the pod a socket is waking, two sockets of one pod
/// could start it twice, and two wakes could both count the same free memory.
///
/// A POSIX record lock and not `flock`: starting a container on the host network
/// FORKS a supervisor, which would inherit an `flock` and hold it for that
/// container's whole life if this process died before releasing it. A record lock
/// belongs to the process and dies with it.
pub(crate) struct NodeLock {
    _file: std::fs::File,
}

impl NodeLock {
    pub(crate) fn acquire(deadline: Instant) -> Result<NodeLock> {
        Self::acquire_at(&state_root().join("hibernate.lock"), deadline)
    }

    fn acquire_at(path: &std::path::Path, deadline: Instant) -> Result<NodeLock> {
        let fail = |e: std::io::Error| Error::Invalid(format!("{}: {e}", path.display()));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(fail)?;
        // SAFETY: an all-zero `flock` is a valid value: the whole file, from its start.
        let mut whole: libc::flock = unsafe { std::mem::zeroed() };
        whole.l_type = libc::F_WRLCK as libc::c_short;
        whole.l_whence = libc::SEEK_SET as libc::c_short;
        loop {
            // SAFETY: `file` is open for writing, `whole` outlives the call.
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &whole) } == 0 {
                return Ok(NodeLock { _file: file });
            }
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EACCES) | Some(libc::EAGAIN) | Some(libc::EINTR) => {}
                _ => return Err(fail(e)),
            }
            if Instant::now() >= deadline {
                return Err(Error::Invalid(
                    po::t("another command is putting a workload to sleep or waking one, and did not finish in time").to_string(),
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Stops these, in the order given, and marks each one asleep.
///
/// Through the engine's own stop and with each one's OWN grace period: a
/// hibernation is not a reason to kill a workload sooner than its operator said it
/// may take to shut down.
///
/// If one refuses to stop, the ones before it stay asleep: they carry the mark, so
/// the next packet starts them again, and the next pass finds the rest still idle.
fn stop_marking(store: &Store, members: &[Container]) -> Result<()> {
    for c in members {
        // Read BEFORE the stop, which takes the cgroup away. Unreadable is zero:
        // it is asleep all the same, and its wake is not held back by a guess.
        let held = wake::held(&delonix_linux::accounting_cgroup(c)).unwrap_or(0);
        container::stop_container(store, &c.id, c.stop_timeout.unwrap_or(10))?;
        store.update(&c.id, |cur| {
            cur.hibernated_bytes = Some(held);
            true
        })?;
    }
    Ok(())
}

/// Carries out one planned hibernation. Silent on stdout: the caller may be
/// printing a JSON document.
pub(crate) fn sleep(
    _held: &NodeLock,
    store: &Store,
    h: &finops_reclaim::Hibernation,
) -> Result<()> {
    let members = h
        .members
        .iter()
        .map(|(id, _)| store.load(id))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // The verdict is as old as the pass, and the stops before this one took their
    // grace periods: somebody may have connected since.
    let quiet = members.iter().all(|c| {
        c.pid
            .is_some_and(|p| finops_reclaim::inbound_connections(p) == Some(0))
    });
    if !quiet {
        return Err(Error::Invalid(
            po::t("a client connected since it was judged idle: left running").to_string(),
        ));
    }
    stop_marking(store, &members)?;
    // The stop is an event, and the activation is another (ADR-0129 F5c): an
    // operator reading the log sees a workload sleep and wake instead of inferring
    // it from a gap.
    delonix_node::events::emit(
        &state_root(),
        "finops",
        "hibernate",
        &h.id,
        &h.name,
        Some(&h.reason),
    );
    Ok(())
}

/// Memory these need to come back: what each one held when it went to sleep.
///
/// Only what was MEASURED counts. A declared ceiling is what a workload may take and
/// not what it takes, and waiting for room for a ceiling would keep a service down
/// for memory it never uses.
fn need(members: &[Container]) -> u64 {
    members
        .iter()
        .filter(|c| !c.is_live())
        .filter_map(|c| c.hibernated_bytes)
        .sum()
}

/// What the reclaim pass would put to sleep right now, minus the one being woken.
fn idle_workloads(store: &Store, waking: &[String]) -> Result<Vec<finops_reclaim::Hibernation>> {
    let root = state_root();
    let running: Vec<Container> = store
        .list()?
        .into_iter()
        .filter(|c| c.pid.is_some() && !waking.contains(&c.id))
        .collect();
    let windows = finops_advice::collect(&root, &running);
    let candidates =
        finops_reclaim::candidates(&root, &running, &windows, delonix_node::now_unix());
    Ok(finops_reclaim::plan_hibernation(
        &candidates,
        &finops_reclaim::armed_pods(&running),
    ))
}

/// Runs `start` once there is memory for `ids`, making room or waiting for it until
/// `deadline` (ADR-0150 D4). Never stops a workload that is working.
pub(crate) fn when_there_is_room(
    store: &Store,
    name: &str,
    ids: &[String],
    deadline: Instant,
    start: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let mut said = false;
    loop {
        let lock = NodeLock::acquire(deadline)?;
        // Read again on every round: another socket of the same pod may have
        // started it while this one waited.
        let now = ids
            .iter()
            .map(|id| store.load(id))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let need = need(&now);
        let free = wake::free_memory().unwrap_or(u64::MAX);
        let idle = if free < need {
            idle_workloads(store, ids)?
        } else {
            Vec::new()
        };
        let gives: Vec<u64> = idle.iter().map(|h| gives_back(store, h)).collect();
        match wake::room(need, free, &gives) {
            wake::Room::Enough => return start(),
            wake::Room::Sleep(which) => {
                for i in which {
                    let h = &idle[i];
                    eprintln!(
                        "delonix: {}",
                        po::tf(
                            "putting {idle} to sleep to make room for {name}",
                            &[("idle", &h.name), ("name", name)]
                        )
                    );
                    if let Err(e) = sleep(&lock, store, h) {
                        eprintln!("delonix: {}: {e}", h.name);
                    }
                }
            }
            wake::Room::Wait if !said => {
                said = true;
                eprintln!(
                    "delonix: {}",
                    po::tf(
                        "{name} needs {need} to wake and {free} is free: waiting for memory",
                        &[
                            ("name", name),
                            ("need", &system::human(need)),
                            ("free", &system::human(free))
                        ]
                    )
                );
            }
            wake::Room::Wait => {}
        }
        drop(lock);
        if Instant::now() >= deadline {
            return Err(Error::Invalid(po::tf(
                "'{name}' needs {need} to wake and {free} is free: no idle workload that opted in to activation could make enough room, and one that is working is never stopped for another",
                &[
                    ("name", name),
                    ("need", &system::human(need)),
                    ("free", &system::human(free)),
                ],
            )));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// What stopping it would REALLY free, counted as [`wake::free_memory`] counts:
/// page cache is free already, so it buys nothing.
fn gives_back(store: &Store, h: &finops_reclaim::Hibernation) -> u64 {
    h.members
        .iter()
        .filter_map(|(id, _)| store.load(id).ok())
        .filter_map(|c| wake::held(&delonix_linux::accounting_cgroup(&c)))
        .sum()
}

/// Seconds left, and never zero: a check that is asked at least once.
pub(crate) fn left(deadline: Instant) -> u64 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_secs()
        .max(1)
}

fn members_or_refuse(store: &Store, name: &str) -> Result<Vec<Container>> {
    let mut members = pod::members_of(store, name)?;
    if members.is_empty() {
        return Err(Error::NotFound(format!(
            "pod: {name} (see `delonix get pods`)"
        )));
    }
    for c in members.iter_mut() {
        let _ = delonix_linux::reconcile_status(c);
        if c.status == Status::Paused {
            return Err(Error::Invalid(po::tf(
                "pod '{name}' is paused: unpause or stop it first",
                &[("name", name)],
            )));
        }
    }
    Ok(members)
}

/// Which members a wake starts. PURE.
///
/// The ones that went to sleep, so a pod comes back as it was: a member that had
/// finished its work before does not run again. With none asleep this is a pod
/// somebody stopped, or one that never slept, and it is all of them.
fn to_wake(members: &[Container]) -> Vec<Container> {
    let down: Vec<&Container> = members.iter().filter(|c| c.pid.is_none()).collect();
    let asleep = down.iter().any(|c| c.hibernated_bytes.is_some());
    down.into_iter()
        .filter(|c| !asleep || c.hibernated_bytes.is_some())
        .cloned()
        .collect()
}

/// `pod activate`: start it and wait until it serves, idempotently.
pub(crate) fn activate_pod(name: &str, timeout: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let (images, store) = open_stores()?;
    let members = members_or_refuse(&store, name)?;
    let ids: Vec<String> = members.iter().map(|c| c.id.clone()).collect();

    when_there_is_room(&store, name, &ids, deadline, || {
        // Under the lock, so what another socket just started is seen as running.
        let now = members_or_refuse(&store, name)?;
        pod::start_members(
            &to_wake(&now),
            |c| container::already_running(&store, &c.id),
            |c| container::cmd_start(&images, &store, &c.id),
        )?;
        Ok(())
    })?;

    // Whatever called this splices a client onto the pod the moment it returns, so
    // every member with a probe has to pass it, not only the one behind the port the
    // packet came in on: that one may need the others.
    let mut armed = false;
    for c in members_or_refuse(&store, name)? {
        armed |= !c.pod_activation.is_empty();
        let expected = c.pid.is_some() || !c.pod_activation.is_empty();
        if expected && container::health_probe(&images, &c).is_some() {
            container::wait_until_healthy(&images, &store, &c.id, left(deadline))?;
        }
    }
    if armed {
        delonix_node::events::emit(
            &state_root(),
            "finops",
            "activate",
            name,
            name,
            Some("first packet on one of the pod's activation endpoints"),
        );
    }
    println!("{}", po::tf("pod/{name}: serving", &[("name", name)]));
    Ok(())
}

/// The unit name that holds one public endpoint for a pod.
///
/// The endpoint is part of it, so a pod has as many as it publishes and two pods
/// whose names sanitise alike cannot meet: an endpoint is held once per node. The
/// prefix is one no container's stem can start with.
fn pod_stem(name: &str, public: &str) -> String {
    let safe: String = format!("{name}-{public}")
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '.' | '-' => c,
            _ => '-',
        })
        .collect();
    format!("delonix-activatepod-{safe}")
}

/// Every port the pod publishes, with the index of the member that publishes it.
/// PURE.
///
/// All or nothing: a port left out would answer while the pod is up and refuse while
/// it sleeps, which no operator asked for. So a udp one is a refusal: a socket proxy
/// speaks tcp.
fn pod_published(name: &str, members: &[Container]) -> Result<Vec<(usize, Published)>> {
    let mut out = Vec::new();
    for (i, c) in members.iter().enumerate() {
        for (index, spec) in c.ports.iter().enumerate() {
            let (addr, host_port, cont_port, proto) = delonix_sdn::parse_publish_addr(spec)?;
            if proto != "tcp" {
                return Err(Error::Invalid(po::tf(
                    "pod '{name}' publishes '{spec}': activation can only hold tcp ports",
                    &[("name", name), ("spec", spec)],
                )));
            }
            let Some(addr) = addr else {
                return Err(Error::Invalid(po::tf(
                    "'{name}' does not say which address it publishes '{spec}' on: republish it with an explicit address, as in 127.0.0.1:{spec}",
                    &[("name", name), ("spec", spec)],
                )));
            };
            out.push((
                i,
                Published {
                    index,
                    addr,
                    host_port,
                    cont_port,
                },
            ));
        }
    }
    if out.is_empty() {
        return Err(Error::Invalid(po::tf(
            "pod '{name}' publishes no host port: nothing would wake it",
            &[("name", name)],
        )));
    }
    Ok(out)
}

/// `pod activate --install-units`.
pub(crate) fn arm_pod(name: &str, timeout: u64, exit_idle: u64) -> Result<()> {
    let (images, store) = open_stores()?;
    let members = members_or_refuse(&store, name)?;

    // Everything that makes the units a lie is refused BEFORE a byte is written.
    if members.iter().any(|c| !c.pod_activation.is_empty()) {
        return Err(Error::Invalid(po::tf(
            "pod '{name}' already has activation units: remove them first with `delonix pod activate {name} --uninstall-units`",
            &[("name", name)],
        )));
    }
    let published = pod_published(name, &members)?;
    for (i, _) in &published {
        if container::health_probe(&images, &members[*i]).is_none() {
            return Err(Error::Invalid(po::tf(
                "'{name}' publishes a port and has no readinessProbe, so activation cannot know when it serves",
                &[("name", &members[*i].name)],
            )));
        }
    }
    let proxyd = container::socket_proxyd()?;
    let exe = delonix_node::own_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "delonix".into());

    let mut reserved = container::reserved_host_ports(store.list()?.iter());
    let mut swaps: Vec<(usize, usize, ActivatedPort, String)> = Vec::new();
    for (i, p) in &published {
        let private = container::private_port(&p.addr, &reserved)?;
        reserved.insert(private);
        swaps.push((
            *i,
            p.index,
            ActivatedPort {
                public: p.endpoint(),
                before: members[*i].ports[p.index].clone(),
                now: container::republish_on(p, private),
            },
            format!("{}:{private}", p.addr),
        ));
    }

    // The sockets cannot take ports the pod is holding, so it goes to sleep now and
    // the first packet brings it back.
    let lock = NodeLock::acquire(Instant::now() + Duration::from_secs(timeout))?;
    let up: Vec<Container> = members
        .iter()
        .rev()
        .filter(|c| c.pid.is_some())
        .cloned()
        .collect();
    if !up.is_empty() {
        eprintln!(
            "delonix: {}",
            po::tf(
                "stopping {name} to hand its port to the socket",
                &[("name", name)]
            )
        );
        stop_marking(&store, &up)?;
    }

    // Recorded BEFORE a unit is written: if writing one fails, `--uninstall-units`
    // still finds every port to give back.
    for (i, slot, port, _) in &swaps {
        store.update(&members[*i].id, |cur| {
            if let Some(spec) = cur.ports.get_mut(*slot) {
                *spec = port.now.clone();
            }
            cur.pod_activation.push(port.clone());
            true
        })?;
    }
    drop(lock);

    let (dir, user_mode) = system::systemd_unit_dir();
    let write = |file: String, text: String| {
        let path = dir.join(file);
        std::fs::write(&path, text).map_err(|e| Error::Runtime {
            context: "pod activate --install-units",
            message: format!("{}: {e}", path.display()),
        })
    };
    std::fs::create_dir_all(&dir).map_err(|e| Error::Runtime {
        context: "pod activate --install-units",
        message: format!("{}: {e}", dir.display()),
    })?;
    let mut sockets = Vec::new();
    for (_, _, port, backend) in &swaps {
        let stem = pod_stem(name, &port.public);
        write(
            format!("{stem}.socket"),
            container::activation_socket_unit_text("pod", name, &port.public),
        )?;
        write(
            format!("{stem}.service"),
            container::activation_proxy_unit_text(
                &stem, "pod", name, &exe, &proxyd, backend, timeout, exit_idle,
            ),
        )?;
        sockets.push(format!("{stem}.socket"));
    }
    system::systemctl(user_mode, &["daemon-reload"]);
    let mut enable = vec!["enable", "--now"];
    enable.extend(sockets.iter().map(String::as_str));
    let armed = system::systemctl(user_mode, &enable);
    for (_, _, port, backend) in &swaps {
        println!(
            "{}",
            po::tf(
                "activation armed at {listen}, forwarding to {backend}",
                &[("listen", &port.public), ("backend", backend)]
            )
        );
    }
    println!(
        "{}",
        po::tf(
            "pod/{name} is asleep: the first packet on any of them starts every member",
            &[("name", name)]
        )
    );
    if !armed {
        eprintln!(
            "delonix: {}",
            po::t("units written but `systemctl enable --now` failed — enable it by hand")
        );
    }
    Ok(())
}

/// `pod activate --uninstall-units`: the pod publishes its own ports again.
///
/// A pod that is running is stopped and started around it. It is publishing the
/// private ports, which nobody uses, and leaving it there would take the service
/// down until somebody restarted it.
pub(crate) fn disarm_pod(name: &str) -> Result<()> {
    let (images, store) = open_stores()?;
    let members = members_or_refuse(&store, name)?;
    if members.iter().all(|c| c.pod_activation.is_empty()) {
        println!(
            "{}",
            po::tf(
                "no activation units were installed for {name}",
                &[("name", name)]
            )
        );
        return Ok(());
    }
    let lock = NodeLock::acquire(Instant::now() + Duration::from_secs(60))?;
    for c in &members {
        forget_units(c);
    }
    let up: Vec<Container> = members
        .iter()
        .filter(|c| c.pid.is_some())
        .cloned()
        .collect();
    let backwards: Vec<Container> = up.iter().rev().cloned().collect();
    stop_marking(&store, &backwards)?;
    for c in &members {
        store.update(&c.id, |cur| {
            put_ports_back(cur);
            true
        })?;
    }
    for c in &up {
        container::cmd_start(&images, &store, &c.id)?;
    }
    drop(lock);
    println!(
        "{}",
        po::tf("activation units removed for {name}", &[("name", name)])
    );
    if up.is_empty() {
        println!(
            "{}",
            po::tf(
                "pod/{name} is stopped and nothing will wake it: `delonix pod start {name}`",
                &[("name", name)]
            )
        );
    }
    Ok(())
}

/// Undoes the swap in the record: every private spec becomes the one it replaced,
/// and the opt-in goes with it. PURE. Matched by the spec and not by position, so a
/// port list that changed since is left as it is.
pub(crate) fn put_ports_back(c: &mut Container) {
    for port in std::mem::take(&mut c.pod_activation) {
        if let Some(spec) = c.ports.iter_mut().find(|s| **s == port.now) {
            *spec = port.before;
        }
    }
    c.hibernated_bytes = None;
}

/// Removes the units that hold this container's ports, if it has any.
///
/// Also what `rm` calls: a socket left behind would hold the port for a workload
/// that no longer exists, and refuse it to the next one.
pub(crate) fn forget_units(c: &Container) {
    let mut stems: Vec<String> = Vec::new();
    if c.activation_public.is_some() {
        stems.push(container::activation_stem(&c.name));
    }
    if let Some(name) = c.labels.get(pod::POD_LABEL) {
        stems.extend(c.pod_activation.iter().map(|p| pod_stem(name, &p.public)));
    }
    if stems.is_empty() {
        return;
    }
    let (dir, user_mode) = system::systemd_unit_dir();
    for stem in &stems {
        let (socket, service) = (format!("{stem}.socket"), format!("{stem}.service"));
        system::systemctl(user_mode, &["disable", "--now", &socket]);
        system::systemctl(user_mode, &["stop", &service]);
        let _ = std::fs::remove_file(dir.join(socket));
        let _ = std::fs::remove_file(dir.join(service));
    }
    system::systemctl(user_mode, &["daemon-reload"]);
}

/// The ids an activation socket will start again, so a `prune` leaves them alone.
/// PURE.
///
/// Being stopped is how these spend most of their time, and it was the engine that
/// stopped them: «every stopped container» was never meant to include a service
/// whose port still answers. One armed member covers its whole pod.
pub(crate) fn waiting_for_a_packet(all: &[Container]) -> std::collections::HashSet<String> {
    let pods: std::collections::HashSet<&String> = all
        .iter()
        .filter(|c| !c.pod_activation.is_empty())
        .filter_map(|c| c.labels.get(pod::POD_LABEL))
        .collect();
    all.iter()
        .filter(|c| {
            c.activation_public.is_some()
                || c.labels
                    .get(pod::POD_LABEL)
                    .is_some_and(|p| pods.contains(p))
        })
        .map(|c| c.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, ports: &[&str]) -> Container {
        let mut c = Container::new(
            format!("id-{name}"),
            format!("shop-{name}"),
            "alpine".into(),
            vec!["true".into()],
            "64M".into(),
        );
        c.labels.insert(pod::POD_LABEL.into(), "shop".into());
        c.ports = ports.iter().map(|p| p.to_string()).collect();
        c
    }

    fn port(public: &str, before: &str, now: &str) -> ActivatedPort {
        ActivatedPort {
            public: public.into(),
            before: before.into(),
            now: now.into(),
        }
    }

    #[test]
    fn every_port_of_every_member_is_held_or_the_pod_is_refused() {
        let web = member("web", &["0.0.0.0:80:8080", "127.0.0.1:81:8081"]);
        let api = member("api", &["0.0.0.0:90:9090"]);
        let side = member("side", &[]);
        let got = pod_published("shop", &[web.clone(), side.clone(), api]).unwrap();
        let ends: Vec<_> = got.iter().map(|(i, p)| (*i, p.endpoint())).collect();
        assert_eq!(
            ends,
            vec![
                (0, "0.0.0.0:80".to_string()),
                (0, "127.0.0.1:81".to_string()),
                (2, "0.0.0.0:90".to_string())
            ]
        );
        let udp = member("dns", &["0.0.0.0:53:53/udp"]);
        assert!(pod_published("shop", &[web, udp]).is_err());
        assert!(pod_published("shop", &[member("x", &["80:80"])]).is_err());
        assert!(pod_published("shop", &[side]).is_err());
    }

    #[test]
    fn each_endpoint_has_its_own_unit_and_none_is_a_template() {
        let a = pod_stem("shop", "0.0.0.0:80");
        assert_eq!(a, "delonix-activatepod-shop-0.0.0.0-80");
        assert_ne!(a, pod_stem("shop", "0.0.0.0:81"));
        assert!(!pod_stem("a@b", "[::1]:80").contains(['@', ':', '[']));
        assert!(!a.starts_with(&container::activation_stem("")));
    }

    #[test]
    fn disarming_puts_back_exactly_what_was_published() {
        let mut c = member("web", &["0.0.0.0:32001:80", "10.0.0.1:32000:81"]);
        c.pod_activation = vec![
            port("10.0.0.1:81", "10.0.0.1:81:81/tcp", "10.0.0.1:32000:81"),
            port("0.0.0.0:80", "0.0.0.0:80:80", "0.0.0.0:32001:80"),
        ];
        c.hibernated_bytes = Some(1);
        put_ports_back(&mut c);
        assert_eq!(c.ports, vec!["0.0.0.0:80:80", "10.0.0.1:81:81/tcp"]);
        assert!(c.pod_activation.is_empty() && c.hibernated_bytes.is_none());
    }

    #[test]
    fn a_wake_brings_back_what_slept_and_not_what_had_finished() {
        let mut web = member("web", &[]);
        let done = member("migrate", &[]);
        let names = |v: Vec<Container>| v.into_iter().map(|c| c.name).collect::<Vec<_>>();
        assert_eq!(
            names(to_wake(&[web.clone(), done.clone()])),
            ["shop-web", "shop-migrate"],
            "nobody asleep: the pod was stopped by hand, or never slept"
        );
        web.hibernated_bytes = Some(0);
        assert_eq!(names(to_wake(&[web.clone(), done.clone()])), ["shop-web"]);
        web.pid = Some(1);
        web.hibernated_bytes = None;
        assert_eq!(names(to_wake(&[web, done])), ["shop-migrate"]);
    }

    #[test]
    fn only_what_was_measured_is_waited_for() {
        let mut a = member("a", &[]);
        let b = member("b", &[]);
        assert_eq!(need(&[a.clone(), b.clone()]), 0, "a ceiling is not a need");
        a.hibernated_bytes = Some(7);
        assert_eq!(need(&[a, b]), 7);
    }

    #[test]
    fn prune_leaves_alone_what_a_socket_will_start_again() {
        let mut web = member("web", &[]);
        web.pod_activation = vec![port("0.0.0.0:80", "a", "b")];
        let side = member("side", &[]);
        let mut lone = member("lone", &[]);
        lone.labels.clear();
        let mut armed = lone.clone();
        armed.id = "armed".into();
        armed.activation_public = Some("127.0.0.1:1".into());
        let kept = waiting_for_a_packet(&[web, side, lone, armed]);
        let mut kept: Vec<_> = kept.into_iter().collect();
        kept.sort();
        assert_eq!(kept, ["armed", "id-side", "id-web"]);
    }

    /// Two processes, because a record lock never conflicts with its own.
    #[test]
    fn the_lock_keeps_another_process_out_and_a_forked_child_does_not_keep_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("l");
        let held = NodeLock::acquire_at(&path, Instant::now()).unwrap();
        // SAFETY: the child only takes a lock and leaves through `_exit`.
        let try_in_child = || unsafe {
            let pid = libc::fork();
            if pid == 0 {
                let ok = NodeLock::acquire_at(&path, Instant::now()).is_ok();
                libc::_exit(i32::from(ok));
            }
            let mut st = 0;
            libc::waitpid(pid, &mut st, 0);
            libc::WEXITSTATUS(st) == 1
        };
        assert!(!try_in_child(), "held: refused");
        // A child that outlives the holder, as a supervisor does.
        // SAFETY: the child only sleeps and leaves through `_exit`.
        let child = unsafe { libc::fork() };
        if child == 0 {
            // SAFETY: as above.
            unsafe {
                libc::sleep(5);
                libc::_exit(0)
            };
        }
        drop(held);
        assert!(
            try_in_child(),
            "released, though the child still has the file"
        );
        // SAFETY: our own child.
        unsafe {
            libc::kill(child, libc::SIGKILL);
            libc::waitpid(child, std::ptr::null_mut(), 0);
        }
    }
}
