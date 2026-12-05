//! The engine's error type.

use lab_types::{LinkId, WorkerId};
use std::fmt;

/// Everything that can go wrong when loading a scenario or poking a running
/// simulation. Routing mistakes are *not* errors: they fail the request (and
/// show up in its `RequestRecord`), because the engine must keep running
/// whatever the router does.
#[derive(Debug, Clone, PartialEq)]
pub enum SimError {
    /// The scenario text is not valid TOML / does not match the schema.
    Parse(String),
    /// The scenario parsed but describes an impossible cluster or workload.
    /// The message lists every problem found, one per line.
    Invalid(String),
    UnknownWorker(WorkerId),
    UnknownLink(LinkId),
    /// A live command had an out-of-range argument.
    InvalidArgument(String),
}

impl fmt::Display for SimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SimError::Parse(m) => write!(f, "scenario does not parse: {m}"),
            SimError::Invalid(m) => write!(f, "invalid scenario:\n{m}"),
            SimError::UnknownWorker(w) => write!(f, "unknown worker {w}"),
            SimError::UnknownLink(l) => write!(f, "unknown link {l}"),
            SimError::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
        }
    }
}

impl std::error::Error for SimError {}
