//! The event-driven KV indexer: a prefix tree of KV blocks recording which
//! workers cache which block, built from the workers' `KvEvent`s.
//!
//! # Shape
//!
//! Each node is one KV block, identified by its *sequence hash*; its parent
//! is the block before it; the set of workers caching the block is a bitset.
//! A prompt is a path from a root down the tree, and
//! [`find_matches`](RadixIndexer::find_matches) walks that path, dropping
//! workers as soon as they miss a block: a worker's **overlap** is the depth
//! at which it fell out. Only *leading* blocks count, because an engine can
//! only reuse a cached prefix (block i is useless without blocks 0..i).
//!
//! # Why a flat hash map is nearly the same thing
//!
//! Dynamo's tree is keyed by *local* block hashes (a hash of the block's
//! tokens alone), so the path from the root is what says where a block sits
//! in a sequence -- the tree is essential there. Our events carry *chained*
//! sequence hashes instead: `hash(i) = H(hash(i-1), tokens(i))` already
//! encodes the whole prefix. Two consequences:
//!
//! * A global `HashMap<BlockHash, node>` finds any block in O(1), and
//!   "follow the child with hash h" is just "look up h" (its parent is
//!   necessarily the previous block). So nodes need no child maps -- only a
//!   parent link and a child count -- and `find_matches` is the same loop
//!   either way: one lookup per prompt block until every worker has missed.
//! * Indeed a flat `HashMap<BlockHash, workers>` with no parent links at all
//!   would answer `find_matches` identically.
//!
//! What the tree structure still buys:
//!
//! * **Clean-up of internal nodes.** A block evicted from every worker can
//!   only be freed once nothing below it remains; the child count makes that
//!   an O(1) check, and freeing cascades up the parent links. This is what
//!   keeps memory bounded when parents and children are evicted in any order.
//! * **Prefix-level questions** for future routers -- "which workers cache
//!   anything under this system prompt?", subtree sizes, eviction of a whole
//!   branch -- are walks over the tree; a flat map cannot answer them.
//! * **A faithful model of Dynamo's design**, which you will need if you
//!   ever index *local* hashes (e.g. to match blocks across different
//!   prefixes, as some multi-tier caches do).
//!
//! # Robustness
//!
//! * `Stored` whose parent is unknown (a hot-swapped router is primed with
//!   every worker's cache, in no particular order): the parent becomes a
//!   *placeholder* node cached by nobody. Matching stops there, which is
//!   correct (no worker is known to have it); if the parent is stored later,
//!   the placeholder simply gains workers and a parent of its own.
//! * `Removed` for blocks never stored, events for unknown workers: ignored.
//! * `Removed` affects exactly the listed blocks. A worker keeps its entries
//!   for descendants of a removed block (the engine will announce their
//!   eviction separately); they cannot inflate its overlap because the walk
//!   stops at the first missing block.

use super::OverlapScores;
use lab_types::{BlockHash, KvEvent, WorkerId};
use rustc_hash::FxHashMap;

/// "No parent" (a root).
const NONE: u32 = u32::MAX;
/// Marks a slot on the free list.
const FREED: u32 = u32::MAX - 1;

#[derive(Debug, Clone, Copy)]
struct Node {
    hash: BlockHash,
    parent: u32,
    children: u32,
}

/// See the module docs.
#[derive(Debug, Clone)]
pub struct RadixIndexer {
    nodes: Vec<Node>,
    free: Vec<u32>,
    by_hash: FxHashMap<BlockHash, u32>,
    n_workers: usize,
    /// u64 words per node in `bits`.
    words: usize,
    /// Worker bitsets, `words` per node, indexed like `nodes`.
    bits: Vec<u64>,
    blocks_per_worker: Vec<u64>,
}

fn words_for(n_workers: usize) -> usize {
    n_workers.div_ceil(64).max(1)
}

