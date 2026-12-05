//! The approximate KV indexer, for running without KV events (Dynamo:
//! `--no-router-kv-events`, TTL policy).
//!
//! Without events the router cannot *know* what a worker caches, but it can
//! *guess*: a worker that was just sent a prompt will hold that prompt's KV
//! for a while. So every routing decision is recorded as "worker w caches
//! these blocks", and the guess is forgotten `ttl` after the last time the
//! router sent those blocks there (Dynamo's default: 120 s). Predictions go
//! into an ordinary [`RadixIndexer`], so matching is identical to event mode.
//!
//! What it gets wrong, by design: evictions under memory pressure (the guess
//! outlives the real cache), engine-side events like a restart (we only learn
//! of deaths through `WorkerStatus`), and output blocks (we never see them).
//!
//! # Expiry bookkeeping
//!
//! Each worker remembers, per block, when the router last sent it there.
//! Each routing decision also queues `(time, worker, last block)`. When that
//! entry is `ttl` old, we walk from the last block up its parent links and
//! drop every block whose last touch is still that time. The walk stops at the
//! first block touched later: because the router always records whole
//! chains from block 0, a block is touched whenever any of its descendants
//! is, so everything above a refreshed block is refreshed too. One queue
//! entry per decision (not per block) keeps this cheap.

use super::{OverlapScores, RadixIndexer};
use lab_types::{BlockHash, SimTime, WorkerId};
use rustc_hash::FxHashMap;
use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct ApproxIndexer {
    tree: RadixIndexer,
    ttl_us: u64,
    /// Per worker: block -> when the router last sent it there.
    touched: Vec<FxHashMap<BlockHash, SimTime>>,
    /// `(time, worker, last block of the recorded chain)`, in time order.
    queue: VecDeque<(SimTime, WorkerId, BlockHash)>,
}

impl ApproxIndexer {
    pub fn new(n_workers: usize, ttl_us: u64) -> Self {
        Self {
            tree: RadixIndexer::new(n_workers),
            ttl_us,
            touched: vec![FxHashMap::default(); n_workers],
            queue: VecDeque::new(),
        }
    }

    pub fn set_ttl_us(&mut self, ttl_us: u64) {
        self.ttl_us = ttl_us;
    }

    pub fn resize(&mut self, n_workers: usize) {
        self.tree.resize(n_workers);
        self.touched.resize(n_workers, FxHashMap::default());
    }

    pub fn find_matches(&self, hashes: &[BlockHash]) -> OverlapScores {
        self.tree.find_matches(hashes)
    }

    pub fn tree(&self) -> &RadixIndexer {
        &self.tree
    }

    /// The router sent a request with these blocks to `worker`.
    pub fn record(&mut self, now: SimTime, worker: WorkerId, hashes: &[BlockHash]) {
        let Some(last) = hashes.last() else { return };
        let Some(touched) = self.touched.get_mut(worker.index()) else { return };
        for h in hashes {
            touched.insert(*h, now);
        }
        self.tree.store(worker, None, hashes);
        self.queue.push_back((now, worker, *last));
    }

    /// Forget predictions older than the TTL.
    pub fn expire(&mut self, now: SimTime) {
        while let Some(&(t, worker, last)) = self.queue.front() {
            if t.saturating_add(self.ttl_us) > now {
                break;
            }
            self.queue.pop_front();
            self.forget_chain(t, worker, last);
        }
    }

    fn forget_chain(&mut self, t: SimTime, worker: WorkerId, last: BlockHash) {
        let Some(touched) = self.touched.get_mut(worker.index()) else { return };
        let mut at = Some(last);
        while let Some(hash) = at {
            if touched.get(&hash) != Some(&t) {
                break; // refreshed since (or already gone): so is everything above
            }
            touched.remove(&hash);
            // Read the parent before removing: removal may free this node.
            at = self.tree.node_of(hash).and_then(|slot| self.tree.parent_hash(slot));
            self.tree.remove(worker, &[hash]);
        }
    }

    /// The worker died or restarted: its cache is empty.
    pub fn clear_worker(&mut self, worker: WorkerId) {
        self.tree.clear_worker(worker);
        if let Some(t) = self.touched.get_mut(worker.index()) {
            *t = FxHashMap::default();
        }
        // Stale queue entries for this worker find nothing to forget.
    }

