//! A published Delonix release: finding it, proving it, and putting it in place
//! of the installed one (ADR-0119 D1).
//!
//! Shared by the engine on Linux and by the client on macOS and Windows, so the
//! rule for what may be installed is written once:
//!
//! * [`version`] — which release, and whether it is newer;
//! * [`release`] — nothing is used before `SHA256SUMS` carries a signature of the
//!   release key, that signature names THIS version, and the file matches it;
//! * [`install`] — the swap is a rename, and the files it replaced are kept.

#![forbid(unsafe_code)]

mod error;
pub mod install;
pub mod release;
pub mod version;

pub use error::Error;
pub use install::Installation;
pub use release::{Release, Source};
pub use version::Version;

pub(crate) type Result<T> = std::result::Result<T, Error>;
