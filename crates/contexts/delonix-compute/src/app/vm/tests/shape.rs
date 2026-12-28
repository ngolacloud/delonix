//! `plan_shape`/`apply_shape` (ADR-0152): what is refused before anything
//! moves, which path a change takes, and what a failure half-way leaves.
use super::*;

const GIB: u64 = 1024 * 1024 * 1024;

type Engine<'a> = VmEngine<'a, MemRepo, FakeBackends, FakeDisks, FakeSeed>;

/// A running VM `app`: 1 vCPU, 64 MiB, a 2 GiB disk.
fn running<'a>(root: &'a Path, seen: &Rc<Seen>, ceilings: bool) -> Engine<'a> {
    *seen.disk_bytes.borrow_mut() = Some(2 * GIB);
    let e = engine(root, seen.clone());
    let mut c = cfg("app");
    if ceilings {
        c.vcpus_max = Some(4);
        c.memory_max_mib = Some(256);
    }
    e.create(&c).expect("create");
    seen.calls.borrow_mut().clear();
    e
}

fn hotplugs(seen: &Seen) {
    *seen.declared.borrow_mut() = vec![Capability::VmHotplugCpuAdd, Capability::VmHotplugMemoryAdd];
    *seen.hotplug_outcome.borrow_mut() = Some(HotplugOutcome::Complete);
}

fn vcpus(n: u32) -> ShapeChange {
    ShapeChange {
        vcpus: Some(n),
        ..Default::default()
    }
}

fn disk(bytes: u64) -> ShapeChange {
    ShapeChange {
        disk_bytes: Some(bytes),
        ..Default::default()
    }
}

const NOW: Duration = Duration::from_millis(1);

#[test]
fn growth_inside_the_ceiling_is_live_and_never_stops_the_guest() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, true);
    hotplugs(&seen);
    let change = ShapeChange {
        vcpus: Some(3),
        memory_mib: Some(128),
        disk_bytes: None,
        ..Default::default()
    };
    let plan = e.plan_shape("app", &change).unwrap();
    assert_eq!(plan.path, ShapePath::Live);
    assert!(calls(&seen).is_empty(), "a plan changes nothing");
    let out = e.apply_shape("app", &plan, NOW).unwrap();
    assert_eq!((out.vm.vcpus, out.vm.memory.as_str()), (3, "128M"));
    assert!(out.partial.is_empty());
    assert_eq!(
        calls(&seen),
        ["hotplug_add_cpu app -> 3", "hotplug_add_memory app -> 128"]
    );
}

#[test]
fn a_live_addition_the_guest_does_not_confirm_is_reported_partial() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, true);
    hotplugs(&seen);
    *seen.hotplug_outcome.borrow_mut() = Some(HotplugOutcome::Partial {
        reason: "no agent".into(),
    });
    let plan = e.plan_shape("app", &vcpus(2)).unwrap();
    let out = e.apply_shape("app", &plan, NOW).unwrap();
    assert_eq!(out.partial, ["vcpus: no agent"]);
    assert_eq!(e.repo.get("app").unwrap().vcpus, 2);
}

/// No ceiling, a decrease, a backend without hotplug, and any disk growth: the
/// four reasons a running guest has to stop, each named.
#[test]
fn what_a_running_guest_cannot_take_needs_a_restart_and_says_why() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    let why = |e: &Engine<'_>, c: &ShapeChange| match e.plan_shape("app", c).unwrap().path {
        ShapePath::Restart(r) => r.join("; "),
        other => panic!("{other:?}"),
    };
    assert!(why(&e, &vcpus(2)).contains("no hotplug headroom"));
    let less = ShapeChange {
        memory_mib: Some(32),
        ..Default::default()
    };
    assert!(why(&e, &less).contains("decrease"));
    assert!(why(&e, &disk(3 * GIB)).contains("boot disk"));

    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, true);
    assert!(why(&e, &vcpus(2)).contains("'fake' backend does not add vCPUs"));
}

#[test]
fn a_restart_stops_reshapes_and_starts_in_that_order() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    let change = ShapeChange {
        vcpus: Some(2),
        memory_mib: Some(128),
        disk_bytes: Some(3 * GIB),
        ..Default::default()
    };
    let plan = e.plan_shape("app", &change).unwrap();
    let out = e.apply_shape("app", &plan, NOW).unwrap();
    assert_eq!((out.vm.vcpus, out.vm.memory.as_str()), (2, "128M"));
    assert_eq!(out.vm.status, Status::Running);
    let seq: Vec<String> = calls(&seen)
        .iter()
        .map(|c| c.split(' ').next().unwrap().to_string())
        .filter(|c| ["stop", "resize_disk", "resize_cold", "boot"].contains(&c.as_str()))
        .collect();
    assert_eq!(seq, ["stop", "resize_disk", "resize_cold", "boot"]);
}