impl RadixIndexer {
    pub fn new(n_workers: usize) -> Self {
        Self {
            nodes: Vec::new(),
            free: Vec::new(),
            by_hash: FxHashMap::default(),
            n_workers,
            words: words_for(n_workers),
            bits: Vec::new(),
            blocks_per_worker: vec![0; n_workers],
        }
    }

    /// Adapt to a cluster with `n_workers` workers, keeping what still applies.
    pub fn resize(&mut self, n_workers: usize) {
        for w in n_workers..self.n_workers {
            self.clear_worker(WorkerId(w as u32));
        }
        let words = words_for(n_workers);
        if words != self.words {
            let mut bits = vec![0u64; self.nodes.len() * words];
            let keep = words.min(self.words);
            for i in 0..self.nodes.len() {
                bits[i * words..i * words + keep].copy_from_slice(&self.bits[i * self.words..i * self.words + keep]);
            }
            self.bits = bits;
            self.words = words;
        }
        self.n_workers = n_workers;
        self.blocks_per_worker.resize(n_workers, 0);
    }

    pub fn apply(&mut self, event: &KvEvent) {
        match event {
            KvEvent::Stored { worker, parent, blocks } => self.store(*worker, *parent, blocks),
            KvEvent::Removed { worker, blocks } => self.remove(*worker, blocks),
            KvEvent::Cleared { worker } => self.clear_worker(*worker),
        }
    }

    // ------------------------------------------------------------ queries

    /// Per worker, how many leading blocks of `hashes` it caches.
    pub fn find_matches(&self, hashes: &[BlockHash]) -> OverlapScores {
        let mut scores = vec![0u32; self.n_workers];
        if self.n_workers == 0 {
            return OverlapScores(scores);
        }
        // Workers still matching: everyone, to start with.
        let mut alive: Vec<u64> = (0..self.words)
            .map(|k| {
                let in_word = self.n_workers.saturating_sub(k * 64).min(64);
                if in_word == 64 {
                    u64::MAX
                } else {
                    (1u64 << in_word) - 1
                }
            })
            .collect();
        let mut matched = 0u32;
        for (depth, h) in hashes.iter().enumerate() {
            let Some(&idx) = self.by_hash.get(h) else { break };
            let ws = &self.bits[idx as usize * self.words..(idx as usize + 1) * self.words];
            let mut any = false;
            for k in 0..self.words {
                // Workers that miss this block stop at `depth`.
                let mut dropped = alive[k] & !ws[k];
                while dropped != 0 {
                    let b = dropped.trailing_zeros() as usize;
                    scores[k * 64 + b] = depth as u32;
                    dropped &= dropped - 1;
                }
                alive[k] &= ws[k];
                any |= alive[k] != 0;
            }
            if !any {
                return OverlapScores(scores);
            }
            matched = depth as u32 + 1;
        }
        for (k, &word) in alive.iter().enumerate() {
            let mut rest = word;
            while rest != 0 {
                let b = rest.trailing_zeros() as usize;
                scores[k * 64 + b] = matched;
                rest &= rest - 1;
            }
        }
        OverlapScores(scores)
    }

    /// Distinct blocks in the tree (including placeholders).
    pub fn num_nodes(&self) -> usize {
        self.by_hash.len()
    }

    /// Blocks `worker` is known to cache.
    pub fn blocks_on(&self, worker: WorkerId) -> u64 {
        self.blocks_per_worker.get(worker.index()).copied().unwrap_or(0)
    }

    /// Rough heap footprint (node arena + bitsets + hash map), for sizing.
    pub fn approx_bytes(&self) -> usize {
        self.nodes.capacity() * std::mem::size_of::<Node>()
            + self.bits.capacity() * 8
            + self.free.capacity() * 4
            // hashbrown: key + value + 1 control byte per bucket
            + self.by_hash.capacity() * (std::mem::size_of::<(BlockHash, u32)>() + 1)
            + self.blocks_per_worker.capacity() * 8
    }

