//! Identifiers and the simulated clock.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Simulated time in **microseconds** since the start of the run.
pub type SimTime = u64;

pub const US_PER_MS: u64 = 1_000;
pub const US_PER_S: u64 = 1_000_000;

macro_rules! define_id {
    ($(#[$m:meta])* $name:ident, $inner:ty, $prefix:literal) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub $inner);

        impl $name {
            /// Ids are dense (0..n), so they double as vector indices.
            pub fn index(self) -> usize {
                self.0 as usize
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($prefix, "{}"), self.0)
            }
        }
    };
}

define_id!(
    /// A vertex of the network graph: a host (PC with GPU cards) or a switch.
    NodeId, u32, "n"
);
define_id!(
    /// An undirected network link between two nodes.
    LinkId, u32, "l"
);
define_id!(
    /// A worker = one inference engine instance bound to one GPU card.
    WorkerId, u32, "w"
);
define_id!(
    /// One inference request (one conversation turn).
    RequestId, u64, "r"
);
define_id!(
    /// A conversation: a sequence of requests that share a growing prefix.
    SessionId, u64, "s"
);

/// Hash identifying one KV-cache block *in its position in a sequence*
/// (a "sequence hash": it covers the block's tokens and every token before it).
///
/// Serialized as a 16-char hex string because JSON numbers cannot hold a u64.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockHash(pub u64);

impl fmt::Display for BlockHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl Serialize for BlockHash {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{:016x}", self.0))
    }
}

impl<'de> Deserialize<'de> for BlockHash {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        u64::from_str_radix(&s, 16)
            .map(BlockHash)
            .map_err(serde::de::Error::custom)
    }
}