#[test]
fn a_stopped_vm_is_changed_and_left_stopped() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    e.stop("app").unwrap();
    seen.calls.borrow_mut().clear();
    let plan = e.plan_shape("app", &vcpus(2)).unwrap();
    assert_eq!(plan.path, ShapePath::Cold);
    let out = e.apply_shape("app", &plan, NOW).unwrap();
    assert_eq!((out.vm.vcpus, out.vm.status), (2, Status::Stopped));
    assert_eq!(calls(&seen), ["resize_cold app 2 64"]);
}

#[test]
fn the_disk_only_grows_and_the_same_size_is_no_change() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    let err = e.plan_shape("app", &disk(GIB)).unwrap_err();
    assert!(err.to_string().contains("never shrink"), "{err}");
    let same = e.plan_shape("app", &disk(2 * GIB)).unwrap();
    assert_eq!(same.path, ShapePath::Unchanged);
    // One byte more than it has rounds up to the next GiB, never down to a no-op.
    let plan = e.plan_shape("app", &disk(2 * GIB + 1)).unwrap();
    assert_eq!(plan.disk_gib, Some(3));
    // The same request over the size it rounded up to is no change either.
    *seen.disk_bytes.borrow_mut() = Some(3 * GIB);
    let again = e.plan_shape("app", &disk(2 * GIB + 1)).unwrap();
    assert_eq!(again.path, ShapePath::Unchanged);
    // A size past what the backend call can carry is refused, not wrapped.
    let err = e.plan_shape("app", &disk(u64::MAX)).unwrap_err();
    assert!(err.to_string().contains("larger than"), "{err}");
    assert!(calls(&seen).is_empty(), "{:?}", calls(&seen));
}

#[test]
fn what_the_backend_does_not_do_is_refused_by_name_before_the_stop() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    *seen.lacks.borrow_mut() = vec![Capability::VmDiskResize];
    let err = e.plan_shape("app", &disk(3 * GIB)).unwrap_err();
    assert!(err.to_string().contains("vm.disk.resize"), "{err}");
    *seen.lacks.borrow_mut() = vec![Capability::VmResizeCold];
    let err = e.plan_shape("app", &vcpus(2)).unwrap_err();
    assert!(err.to_string().contains("vm.resize.cold"), "{err}");
    assert!(calls(&seen).is_empty(), "{:?}", calls(&seen));
}

#[test]
fn a_paused_or_suspended_vm_and_an_empty_or_zero_change_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    assert!(e.plan_shape("app", &ShapeChange::default()).is_err());
    assert!(e.plan_shape("app", &vcpus(0)).is_err());
    let mut vm = e.repo.get("app").unwrap();
    vm.status = Status::Paused;
    e.repo.set("app", &vm).unwrap();
    let err = e.plan_shape("app", &vcpus(2)).unwrap_err();
    assert!(matches!(err, Error::ResizeNeedsStopped(_)), "{err}");
    vm.status = Status::Running;
    e.repo.set("app", &vm).unwrap();
    e.suspend("app").unwrap();
    let err = e.plan_shape("app", &vcpus(2)).unwrap_err();
    assert!(matches!(err, Error::Suspended(_)), "{err}");
}

/// The host cannot hold the new size: refused while the guest still runs.
#[test]
fn a_size_the_host_has_no_memory_for_is_refused_before_the_stop() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    let change = ShapeChange {
        memory_mib: Some(1 << 40),
        ..Default::default()
    };
    let err = e.plan_shape("app", &change).unwrap_err();
    assert!(matches!(err, Error::AdmissionRefused(_)), "{err}");
    assert!(calls(&seen).is_empty(), "{:?}", calls(&seen));
}

#[test]
fn a_stop_that_fails_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    let plan = e.plan_shape("app", &vcpus(2)).unwrap();
    *seen.fail_stop.borrow_mut() = true;
    let f = e.apply_shape("app", &plan, NOW).unwrap_err();
    assert!(f.left.contains("not stopped"), "{}", f.left);
    let vm = e.status("app").unwrap();
    assert_eq!((vm.vcpus, vm.status), (1, Status::Running));
}

