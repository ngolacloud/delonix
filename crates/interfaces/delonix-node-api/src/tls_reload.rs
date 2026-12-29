//! The TLS material a handshake uses: the files as they are at that moment, not
//! as they were when the server started (ADR-0097 decision 5).
//!
//! A control plane keeps a `WatchEvents` stream open to every node, so the
//! process does not go idle and a restart cannot be what brings a new CRL in.
//! Connections already open keep what they were accepted with.

use std::sync::{Arc, Mutex};

use delonix_model::Error;
use tokio_rustls::rustls::ServerConfig;

use crate::{build_server_config, Tls};

pub struct ServerTls {
    state: Mutex<State>,
}

struct State {
    /// What `config` was built from.
    material: Tls,
    config: Arc<ServerConfig>,
    /// The last failure logged: every handshake tries again, and one broken
    /// file must not fill the log.
    failure: Option<String>,
}

impl ServerTls {
    /// The first set has to load: there is no earlier one to fall back to.
    pub(crate) fn new(material: Tls) -> Result<Arc<Self>, Error> {
        let config = build_server_config(&material)?;
        Ok(Arc::new(ServerTls {
            state: Mutex::new(State {
                material,
                config,
                failure: None,
            }),
        }))
    }

    /// [`Self::current`], off the async workers: it reads files.
    pub(crate) async fn for_handshake(self: &Arc<Self>) -> Arc<ServerConfig> {
        let this = Arc::clone(self);
        match tokio::task::spawn_blocking(move || this.current()).await {
            Ok(config) => config,
            Err(_) => Arc::clone(&self.lock().config),
        }
    }

    /// The configuration for a handshake starting now. The files are read and
    /// checked as one set; a set that does not load (a certificate already
    /// replaced and its key not yet) leaves the one in force in place.
    ///
    /// A new set is a new `ServerConfig`, and so an empty session cache: a
    /// revoked client cannot resume a session it opened before.
    pub(crate) fn current(&self) -> Arc<ServerConfig> {
        let mut state = self.lock();
        let Some(files) = state.material.files.clone() else {
            return Arc::clone(&state.config);
        };
        let loaded = files.read().and_then(|new| {
            if same_pem(&new, &state.material) {
                return Ok(None);
            }
            build_server_config(&new).map(|config| Some((new, config)))
        });
        match loaded {
            Ok(None) => state.failure = None,
            Ok(Some((material, config))) => {
                tracing::info!("node API TLS: the files changed, new connections use them");
                *state = State {
                    material,
                    config,
                    failure: None,
                };
            }
            Err(e) => {
                let e = e.to_string();
                if state.failure.as_ref() != Some(&e) {
                    tracing::error!(
                        "node API TLS: the files changed and do not load, so the set in force \
                         stays — a revocation in them is NOT applied: {e}"
                    );
                    state.failure = Some(e);
                }
            }
        }
        Arc::clone(&state.config)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn same_pem(a: &Tls, b: &Tls) -> bool {
    a.cert_pem == b.cert_pem
        && a.key_pem == b.key_pem
        && a.client_ca_pem == b.client_ca_pem
        && a.client_crl_pem == b.client_crl_pem
}