    pub fn n_workers(&self) -> usize {
        self.n_workers
    }

    /// Slot of the node for `hash`, if present.
    pub(crate) fn node_of(&self, hash: BlockHash) -> Option<u32> {
        self.by_hash.get(&hash).copied()
    }

    /// Hash of the parent of the node in `slot`, if it has one.
    pub(crate) fn parent_hash(&self, slot: u32) -> Option<BlockHash> {
        let p = self.nodes.get(slot as usize)?.parent;
        (p != NONE && p != FREED).then(|| self.nodes[p as usize].hash)
    }

    // ------------------------------------------------------------ updates

    /// `blocks` (a chain continuing `parent`) are now cached on `worker`.
    pub fn store(&mut self, worker: WorkerId, parent: Option<BlockHash>, blocks: &[BlockHash]) {
        let w = worker.index();
        if w >= self.n_workers {
            return;
        }
        let parent_slot = parent.map(|p| self.slot_or_placeholder(p));
        let mut prev = parent_slot.unwrap_or(NONE);
        for &h in blocks {
            let slot = match self.by_hash.get(&h) {
                Some(&slot) => {
                    self.adopt(slot, prev);
                    slot
                }
                None => self.create(h, prev),
            };
            if !self.has(slot, w) {
                self.set(slot, w, true);
                self.blocks_per_worker[w] += 1;
            }
            prev = slot;
        }
        // A placeholder made for an empty chain would otherwise linger.
        if let Some(p) = parent_slot {
            self.collect(p);
        }
    }

    /// `blocks` were evicted from `worker`.
    pub fn remove(&mut self, worker: WorkerId, blocks: &[BlockHash]) {
        let w = worker.index();
        if w >= self.n_workers {
            return;
        }
        for h in blocks {
            if let Some(&slot) = self.by_hash.get(h) {
                if self.has(slot, w) {
                    self.set(slot, w, false);
                    self.blocks_per_worker[w] -= 1;
                    self.collect(slot);
                }
            }
        }
    }

    /// `worker` lost its whole cache. O(nodes): fine for a rare event.
    pub fn clear_worker(&mut self, worker: WorkerId) {
        let w = worker.index();
        if w >= self.n_workers || self.blocks_per_worker[w] == 0 {
            return;
        }
        let mut touched = Vec::new();
        for slot in 0..self.nodes.len() as u32 {
            if self.nodes[slot as usize].parent != FREED && self.has(slot, w) {
                self.set(slot, w, false);
                touched.push(slot);
            }
        }
        self.blocks_per_worker[w] = 0;
        for slot in touched {
            if self.nodes[slot as usize].parent != FREED {
                self.collect(slot);
            }
        }
    }

    // ----------------------------------------------------------- internals

    fn has(&self, slot: u32, w: usize) -> bool {
        self.bits[slot as usize * self.words + w / 64] & (1u64 << (w % 64)) != 0
    }

    fn set(&mut self, slot: u32, w: usize, on: bool) {
        let word = &mut self.bits[slot as usize * self.words + w / 64];
        if on {
            *word |= 1u64 << (w % 64);
        } else {
            *word &= !(1u64 << (w % 64));
        }
    }

    fn cached_by_anyone(&self, slot: u32) -> bool {
        self.bits[slot as usize * self.words..(slot as usize + 1) * self.words].iter().any(|&x| x != 0)
    }

    fn create(&mut self, hash: BlockHash, parent: u32) -> u32 {
        let node = Node { hash, parent, children: 0 };
        let slot = match self.free.pop() {
            Some(slot) => {
                self.nodes[slot as usize] = node;
                self.bits[slot as usize * self.words..(slot as usize + 1) * self.words].fill(0);
                slot
            }
            None => {
                self.nodes.push(node);
                self.bits.extend(std::iter::repeat_n(0, self.words));
                (self.nodes.len() - 1) as u32
            }
        };
        if parent != NONE {
            self.nodes[parent as usize].children += 1;
        }
        self.by_hash.insert(hash, slot);
        slot
    }