/// The disk grows first and cannot shrink back: a reshape that fails after it
/// starts the guest again and says the disk stayed grown.
#[test]
fn a_reshape_that_fails_after_the_stop_starts_the_guest_again() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    let change = ShapeChange {
        vcpus: Some(2),
        memory_mib: None,
        disk_bytes: Some(3 * GIB),
        ..Default::default()
    };
    let plan = e.plan_shape("app", &change).unwrap();
    *seen.fail_resize.borrow_mut() = true;
    let f = e.apply_shape("app", &plan, NOW).unwrap_err();
    assert!(f.error.to_string().contains("the reshape failed"));
    assert!(f.left.contains("disk HAS grown"), "{}", f.left);
    assert!(f.left.contains("started again"), "{}", f.left);
    let vm = e.status("app").unwrap();
    assert_eq!((vm.vcpus, vm.status), (1, Status::Running));
}

#[test]
fn a_guest_that_does_not_boot_with_the_new_size_goes_back_to_the_old_one() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    *seen.boots_up_to.borrow_mut() = Some(1);
    let plan = e.plan_shape("app", &vcpus(2)).unwrap();
    let f = e.apply_shape("app", &plan, NOW).unwrap_err();
    assert!(f.left.contains("started again"), "{}", f.left);
    let vm = e.status("app").unwrap();
    assert_eq!((vm.vcpus, vm.status), (1, Status::Running));

    // It does not boot at all any more: STOPPED is said, never hidden.
    let plan = e.plan_shape("app", &vcpus(3)).unwrap();
    *seen.boots_up_to.borrow_mut() = Some(0);
    let f = e.apply_shape("app", &plan, NOW).unwrap_err();
    assert!(f.left.contains("STOPPED"), "{}", f.left);
    assert_eq!(e.status("app").unwrap().vcpus, 1);
}

/// vCPUs go in first and there is no hot remove: a failure on memory leaves
/// them, and the answer has the numbers.
#[test]
fn a_live_change_that_fails_half_way_says_what_is_in() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, true);
    hotplugs(&seen);
    let change = ShapeChange {
        vcpus: Some(2),
        memory_mib: Some(128),
        disk_bytes: None,
        ..Default::default()
    };
    let plan = e.plan_shape("app", &change).unwrap();
    *seen.fail_hot_memory.borrow_mut() = true;
    let f = e.apply_shape("app", &plan, NOW).unwrap_err();
    assert!(f.left.contains("2 vCPUs and 64M"), "{}", f.left);
}

#[test]
fn the_qcow2_header_gives_the_virtual_size_and_anything_else_is_refused() {
    use crate::vm_backend::qcow2_header_virtual_size;
    let mut h = vec![0u8; 104];
    h[..4].copy_from_slice(b"QFI\xfb");
    h[7] = 3;
    h[24..32].copy_from_slice(&(5 * GIB).to_be_bytes());
    assert_eq!(qcow2_header_virtual_size(&h), Some(5 * GIB));
    assert_eq!(qcow2_header_virtual_size(&h[..31]), None);
    assert_eq!(qcow2_header_virtual_size(&[0u8; 64]), None);

    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("d.qcow2");
    assert!(qcow2_virtual_size_of(&p).is_err(), "a missing file");
    std::fs::write(&p, &h).unwrap();
    assert_eq!(qcow2_virtual_size_of(&p).unwrap(), 5 * GIB);
}

/// The boot definition would override or contradict the new size: refused by
/// name, instead of a record that says one thing and a guest that has another.
#[test]
fn a_size_the_boot_definition_overrides_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    let edit = |f: &dyn Fn(&mut Vm)| {
        let mut vm = e.repo.get("app").unwrap();
        f(&mut vm);
        e.repo.set("app", &vm).unwrap();
    };
    edit(&|vm| {
        vm.boot.cpu_topology = Some(crate::CpuTopology {
            sockets: 1,
            cores: 1,
            threads: 1,
        })
    });
    let err = e.plan_shape("app", &vcpus(2)).unwrap_err();
    assert!(err.to_string().contains("topology"), "{err}");
    edit(&|vm| {
        vm.boot.cpu_topology = None;
        vm.boot.libvirt_xml = Some("<domain/>".into());
    });
    let err = e.plan_shape("app", &vcpus(2)).unwrap_err();
    assert!(err.to_string().contains("libvirtXml"), "{err}");
    assert!(e.plan_shape("app", &disk(3 * GIB)).is_ok());
    assert!(calls(&seen).is_empty(), "{:?}", calls(&seen));
}

