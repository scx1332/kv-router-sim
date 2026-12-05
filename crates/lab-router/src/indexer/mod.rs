//! The KV indexer: the router's belief about which worker caches which
//! prompt prefix.
//!
//! * [`RadixIndexer`] -- built from the workers' `KvEvent`s (exact, modulo
//!   event delay). Dynamo's default.
//! * [`ApproxIndexer`] -- built from the router's own decisions, forgotten
//!   after a TTL. For deployments that do not publish KV events.
//!
//! Both answer the same question, `find_matches(prompt block hashes)` ->
//! per-worker overlap in leading blocks, so the cost function does not care
//! which one is in use. [`KvIndexer`] switches between them.

mod approx;
mod radix;

pub use approx::ApproxIndexer;
pub use radix::RadixIndexer;

use lab_types::{BlockHash, KvEvent, SimTime, WorkerId};

/// Per-worker overlap (cached leading blocks), indexed by `WorkerId`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OverlapScores(pub Vec<u32>);

impl OverlapScores {
    /// Overlap of `worker` (0 for unknown workers).
    pub fn get(&self, worker: WorkerId) -> u32 {
        self.0.get(worker.index()).copied().unwrap_or(0)
    }

    pub fn as_slice(&self) -> &[u32] {
        &self.0
    }
}

/// Event-driven or approximate indexing, chosen by the `use_kv_events` knob.
#[derive(Debug, Clone)]
pub enum KvIndexer {
    Events(RadixIndexer),
    Approx(ApproxIndexer),
}

impl KvIndexer {
    pub fn new(n_workers: usize, use_events: bool, ttl_us: u64) -> Self {
        if use_events {
            Self::Events(RadixIndexer::new(n_workers))
        } else {
            Self::Approx(ApproxIndexer::new(n_workers, ttl_us))
        }
    }

    pub fn uses_events(&self) -> bool {
        matches!(self, Self::Events(_))
    }

    pub fn find_matches(&self, hashes: &[BlockHash]) -> OverlapScores {
        match self {
            Self::Events(t) => t.find_matches(hashes),
            Self::Approx(a) => a.find_matches(hashes),
        }
    }

    /// A worker's KV event. Ignored in approximate mode: the whole point of
    /// that mode is to work without them.
    pub fn on_kv_event(&mut self, event: &KvEvent) {
        if let Self::Events(t) = self {
            t.apply(event);
        }
    }

    /// The router sent a request with these blocks to `worker`. Only the
    /// approximate indexer learns from this.
    pub fn on_routed(&mut self, now: SimTime, worker: WorkerId, hashes: &[BlockHash]) {
        if let Self::Approx(a) = self {
            a.record(now, worker, hashes);
        }
    }

    pub fn expire(&mut self, now: SimTime) {
        if let Self::Approx(a) = self {
            a.expire(now);
        }
    }

    pub fn set_ttl_us(&mut self, ttl_us: u64) {
        if let Self::Approx(a) = self {
            a.set_ttl_us(ttl_us);
        }
    }

    pub fn clear_worker(&mut self, worker: WorkerId) {
        match self {
            Self::Events(t) => t.clear_worker(worker),
            Self::Approx(a) => a.clear_worker(worker),
        }
    }

    pub fn resize(&mut self, n_workers: usize) {
        match self {
            Self::Events(t) => t.resize(n_workers),
            Self::Approx(a) => a.resize(n_workers),
        }
    }

    /// The underlying tree (for statistics and tests).
    pub fn tree(&self) -> &RadixIndexer {
        match self {
            Self::Events(t) => t,
            Self::Approx(a) => a.tree(),
        }
    }
}
