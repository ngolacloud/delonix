//! A container's health check as a value: what `--health-*`, a compose
//! `healthcheck:` and a Pod member's `readinessProbe` all become.
//!
//! Pure value types, lifted out of `app/record` so a domain module (the Pod's
//! translation) can build one without depending on the app layer.

use serde::{Deserialize, Serialize};

/// A container's continuous health check — the `--health-*` family.
///
/// Docker's semantics, deliberately, down to the defaults: the probe runs every
/// `interval`, a run that exceeds `timeout` counts as a failure, `retries`
/// consecutive failures flip the container to `unhealthy`, and failures during
/// `start_period` do not count (a service that takes 40s to open its port is
/// starting, not broken).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthConfig {
    /// Command line, run with `/bin/sh -c` INSIDE the container. Empty, with
    /// `exec` empty too, means "use the image's `HEALTHCHECK`" — resolved at
    /// monitoring time so a rebuilt image is picked up without recreating the
    /// container.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cmd: String,
    /// An exec-form probe (compose `test: [CMD, prog, …]`), run as this argv
    /// with NO shell: the only form a distroless image, which ships no
    /// `/bin/sh`, can answer. Mutually exclusive with `cmd`. It used to be
    /// shell-quoted into `cmd`, and every probe of a distroless service exited
    /// 127 while the service itself answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exec: Vec<String>,
    /// A native HTTP/TCP probe the ENGINE runs — no `curl`/`wget`/`nc` in the
    /// image required (the distroless case, review 2026-11-04). Set from
    /// `--health-http`/`--health-tcp`; mutually exclusive with `cmd` (and with
    /// the image's `HEALTHCHECK`, which this overrides when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<NetProbe>,
    pub interval_secs: u64,
    pub timeout_secs: u64,
    pub retries: u32,
    pub start_period_secs: u64,
}

/// A native HTTP/TCP health probe run by the engine INSIDE the container's
/// network namespace — it connects to `127.0.0.1:port` there, exactly as a
/// probe that ran inside the container would. This is what lets a distroless
/// image that ships no shell and no tools still be health-checked.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetProbe {
    /// Port to connect to on the container's loopback.
    pub port: u16,
    /// `Some(path)` → HTTP `GET <path>`, healthy on a 2xx/3xx status; `None` → a
    /// bare TCP connect, healthy if the handshake completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_path: Option<String>,
}

impl Default for HealthConfig {
    fn default() -> Self {
        // Docker's own defaults. Matching them matters more than picking
        // "better" numbers: someone porting a compose file gets the cadence
        // their service was tuned for, not ours.
        Self {
            cmd: String::new(),
            exec: Vec::new(),
            net: None,
            interval_secs: 30,
            timeout_secs: 30,
            retries: 3,
            start_period_secs: 0,
        }
    }
}