#[test]
fn a_memory_size_that_cannot_be_read_back_is_refused_on_a_stopped_vm_too() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    e.stop("app").unwrap();
    let change = ShapeChange {
        memory_mib: Some((i64::MAX as u64).div_ceil(1 << 20)),
        ..Default::default()
    };
    assert!(e.plan_shape("app", &change).is_err());
}

/// A host with no memory left for a NEW boot: a guest whose memory does not
/// grow was running there a moment ago, and comes back.
#[test]
fn a_restart_that_needs_no_more_memory_is_not_refused_for_memory() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    let mut vm = e.repo.get("app").unwrap();
    vm.memory = format!("{}M", 1u64 << 40); // more than any host has
    e.repo.set("app", &vm).unwrap();
    let plan = e.plan_shape("app", &vcpus(2)).unwrap();
    let out = e.apply_shape("app", &plan, NOW).unwrap();
    assert_eq!((out.vm.vcpus, out.vm.status), (2, Status::Running));

    // And when the new size does not boot, the way back is not refused either.
    let plan = e.plan_shape("app", &vcpus(3)).unwrap();
    *seen.boots_up_to.borrow_mut() = Some(2);
    let f = e.apply_shape("app", &plan, NOW).unwrap_err();
    assert!(f.left.contains("started again"), "{}", f.left);
    assert_eq!(e.status("app").unwrap().status, Status::Running);
}

fn ceilings(vcpus: Option<u32>, memory_mib: Option<u64>) -> ShapeChange {
    ShapeChange {
        vcpus_max: Some(vcpus),
        memory_max_mib: Some(memory_mib),
        ..Default::default()
    }
}

#[test]
fn a_ceiling_is_set_across_a_restart_and_the_next_growth_is_live() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    hotplugs(&seen);
    let set = ceilings(Some(4), Some(256));
    let plan = e.plan_shape("app", &set).unwrap();
    assert!(
        matches!(&plan.path, ShapePath::Restart(why) if why.join("").contains("ceiling")),
        "{plan:?}"
    );
    let vm = e.apply_shape("app", &plan, NOW).unwrap().vm;
    assert_eq!((vm.vcpus_max, vm.memory_max_mib), (Some(4), Some(256)));
    assert_eq!(
        e.plan_shape("app", &set).unwrap().path,
        ShapePath::Unchanged
    );
    assert_eq!(
        e.plan_shape("app", &vcpus(3)).unwrap().path,
        ShapePath::Live
    );
    // Removed again: the same growth needs the restart.
    let plan = e.plan_shape("app", &ceilings(None, None)).unwrap();
    e.apply_shape("app", &plan, NOW).unwrap();
    assert!(matches!(
        e.plan_shape("app", &vcpus(3)).unwrap().path,
        ShapePath::Restart(_)
    ));
}

#[test]
fn a_ceiling_that_means_nothing_is_refused_before_the_stop() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    let low = e.plan_shape("app", &ceilings(None, Some(32))).unwrap_err();
    assert_eq!(low.number(), 1536, "{low}");
    // Below the size asked for in the same request, too.
    let both = ShapeChange {
        vcpus: Some(6),
        ..ceilings(Some(4), None)
    };
    assert_eq!(e.plan_shape("app", &both).unwrap_err().number(), 1536);
    *seen.lacks.borrow_mut() = vec![Capability::VmHotplugCpuAdd];
    let none = e.plan_shape("app", &ceilings(Some(4), None)).unwrap_err();
    assert!(none.to_string().contains("vm.hotplug.cpu.add"), "{none}");
    assert!(calls(&seen).is_empty());
}

#[test]
fn a_ceiling_the_vm_does_not_start_with_is_taken_back() {
    let root = tempfile::tempdir().unwrap();
    let seen = Rc::new(Seen::default());
    let e = running(root.path(), &seen, false);
    *seen.boots_up_to.borrow_mut() = Some(1);
    let change = ShapeChange {
        vcpus: Some(2),
        ..ceilings(Some(4), None)
    };
    let plan = e.plan_shape("app", &change).unwrap();
    e.apply_shape("app", &plan, NOW).unwrap_err();
    let vm = e.repo.get("app").unwrap();
    assert_eq!(
        (vm.vcpus, vm.vcpus_max, vm.status),
        (1, None, Status::Running)
    );
}
