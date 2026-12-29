//! The stack context's pure model (ADR-0040 A4): the manifest Kinds and their
//! schema (`kinds`), the condition vocabulary (`condition`), Compose interpolation
//! (`interpolate`), the plugin documents (`plugin`) and what `compose up` does with a container that already
//! exists (`recreate`). Types and rules, no I/O — the reconcile use case and
//! the revision store that drive them are in `super::app`.

pub mod condition;
pub mod interpolate;
pub mod kinds;
pub mod plugin;
pub mod recreate;