    pub fn queue_len(&self) -> usize {
        self.queue.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{concat, tokens};
    use lab_types::kv::compute_block_hashes;
    use lab_types::US_PER_S;

    const TTL: u64 = 120 * US_PER_S;

    fn chain(parts: &[Vec<u32>]) -> Vec<BlockHash> {
        compute_block_hashes(&concat(parts), 4)
    }

    #[test]
    fn predicts_from_routing_and_expires_after_ttl() {
        let mut a = ApproxIndexer::new(2, TTL);
        let c = chain(&[tokens(1, 40)]);
        a.record(0, WorkerId(1), &c);
        assert_eq!(a.find_matches(&c).0, vec![0, 10]);
        a.expire(TTL - 1);
        assert_eq!(a.find_matches(&c).0, vec![0, 10]);
        a.expire(TTL);
        assert_eq!(a.find_matches(&c).0, vec![0, 0]);
        assert_eq!(a.tree().num_nodes(), 0);
    }

    #[test]
    fn refreshing_a_prefix_keeps_it_while_the_tail_expires() {
        let mut a = ApproxIndexer::new(1, TTL);
        let sys = tokens(7, 24); // 6 blocks
        let long = chain(&[sys.clone(), tokens(1, 16)]); // 10 blocks
        let short = chain(std::slice::from_ref(&sys));
        a.record(0, WorkerId(0), &long);
        a.record(60 * US_PER_S, WorkerId(0), &short);
        a.expire(TTL);
        assert_eq!(a.find_matches(&long).0, vec![6], "tail expired, prefix refreshed");
        a.expire(60 * US_PER_S + TTL);
        assert_eq!(a.find_matches(&long).0, vec![0]);
        assert_eq!(a.tree().num_nodes(), 0);
        assert!(a.touched[0].is_empty());
    }

    #[test]
    fn re_routing_the_same_chain_extends_its_life() {
        let mut a = ApproxIndexer::new(1, TTL);
        let c = chain(&[tokens(3, 20)]);
        a.record(0, WorkerId(0), &c);
        a.record(100 * US_PER_S, WorkerId(0), &c);
        a.expire(TTL + 1);
        assert_eq!(a.find_matches(&c).0, vec![5]);
        a.expire(100 * US_PER_S + TTL);
        assert_eq!(a.find_matches(&c).0, vec![0]);
    }

    #[test]
    fn ttl_can_change_live_and_clear_is_safe() {
        let mut a = ApproxIndexer::new(2, TTL);
        let c = chain(&[tokens(3, 20)]);
        a.record(0, WorkerId(0), &c);
        a.record(0, WorkerId(1), &c);
        a.clear_worker(WorkerId(0));
        assert_eq!(a.find_matches(&c).0, vec![0, 5]);
        a.set_ttl_us(10 * US_PER_S);
        a.expire(10 * US_PER_S);
        assert_eq!(a.find_matches(&c).0, vec![0, 0]);
        assert_eq!(a.queue_len(), 0);
        a.record(0, WorkerId(5), &c); // unknown worker
        a.record(0, WorkerId(0), &[]); // zero full blocks
        assert_eq!(a.tree().num_nodes(), 0);
    }

    /// Against the obvious model: per worker, block -> last time routed;
    /// a block is predicted iff `last + ttl > now`.
    #[test]
    fn randomised_against_naive_reference() {
        use crate::rng::DetRng;
        use std::collections::{HashMap, HashSet};
        let n = 4;
        let mut rng = DetRng::new(77);
        let mut ttl = 50u64;
        let mut a = ApproxIndexer::new(n, ttl);
        let mut model: Vec<HashMap<BlockHash, SimTime>> = vec![HashMap::new(); n];
        let roots: Vec<Vec<BlockHash>> = (0..5).map(|s| chain(&[tokens(s, 4 * 20)])).collect();
        let branch = |rng: &mut DetRng| -> Vec<BlockHash> {
            let root = &roots[rng.below(roots.len() as u64) as usize];
            let mut c = root[..rng.below(21) as usize].to_vec();
            let tail = tokens(900 + rng.below(6), 4 * rng.below(5) as usize);
            c.extend(lab_types::kv::extend_block_hashes(c.last().copied(), &tail, 4));
            c
        };
        let mut now = 0u64;
        for step in 0..5000 {
            now += rng.below(6);
            match rng.below(12) {
                0..=7 => {
                    let w = rng.below(n as u64) as usize;
                    let c = branch(&mut rng);
                    a.record(now, WorkerId(w as u32), &c);
                    for h in &c {
                        model[w].insert(*h, now);
                    }
                }
                8 => {
                    let w = rng.below(n as u64) as usize;
                    a.clear_worker(WorkerId(w as u32));
                    model[w].clear();
                }
                9 => {
                    ttl = 10 + rng.below(80);
                    a.set_ttl_us(ttl);
                }
                _ => {}
            }
            a.expire(now);
            for m in model.iter_mut() {
                m.retain(|_, t| *t + ttl > now);
            }
            let q = branch(&mut rng);
            let got = a.find_matches(&q);
            for (w, m) in model.iter().enumerate() {
                let want = q.iter().take_while(|h| m.contains_key(h)).count() as u32;
                assert_eq!(got.0[w], want, "step {step}, worker {w}");
                assert_eq!(a.tree().blocks_on(WorkerId(w as u32)), m.len() as u64, "step {step}");
            }
            let distinct: HashSet<&BlockHash> = model.iter().flat_map(|m| m.keys()).collect();
            assert_eq!(a.tree().num_nodes(), distinct.len(), "step {step}: no leaked nodes");
        }
    }
}
