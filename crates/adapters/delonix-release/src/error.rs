//! What goes wrong with a release, in this crate's own words (ADR-0043 D4).

/// Converted into the shared class, with its number, at the edge.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0:?} is not a release version (e.g. v0.3.0)")]
    NotAVersion(String),
    /// It cannot be proved to be ours, so it was not used.
    #[error("{0}; nothing was changed")]
    Unverified(String),
    #[error("{0}")]
    Unreachable(String),
    #[error("file {asset} in release {version}")]
    NoSuchFile {
        asset: String,
        version: crate::Version,
    },
    /// This installation is not ours to change.
    #[error("{0}")]
    NotOurs(String),
    #[error("{0}")]
    NotWritable(String),
    /// Put in place, and taken back.
    #[error("the new version was not kept: {0}")]
    Undone(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<Error> for delonix_model::Error {
    fn from(e: Error) -> Self {
        type Shared = delonix_model::Error;
        let text = e.to_string();
        match e {
            Error::NotAVersion(_) => Shared::Invalid(text),
            Error::Unverified(_) => Shared::coded(1905, Shared::Invalid(text)),
            Error::Unreachable(_) => Shared::Unavailable(text),
            Error::NoSuchFile { .. } => Shared::NotFound(text),
            Error::NotOurs(_) => Shared::Conflict(text),
            Error::NotWritable(_) => Shared::PermissionDenied(text),
            Error::Undone(_) => Shared::coded(6901, Shared::Unavailable(text)),
            Error::Io(io) => Shared::Io(io),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_failures_with_a_number_carry_it_out() {
        let n = |e: Error| delonix_model::Error::from(e).number();
        assert_eq!(n(Error::Unverified("x".into())), 1905);
        assert_eq!(n(Error::Undone("x".into())), 6901);
    }
}
