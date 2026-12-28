//! `VirtualMachineService::GetVirtualMachineStats` (ADR-0156): one sample of
//! what a VM uses. A value nobody measured is absent and named, never a zero.

use std::time::{SystemTime, UNIX_EPOCH};

use delonix_compute::vm_backend::VmStats;
use tonic::Status;

use crate::proto::v1::{GetVirtualMachineStatsRequest, VirtualMachineStats};

/// `GetVirtualMachineStats` over the VMs of `vms`.
pub fn stats_in(
    root: &std::path::Path,
    vms: &dyn crate::vms::VmPort,
    req: &GetVirtualMachineStatsRequest,
) -> Result<VirtualMachineStats, Status> {
    let namespace = if req.namespace.is_empty() {
        "default"
    } else {
        &req.namespace
    };
    // Both become part of a path below, so they are held to their alphabet first.
    if !delonix_compute::vm::valid_vm_name(&req.name)
        || !delonix_compute::vm::valid_vm_namespace(namespace)
    {
        return Err(Status::invalid_argument(format!(
            "GetVirtualMachineStats: '{namespace}/{}' is not a valid virtual machine name",
            req.name
        )));
    }
    crate::vms::find(vms, root, namespace, &req.name)?;
    let stats = vms
        .stats(&crate::vms::reference(namespace, &req.name))
        .map_err(|e| {
            if e.is_not_found() {
                Status::not_found(format!(
                    "virtual machine '{}' in namespace '{namespace}'",
                    req.name
                ))
            } else {
                crate::network_ops::status_of(&e)
            }
        })?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Ok(message(
        &stats,
        pbjson_types::Timestamp {
            seconds: signed(now.as_secs()),
            nanos: now.subsec_nanos() as i32,
        },
    ))
}

fn message(s: &VmStats, time: pbjson_types::Timestamp) -> VirtualMachineStats {
    let mut unmeasured = Vec::new();
    let mut value = |field: &str, v: Option<u64>| {
        if v.is_none() {
            unmeasured.push(field.to_string());
        }
        v.map(signed)
    };
    let (net, disk) = (s.counters.network, s.counters.disk);
    VirtualMachineStats {
        time: Some(time),
        start_time: value("start_time", s.started_at_unix)
            .map(|seconds| pbjson_types::Timestamp { seconds, nanos: 0 }),
        cpu_usage_nanos: value(
            "cpu_usage",
            s.cpu_usage_usec.map(|u| u.saturating_mul(1000)),
        ),
        memory_assigned_bytes: signed(s.memory_assigned_bytes),
        memory_used_bytes: value("memory_used", s.counters.memory_used_bytes),
        memory_resident_bytes: value("memory_resident", s.memory_resident_bytes),
        network_rx_bytes: value("network_rx", net.map(|n| n.rx_bytes)),
        network_tx_bytes: value("network_tx", net.map(|n| n.tx_bytes)),
        disk_read_bytes: value("disk_read", disk.map(|d| d.read_bytes)),
        disk_write_bytes: value("disk_write", disk.map(|d| d.write_bytes)),
        disk_read_operations: value("disk_read_operations", disk.map(|d| d.read_operations)),
        disk_write_operations: value("disk_write_operations", disk.map(|d| d.write_operations)),
        unmeasured,
    }
}

fn signed(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use delonix_compute::vm_backend::{DiskCounters, NetworkCounters, VmCounters};

    fn json(s: &VmStats) -> serde_json::Value {
        serde_json::to_value(message(s, Default::default())).unwrap()
    }

    /// The one mistake this must not make: a zero that was measured and a value
    /// that was not have to look different to a client that reads JSON.
    #[test]
    fn a_measured_zero_is_there_and_a_missing_value_is_not() {
        let v = json(&VmStats {
            memory_assigned_bytes: 1 << 30,
            counters: VmCounters {
                network: Some(NetworkCounters::default()),
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(v["network_rx_bytes"], "0", "{v}");
        assert_eq!(v["memory_assigned_bytes"], "1073741824");
        for absent in ["cpu_usage_nanos", "disk_read_bytes", "start_time"] {
            assert!(v.get(absent).is_none(), "{absent}: {v}");
        }
        let names: Vec<&str> = v["unmeasured"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "start_time",
                "cpu_usage",
                "memory_used",
                "memory_resident",
                "disk_read",
                "disk_write",
                "disk_read_operations",
                "disk_write_operations"
            ]
        );
    }

    #[test]
    fn each_value_lands_in_its_own_field() {
        let m = message(
            &VmStats {
                memory_assigned_bytes: 1,
                started_at_unix: Some(2),
                cpu_usage_usec: Some(3),
                memory_resident_bytes: Some(4),
                counters: VmCounters {
                    pid: Some(1),
                    memory_used_bytes: Some(5),
                    network: Some(NetworkCounters {
                        rx_bytes: 6,
                        tx_bytes: 7,
                    }),
                    disk: Some(DiskCounters {
                        read_bytes: 8,
                        write_bytes: 9,
                        read_operations: 10,
                        write_operations: u64::MAX,
                    }),
                },
            },
            Default::default(),
        );
        assert_eq!(m.start_time.unwrap().seconds, 2);
        assert_eq!(m.cpu_usage_nanos, Some(3000));
        assert_eq!(
            (m.memory_assigned_bytes, m.memory_resident_bytes),
            (1, Some(4))
        );
        assert_eq!(m.memory_used_bytes, Some(5));
        assert_eq!((m.network_rx_bytes, m.network_tx_bytes), (Some(6), Some(7)));
        assert_eq!((m.disk_read_bytes, m.disk_write_bytes), (Some(8), Some(9)));
        assert_eq!(m.disk_read_operations, Some(10));
        assert_eq!(m.disk_write_operations, Some(i64::MAX));
        assert!(m.unmeasured.is_empty(), "{:?}", m.unmeasured);
    }
}
