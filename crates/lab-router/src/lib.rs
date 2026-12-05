//! `lab-router` -- routing policies for routerlab, modelled on NVIDIA
//! Dynamo's router. See `README.md` in this crate for a guided tour.
//!
//! Module map:
//!
//! * [`policies`] -- `round-robin`, `random`, `least-loaded`, `p2c`,
//!   `session-affinity`, `template` (the one to copy).
//! * [`kv`] -- Dynamo's KV-aware router (`kv`) and `kv-plus`, assembled from:
//!   * [`indexer`] -- which worker caches which prefix (radix tree from KV
//!     events, or TTL predictions without events);
//!   * [`ledger`] -- what this router has in flight where;
//!   * [`kv::cost`] -- the cost function;
//!   * [`selector`] -- argmin or softmax sampling.
//! * Shared plumbing: [`eligibility`] (who may serve a stage), [`params`]
//!   (knobs), [`explain`] (the dashboard's "why" table), [`rng`]
//!   (deterministic randomness).
//! * [`testkit`] -- hand-built clusters to test any router without the engine.

pub mod eligibility;
pub mod explain;
pub mod indexer;
pub mod kv;
pub mod ledger;
pub mod params;
pub mod policies;
pub mod rng;
pub mod selector;
pub mod testkit;

#[cfg(test)]
mod tests;

use lab_types::{Router, RouterConfig, RouterDescriptor};
use policies::*;

/// Every policy this crate offers, in the order the dashboard lists them.
pub fn descriptors() -> Vec<RouterDescriptor> {
    vec![
        round_robin::descriptor(),
        random::descriptor(),
        least_loaded::descriptor(),
        p2c::descriptor(),
        session_affinity::descriptor(),
        kv::descriptor(false),
        kv::descriptor(true),
        template::descriptor(),
    ]
}

/// Build the policy `config.kind`, seeded with `config.seed`, with
/// `config.params` applied over the defaults. Unknown kinds, unknown
/// parameter names and out-of-range values are errors.
pub fn build_router(config: &RouterConfig) -> Result<Box<dyn Router>, String> {
    let seed = config.seed;
    let mut router: Box<dyn Router> = match config.kind.as_str() {
        "round-robin" => Box::new(round_robin::RoundRobin::new()),
        "random" => Box::new(random::Random::new(seed)),
        "least-loaded" => Box::new(least_loaded::LeastLoaded::new(seed)),
        "p2c" => Box::new(p2c::P2c::new(seed)),
        "session-affinity" => Box::new(session_affinity::SessionAffinity::new(seed)),
        "kv" => Box::new(kv::KvRouter::new(false, seed)),
        "kv-plus" => Box::new(kv::KvRouter::new(true, seed)),
        "template" => Box::new(template::Template::new()),
        other => {
            let known: Vec<String> = descriptors().into_iter().map(|d| d.kind).collect();
            return Err(format!("unknown router kind `{other}` (known: {})", known.join(", ")));
        }
    };
    for (name, &value) in &config.params {
        router.set_param(name, value).map_err(|e| format!("router `{}`: {e}", config.kind))?;
    }
    Ok(router)
}