    fn slot_or_placeholder(&mut self, hash: BlockHash) -> u32 {
        match self.by_hash.get(&hash) {
            Some(&slot) => slot,
            None => self.create(hash, NONE),
        }
    }

    /// A node created without a known parent (a placeholder, or the first
    /// block of an orphan chain) learns its parent. Nodes that already have
    /// one keep it: with chained hashes a conflicting parent can only come
    /// from a hash collision or a malformed event. Never creates a cycle.
    fn adopt(&mut self, slot: u32, parent: u32) {
        if parent == NONE || parent == slot || self.nodes[slot as usize].parent != NONE {
            return;
        }
        let mut at = parent;
        while at != NONE {
            if at == slot {
                return; // `slot` is an ancestor of `parent`
            }
            at = self.nodes[at as usize].parent;
        }
        self.nodes[slot as usize].parent = parent;
        self.nodes[parent as usize].children += 1;
    }

    /// Free `slot` if nobody caches it and nothing hangs below it, then try
    /// its parent, and so on up.
    fn collect(&mut self, mut slot: u32) {
        loop {
            let node = self.nodes[slot as usize];
            if node.parent == FREED || node.children > 0 || self.cached_by_anyone(slot) {
                return;
            }
            self.by_hash.remove(&node.hash);
            self.nodes[slot as usize].parent = FREED;
            self.free.push(slot);
            if node.parent == NONE {
                return;
            }
            slot = node.parent;
            self.nodes[slot as usize].children -= 1;
        }
    }

