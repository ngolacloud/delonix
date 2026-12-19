//! `delonix-mgmt` — the LOCAL management API (HTTP+JSON on a unix socket, the
//! calling uid only). `delonix serve api` runs this binary.
//!
//! `--addr` beats `DELONIX_API_ADDR`, which beats `unix:///run/delonix-mgmt.sock`.
//! The state root is `DELONIX_ROOT` (set by `delonix`), else `/var/lib/delonix`.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use delonix_engine::Engine;
use delonix_model::dash::DashSummary;
use delonix_model::Error as EngineError;
use delonix_telemetry::workload::WorkloadSeries;
use serde_json::Value;

/// The composed engine, handed to the management API as its [`delonix_mgmt::EngineOps`]
/// port (ADR-0040 A5). The bin is the one place that names `delonix-engine`; the
/// server receives the engine already mounted and never learns what composes it,
/// so no `interface -> adapter` edge survives. A value typed only inside an
/// adapter is serialized here, so the port speaks the `serde_json::Value`s the
/// server serves; native errors map to the shared engine error the interface
/// already understands. (VMs reach the engine through this port too, for the
/// resource summary — the server no longer holds a standalone `VmView`.)
struct EnginePorts(Engine);

impl delonix_mgmt::EngineOps for EnginePorts {
    fn list_images(&self) -> Result<Value, EngineError> {
        self.0
            .images()
            .list()
            .map(|imgs| serde_json::to_value(imgs).unwrap_or(Value::Null))
    }

    fn remove_image(&self, reference: &str) -> Result<String, EngineError> {
        self.0.images().remove(reference)
    }

    fn image_sbom(&self, reference: &str) -> Result<Value, EngineError> {
        self.0.images().sbom(reference)
    }

    fn dash_summary(&self, include_network: bool, include_storage: bool) -> DashSummary {
        self.0.dash_summary(include_network, include_storage)
    }

    fn container_net(&self) -> HashMap<String, (u64, u64)> {
        self.0.container_net()
    }

    fn vm_net(&self) -> HashMap<String, (u64, u64)> {
        self.0.vm_net()
    }

    fn workload_series(&self) -> Vec<WorkloadSeries> {
        self.0.workload_series()
    }

    fn list_volumes(&self) -> Result<Value, EngineError> {
        self.0
            .volumes()
            .list()
            .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
    }

    fn get_volume(&self, name: &str) -> Result<Value, EngineError> {
        self.0
            .volumes()
            .inspect(name)
            .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
    }

    fn create_volume(
        &self,
        name: &str,
        driver: &str,
        device: Option<String>,
        options: Option<String>,
    ) -> Result<Value, EngineError> {
        self.0
            .volumes()
            .create_with(name, driver, device, options)
            .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
    }

    fn remove_volume(&self, name: &str) -> Result<(), EngineError> {
        self.0.volumes().remove(name)
    }

    fn list_containers(&self) -> Result<Vec<delonix_compute::Container>, EngineError> {
        self.0.containers().list()
    }

    fn get_container(&self, id: &str) -> Result<delonix_compute::Container, EngineError> {
        self.0.containers().load(id)
    }

    fn record_published_port(&self, ip: &str, spec: &str) -> Result<(), EngineError> {
        self.0.containers().record_published_port(ip, spec)
    }

    fn forget_published_port(
        &self,
        ip: Option<&str>,
        spec_or_port: &str,
    ) -> Result<(), EngineError> {
        self.0.containers().forget_published_port(ip, spec_or_port)
    }

    fn dhcp_ip(&self, net: &str, mac: &str) -> Option<String> {
        self.0.networks().dhcp_ip_for_mac(net, mac)
    }
    fn dhcp_ip6(&self, net: &str, mac: &str) -> Option<String> {
        self.0.networks().dhcp_ip6_for_mac(net, mac)
    }
    fn container_ip(&self, id: &str) -> String {
        self.0.networks().container_ip(id)
    }
    fn network_list(&self) -> Value {
        serde_json::to_value(self.0.networks().network_list()).unwrap_or(Value::Null)
    }
    fn network_get(&self, name: &str) -> Option<Value> {
        self.0
            .networks()
            .network_get(name)
            .map(|d| serde_json::to_value(d).unwrap_or(Value::Null))
    }
    fn network_status(&self) -> Value {
        serde_json::to_value(self.0.networks().status()).unwrap_or(Value::Null)
    }
    fn valid_container_ip(&self, ip: &str) -> bool {
        self.0.networks().valid_container_ip(ip)
    }
    fn set_net_rate(&self, id: &str, rate_bit: u64, burst_bytes: u64) -> Result<(), EngineError> {
        self.0.networks().set_net_rate(id, rate_bit, burst_bytes)
    }
    fn publish_port(&self, container_ip: &str, spec: &str) -> Result<(), EngineError> {
        self.0.networks().publish_port(container_ip, spec)
    }
    fn unpublish_port(&self, host_port: &str) {
        self.0.networks().unpublish_port(host_port)
    }
}

/// The `--version` line: binary name and the crate version, nothing else.
fn version_line() -> String {
    format!("delonix-mgmt {}", env!("CARGO_PKG_VERSION"))
}

/// True when the first argument asks for the version. Answered before any
/// effect, including the dispatch version handshake.
fn wants_version(args: &[String]) -> bool {
    matches!(args.first().map(String::as_str), Some("--version" | "-V"))
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    delonix_host::dispatch::check_version("delonix-mgmt", env!("CARGO_PKG_VERSION"))?;
    let mut addr = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--addr" {
            addr = Some(it.next().cloned().ok_or("--addr needs a value")?);
        } else if let Some(v) = a.strip_prefix("--addr=") {
            addr = Some(v.to_string());
        } else {
            return Err(format!("unknown argument: {a}"));
        }
    }
    let addr = addr
        .or_else(|| std::env::var("DELONIX_API_ADDR").ok())
        .unwrap_or_else(|| "unix:///run/delonix-mgmt.sock".to_string());
    let base = std::env::var_os("DELONIX_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/delonix"));
    let engine = Engine::mount(base.clone()).map_err(|e| format!("mount engine: {e}"))?;
    let engine_ops: Arc<dyn delonix_mgmt::EngineOps> = Arc::new(EnginePorts(engine));
    delonix_mgmt::serve_blocking(base, engine_ops, &addr).map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    // `--version` must not initialise telemetry (no exporter, no side effects).
    if wants_version(&std::env::args().skip(1).collect::<Vec<_>>()) {
        println!("{}", version_line());
        return ExitCode::SUCCESS;
    }
    delonix_telemetry::telemetry::init();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("delonix-mgmt: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn version_flags_are_recognised() {
        assert!(wants_version(&args(&["--version"])));
        assert!(wants_version(&args(&["-V"])));
        assert!(!wants_version(&args(&[])));
        assert!(!wants_version(&args(&["--addr", "--version"])));
    }

    #[test]
    fn version_line_carries_the_crate_version() {
        assert_eq!(
            version_line(),
            format!("delonix-mgmt {}", env!("CARGO_PKG_VERSION"))
        );
    }
}
