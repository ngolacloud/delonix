//! The shared model of the engine: what every layer can name without depending on
//! any mechanism (ADR-0040, foundation layer). Pure — no I/O, no process state.

#![forbid(unsafe_code)]

pub use error::{redact_known, Error, ErrorContext, Result};

pub mod app_record;
pub mod codes;
pub mod config;
pub mod dash;
pub mod error;
pub mod exitcode;
pub mod names;
pub mod node_meta;
pub mod ports;
pub mod provider;
pub mod records;
pub mod secret;
pub mod typestate;
pub mod versioning;