    /// Check every structural invariant (tests).
    #[cfg(test)]
    pub(crate) fn check_invariants(&self) {
        let mut children = vec![0u32; self.nodes.len()];
        let mut per_worker = vec![0u64; self.n_workers];
        let mut live = 0;
        for (slot, n) in self.nodes.iter().enumerate() {
            if n.parent == FREED {
                continue;
            }
            live += 1;
            assert_eq!(self.by_hash.get(&n.hash), Some(&(slot as u32)), "map points at node");
            if n.parent != NONE {
                assert_ne!(self.nodes[n.parent as usize].parent, FREED, "parent is live");
                children[n.parent as usize] += 1;
            }
            assert!(n.children > 0 || self.cached_by_anyone(slot as u32), "garbage node {slot} left behind");
            for (w, count) in per_worker.iter_mut().enumerate() {
                *count += self.has(slot as u32, w) as u64;
            }
        }
        assert_eq!(live, self.by_hash.len());
        for (slot, n) in self.nodes.iter().enumerate() {
            if n.parent != FREED {
                assert_eq!(n.children, children[slot], "child count of {slot}");
            }
        }
        assert_eq!(per_worker, self.blocks_per_worker);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::DetRng;
    use lab_types::kv::compute_block_hashes;
    use std::collections::HashSet;

    fn chain(seed: u64, n_blocks: usize) -> Vec<BlockHash> {
        compute_block_hashes(&crate::testkit::tokens(seed, n_blocks * 4), 4)
    }

    fn w(i: u32) -> WorkerId {
        WorkerId(i)
    }

    #[test]
    fn overlap_counts_leading_blocks_per_worker() {
        let mut t = RadixIndexer::new(3);
        let a = chain(1, 10);
        t.store(w(0), None, &a);
        t.store(w(1), None, &a[..4]);
        assert_eq!(t.find_matches(&a).0, vec![10, 4, 0]);
        assert_eq!(t.find_matches(&a[..2]).0, vec![2, 2, 0]);
        assert_eq!(t.find_matches(&chain(2, 5)).0, vec![0, 0, 0]);
        assert_eq!(t.find_matches(&[]).0, vec![0, 0, 0]);
        t.check_invariants();
    }

    #[test]
    fn chains_continue_from_a_parent() {
        let mut t = RadixIndexer::new(1);
        let a = chain(1, 8);
        t.store(w(0), None, &a[..3]);
        t.store(w(0), Some(a[2]), &a[3..]);
        assert_eq!(t.find_matches(&a).get(w(0)), 8);
        assert_eq!(t.num_nodes(), 8);
        t.check_invariants();
    }

    #[test]
    fn branching_prefixes_share_nodes() {
        let mut t = RadixIndexer::new(2);
        let sys = crate::testkit::tokens(5, 4 * 6);
        let a = compute_block_hashes(&crate::testkit::concat(&[sys.clone(), crate::testkit::tokens(1, 16)]), 4);
        let b = compute_block_hashes(&crate::testkit::concat(&[sys.clone(), crate::testkit::tokens(2, 16)]), 4);
        assert_eq!(a[..6], b[..6]);
        t.store(w(0), None, &a);
        t.store(w(1), None, &b);
        assert_eq!(t.num_nodes(), 6 + 4 + 4);
        assert_eq!(t.find_matches(&a).0, vec![10, 6]);
        assert_eq!(t.find_matches(&b).0, vec![6, 10]);
        // Evict worker 0's private branch: the shared prefix stays.
        t.remove(w(0), &a[6..]);
        assert_eq!(t.num_nodes(), 6 + 4);
        assert_eq!(t.find_matches(&a).0, vec![6, 6]);
        t.check_invariants();
    }

    #[test]
    fn removal_in_any_order_frees_everything() {
        let mut t = RadixIndexer::new(1);
        let a = chain(1, 6);
        t.store(w(0), None, &a);
        // Parent first: it must survive as an internal node until its child goes.
        t.remove(w(0), &[a[2]]);
        assert_eq!(t.find_matches(&a).get(w(0)), 2, "walk stops at the hole");
        assert_eq!(t.num_nodes(), 6);
        t.remove(w(0), &[a[0], a[5], a[1], a[4], a[3]]);
        assert_eq!(t.num_nodes(), 0);
        t.check_invariants();
    }

    #[test]
    fn removing_unknown_blocks_and_workers_is_harmless() {
        let mut t = RadixIndexer::new(2);
        let a = chain(1, 3);
        t.remove(w(0), &a);
        t.store(w(0), None, &a);
        t.remove(w(1), &a); // stored on another worker only
        t.remove(w(9), &a);
        t.store(w(9), None, &a);
        t.clear_worker(w(9));
        assert_eq!(t.find_matches(&a).0, vec![3, 0]);
        t.check_invariants();
    }

    #[test]
    fn clear_drops_one_worker_only() {
        let mut t = RadixIndexer::new(2);
        let a = chain(1, 5);
        let b = chain(2, 5);
        t.store(w(0), None, &a);
        t.store(w(1), None, &a);
        t.store(w(0), None, &b);
        t.clear_worker(w(0));
        assert_eq!(t.find_matches(&a).0, vec![0, 5]);
        assert_eq!(t.num_nodes(), 5, "b's nodes are gone");
        assert_eq!(t.blocks_on(w(0)), 0);
        t.check_invariants();
    }

    #[test]
    fn unknown_parent_becomes_a_placeholder() {
        let mut t = RadixIndexer::new(2);
        let a = chain(1, 6);
        // Priming in arbitrary order: the tail arrives before its parent.
        t.store(w(0), Some(a[2]), &a[3..]);
        assert_eq!(t.find_matches(&a).get(w(0)), 0, "prefix unknown -> no overlap");
        assert_eq!(t.num_nodes(), 4, "placeholder + 3 blocks");
        t.check_invariants();
        t.store(w(0), None, &a[..3]);
        assert_eq!(t.find_matches(&a).get(w(0)), 6);
        assert_eq!(t.num_nodes(), 6);
        t.check_invariants();
        // Placeholder for an empty chain is not kept.
        t.store(w(1), Some(chain(9, 1)[0]), &[]);
        assert_eq!(t.num_nodes(), 6);
        // Self-parent / repeated blocks never create cycles.
        t.store(w(1), Some(a[0]), &[a[0], a[0]]);
        t.check_invariants();
        t.clear_worker(w(0));
        t.clear_worker(w(1));
        assert_eq!(t.num_nodes(), 0);
        t.check_invariants();
    }

    #[test]
    fn more_than_64_workers() {
        let mut t = RadixIndexer::new(10);
        let a = chain(1, 4);
        t.store(w(3), None, &a);
        t.resize(130);
        t.store(w(129), None, &a[..2]);
        t.store(w(64), None, &a);
        let m = t.find_matches(&a);
        assert_eq!((m.get(w(3)), m.get(w(64)), m.get(w(129)), m.get(w(0))), (4, 4, 2, 0));
        t.resize(5);
        assert_eq!(t.find_matches(&a).0, vec![0, 0, 0, 4, 0]);
        t.check_invariants();
    }

    /// The tree must agree with the obvious implementation -- one set of
    /// block hashes per worker -- under random stores, removals and clears.
    #[test]
    fn randomised_against_naive_reference() {
        let n_workers = 5;
        let mut rng = DetRng::new(2024);
        let mut t = RadixIndexer::new(n_workers);
        let mut naive: Vec<HashSet<BlockHash>> = vec![HashSet::new(); n_workers];
        // A small "document pool" so chains share prefixes and branch.
        let roots: Vec<Vec<BlockHash>> = (0..6).map(|s| chain(s, 30)).collect();
        let branch = |rng: &mut DetRng| -> Vec<BlockHash> {
            let root = &roots[rng.below(roots.len() as u64) as usize];
            let cut = rng.below(31) as usize;
            // A chain = a prefix of a shared root + a (possibly empty) tail
            // drawn from a few variants, so tails also collide sometimes.
            let tail = crate::testkit::tokens(1000 + rng.below(8), 4 * rng.below(6) as usize);
            let mut out = root[..cut].to_vec();
            out.extend(lab_types::kv::extend_block_hashes(out.last().copied(), &tail, 4));
            out
        };
        for step in 0..4000 {
            let wk = rng.below(n_workers as u64) as usize;
            match rng.below(10) {
                0..=4 => {
                    let c = branch(&mut rng);
                    // Store a suffix of the chain with its parent (or the whole chain).
                    let from = if c.is_empty() { 0 } else { rng.below(c.len() as u64) as usize };
                    let parent = if from == 0 { None } else { Some(c[from - 1]) };
                    t.store(WorkerId(wk as u32), parent, &c[from..]);
                    naive[wk].extend(c[from..].iter().copied());
                }
                5..=8 => {
                    let c = branch(&mut rng);
                    let k = rng.below(c.len() as u64 + 1) as usize;
                    let victims: Vec<BlockHash> = c.iter().rev().take(k).copied().collect();
                    t.remove(WorkerId(wk as u32), &victims);
                    for v in &victims {
                        naive[wk].remove(v);
                    }
                }
                _ => {
                    t.clear_worker(WorkerId(wk as u32));
                    naive[wk].clear();
                }
            }
            if step % 50 == 0 {
                t.check_invariants();
            }
            let q = branch(&mut rng);
            let got = t.find_matches(&q);
            for (wi, set) in naive.iter().enumerate() {
                let want = q.iter().take_while(|h| set.contains(h)).count() as u32;
                assert_eq!(got.0[wi], want, "step {step} worker {wi}");
            }
            for (wi, set) in naive.iter().enumerate() {
                assert_eq!(t.blocks_on(WorkerId(wi as u32)), set.len() as u64);
            }
        }
        for wk in 0..n_workers {
            t.clear_worker(WorkerId(wk as u32));
        }
        assert_eq!(t.num_nodes(), 0, "no leaked nodes");
        t.check_invariants();
    }
}
