//! # lab-sim -- the routerlab engine
//!
//! A deterministic discrete-event simulation of a GPU cluster serving an LLM
//! (ARCHITECTURE.md §3-§4): sessions arrive, every turn is routed through a
//! [`Router`](lab_types::Router), travels the simulated network, waits in a
//! worker's queue, is prefilled and decoded by a mock inference engine, and
//! streams its tokens back to the gateway, where latency is measured.
//!
//! Module map:
//!
//! * [`mock_inference`] -- **the "GPU"**: `PerfModel` / `LinearPerfModel`,
//!   the timing functions for encode, prefill and decode. Tweak here.
//! * [`setup`] -- scenario parsing, validation and resolution into a
//!   `ClusterInfo` (`parse_scenario_toml`, `build_cluster`).
//! * `workload` -- session arrivals and synthetic prompts.
//! * `network` -- links, paths and bulk transfers.
//! * `kv_pool` -- a worker's KV-cache memory (prefix cache, LRU eviction).
//! * `worker` -- per-worker state; `engine` -- the event loop, request
//!   lifecycle, worker scheduling and live controls ([`Simulation`]).
//! * `metrics` -- bounded-memory latency histograms.
//!
//! ```no_run
//! # use lab_sim::*;
//! # fn demo(router: Box<dyn lab_types::Router>) -> Result<(), SimError> {
//! let text = std::fs::read_to_string("scenarios/homelab-3pc.toml").unwrap();
//! let scenario = parse_scenario_toml(&text)?;
//! let mut sim = Simulation::new(scenario, router)?;
//! sim.run_until(60 * lab_types::US_PER_S);
//! println!("{:?}", sim.summary());
//! # Ok(()) }
//! ```

mod engine;
mod error;
mod kv_pool;
mod metrics;
pub mod mock_inference;
mod network;
mod request;
mod sampling;
pub mod setup;
mod worker;
mod workload;

pub use engine::{Simulation, MAX_ARRIVAL_SCALE};
pub use error::SimError;
pub use mock_inference::{LinearPerfModel, PerfModel};
pub use setup::{build_cluster, kv_capacity_blocks, parse_scenario_toml, MAX_LATENCY_US};
