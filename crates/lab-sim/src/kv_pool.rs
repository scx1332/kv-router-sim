//! A worker's KV-cache memory, in blocks (ARCHITECTURE §4.4).
//!
//! The KV cache is what makes decoding cheap: the attention keys/values of
//! every token already processed are kept in VRAM so each new token only
//! computes its own. Engines (vLLM's "PagedAttention", SGLang's radix cache)
//! manage that memory in fixed-size blocks and keep blocks of *finished*
//! requests around as a **prefix cache**: a new prompt that starts with the
//! same tokens can reuse them and skip that part of the prefill.
//!
//! Every block of the pool is in exactly one state:
//!
//! * **free** -- unused memory;
//! * **reserved** -- allocated to a running sequence but not yet computed
//!   (anonymous: a block cannot be shared before its contents exist);
//! * **pinned** -- computed, keyed by its sequence hash, in use by at least one
//!   running sequence (reference-counted);
//! * **cached** -- computed and keyed but unused; reusable by a later prompt
//!   and evictable, least recently used first.
//!
//! Invariant: `free + reserved + pinned + cached == capacity`.

use crate::sampling::FastMap;
use lab_types::BlockHash;

const NIL: u32 = u32::MAX;

#[derive(Debug, Clone)]
struct Entry {
    hash: BlockHash,
    /// The block before this one in its sequence (None = first block).
    parent: Option<BlockHash>,
    /// Position of the block in its sequence.
    depth: u32,
    /// Running sequences using the block. 0 = cached (in the LRU list).
    refs: u32,
    /// LRU list links (only meaningful when `refs == 0`).
    prev: u32,
    next: u32,
}

/// A run of blocks that `commit` newly inserted: `hashes[start..end]`.
pub(crate) type StoredRun = (usize, usize);

#[derive(Debug, Clone)]
pub(crate) struct KvPool {
    capacity: u32,
    free: u32,
    reserved: u32,
    pinned: u32,
    map: FastMap<BlockHash, u32>,
    entries: Vec<Entry>,
    free_slots: Vec<u32>,
    /// Oldest cached block (evicted first).
    lru_head: u32,
    /// Most recently used cached block.
    lru_tail: u32,
    lru_len: u32,
    /// Bumped whenever memory is released or blocks are stored, so a
    /// head-of-line-blocked queue knows when it is worth retrying.
    version: u64,
}

impl KvPool {
    pub fn new(capacity: u32) -> Self {
        Self {
            capacity,
            free: capacity,
            reserved: 0,
            pinned: 0,
            map: FastMap::default(),
            entries: Vec::new(),
            free_slots: Vec::new(),
            lru_head: NIL,
            lru_tail: NIL,
            lru_len: 0,
            version: 0,
        }
    }

    pub fn capacity(&self) -> u32 {
        self.capacity
    }
    /// Blocks in use by running sequences (pinned + reserved).
    pub fn active_blocks(&self) -> u32 {
        self.pinned + self.reserved
    }
    /// Blocks kept only as reusable cache.
    pub fn cached_blocks(&self) -> u32 {
        self.lru_len
    }
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Length of the longest prefix of `hashes` present (computed) in the pool.
    pub fn prefix_hits(&self, hashes: &[BlockHash]) -> u32 {
        hashes.iter().take_while(|h| self.map.contains_key(h)).count() as u32
    }

    /// Could a sequence pin `hit` (a present prefix) and reserve `new_blocks`
    /// more blocks? Blocks about to be pinned cannot also be evicted.
    pub fn can_allocate(&self, hit: &[BlockHash], new_blocks: u32) -> bool {
        let hit_cached = hit.iter().filter(|h| self.map.get(h).is_some_and(|&i| self.entries[i as usize].refs == 0)).count()
            as u32;
        self.free as u64 + (self.lru_len - hit_cached) as u64 >= new_blocks as u64
    }

    /// Pin the present prefix `hit` and reserve `new_blocks` blocks, evicting
    /// cached blocks (LRU) if free space runs out. Evicted hashes are appended
    /// to `evicted`. Returns false (and changes nothing) if it cannot fit.
    pub fn allocate(&mut self, hit: &[BlockHash], new_blocks: u32, evicted: &mut Vec<BlockHash>) -> bool {
        if !self.can_allocate(hit, new_blocks) {
            return false;
        }
        for h in hit {
            let i = self.map[h];
            self.pin(i);
        }
        let mut need = new_blocks;
        let from_free = need.min(self.free);
        self.free -= from_free;
        need -= from_free;
        while need > 0 {
            let victim = self.lru_head;
            debug_assert_ne!(victim, NIL, "can_allocate guaranteed enough cached blocks");
            if victim == NIL {
                break;
            }
            self.lru_unlink(victim);
            let hash = self.entries[victim as usize].hash;
            self.map.remove(&hash);
            self.free_slots.push(victim);
            evicted.push(hash);
            need -= 1;
        }
        self.reserved += new_blocks - need;
        true
    }

    /// The reserved blocks of a sequence have been computed: they now hold
    /// `hashes[from..to]` (whose chain starts at `hashes[0]`). Each becomes a
    /// pinned, shareable block. If a block with the same hash already exists
    /// (an identical prompt computed it concurrently), the sequence shares
    /// that one and gives its own reserved block back. Newly inserted runs
    /// are appended to `stored` (for `KvEvent::Stored`).
    pub fn commit(&mut self, hashes: &[BlockHash], from: usize, to: usize, stored: &mut Vec<StoredRun>) {
        let mut run_start: Option<usize> = None;
        for (pos, &h) in hashes.iter().enumerate().take(to).skip(from) {
            // One reserved block is consumed per committed hash.
            debug_assert!(self.reserved > 0, "commit without a reservation");
            self.reserved = self.reserved.saturating_sub(1);
            if let Some(&i) = self.map.get(&h) {
                self.pin(i);
                self.free += 1;
                if let Some(s) = run_start.take() {
                    stored.push((s, pos));
                }
            } else {
                let entry = Entry {
                    hash: h,
                    parent: if pos == 0 { None } else { Some(hashes[pos - 1]) },
                    depth: pos as u32,
                    refs: 1,
                    prev: NIL,
                    next: NIL,
                };
                let i = match self.free_slots.pop() {
                    Some(i) => {
                        self.entries[i as usize] = entry;
                        i
                    }
                    None => {
                        self.entries.push(entry);
                        (self.entries.len() - 1) as u32
                    }
                };
                self.map.insert(h, i);
                self.pinned += 1;
                run_start.get_or_insert(pos);
            }
        }
        if let Some(s) = run_start {
            stored.push((s, to));
        }
        self.version += 1;
    }

    /// A sequence is done with its blocks: unpin `pinned` (tail first, so a
    /// prefix stays "more recently used" than its suffix and outlives it) and
    /// free its `reserved` anonymous blocks.
    pub fn release(&mut self, pinned: &[BlockHash], reserved: u32) {
        for h in pinned.iter().rev() {
            if let Some(&i) = self.map.get(h) {
                self.unpin(i);
            } else {
                debug_assert!(false, "released a block that is not in the pool");
            }
        }
        debug_assert!(self.reserved >= reserved);
        let r = reserved.min(self.reserved);
        self.reserved -= r;
        self.free += r;
        self.version += 1;
    }

    /// Forget everything (worker restart).
    pub fn clear(&mut self) {
        let version = self.version + 1;
        *self = Self::new(self.capacity);
        self.version = version;
    }

    /// Every computed block as (depth, parent, hash), parents before children
    /// -- used to prime a freshly swapped-in router.
    pub fn blocks_for_priming(&self) -> Vec<(u32, Option<BlockHash>, BlockHash)> {
        let mut v: Vec<(u32, u32, Option<BlockHash>, BlockHash)> = self
            .map
            .values()
            .map(|&i| {
                let e = &self.entries[i as usize];
                (e.depth, i, e.parent, e.hash)
            })
            .collect();
        v.sort_unstable_by_key(|&(d, i, _, _)| (d, i));
        v.into_iter().map(|(d, _, p, h)| (d, p, h)).collect()
    }

    /// All computed (pinned or cached) block hashes, sorted.
    pub fn computed_hashes(&self) -> Vec<BlockHash> {
        let mut v: Vec<BlockHash> = self.map.keys().copied().collect();
        v.sort_unstable();
        v
    }

    /// Reference count of a block (None if absent). For tests.
    #[cfg(test)]
    pub fn refs(&self, h: BlockHash) -> Option<u32> {
        self.map.get(&h).map(|&i| self.entries[i as usize].refs)
    }

    /// Verify the accounting invariants (tests / debug).
    pub fn check_invariants(&self) -> Result<(), String> {
        let keyed = self.map.len() as u32;
        if self.pinned + self.lru_len != keyed {
            return Err(format!("pinned {} + cached {} != keyed {}", self.pinned, self.lru_len, keyed));
        }
        let total = self.free as u64 + self.reserved as u64 + keyed as u64;
        if total != self.capacity as u64 {
            return Err(format!(
                "free {} + reserved {} + keyed {} != capacity {}",
                self.free, self.reserved, keyed, self.capacity
            ));
        }
        let mut n = 0;
        let mut cur = self.lru_head;
        while cur != NIL {
            if self.entries[cur as usize].refs != 0 {
                return Err("pinned block in the LRU list".into());
            }
            n += 1;
            cur = self.entries[cur as usize].next;
        }
        if n != self.lru_len {
            return Err(format!("LRU list length {n} != {}", self.lru_len));
        }
        Ok(())
    }

    fn pin(&mut self, i: u32) {
        if self.entries[i as usize].refs == 0 {
            self.lru_unlink(i);
            self.pinned += 1;
        }
        self.entries[i as usize].refs += 1;
    }

    fn unpin(&mut self, i: u32) {
        let e = &mut self.entries[i as usize];
        debug_assert!(e.refs > 0);
        if e.refs == 0 {
            return;
        }
        e.refs -= 1;
        if e.refs == 0 {
            self.pinned -= 1;
            self.lru_push_back(i);
        }
    }

    fn lru_unlink(&mut self, i: u32) {
        let (prev, next) = {
            let e = &self.entries[i as usize];
            (e.prev, e.next)
        };
        if prev == NIL {
            self.lru_head = next;
        } else {
            self.entries[prev as usize].next = next;
        }
        if next == NIL {
            self.lru_tail = prev;
        } else {
            self.entries[next as usize].prev = prev;
        }
        let e = &mut self.entries[i as usize];
        e.prev = NIL;
        e.next = NIL;
        self.lru_len -= 1;
    }

    fn lru_push_back(&mut self, i: u32) {
        let tail = self.lru_tail;
        {
            let e = &mut self.entries[i as usize];
            e.prev = tail;
            e.next = NIL;
        }
        if tail == NIL {
            self.lru_head = i;
        } else {
            self.entries[tail as usize].next = i;
        }
        self.lru_tail = i;
        self.lru_len += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sampling::{rng_for, uniform01};
    use rand_core::RngCore;

    fn chain(seed: u64, n: usize) -> Vec<BlockHash> {
        lab_types::kv::compute_block_hashes(&(0..n as u32 * 4).map(|i| i ^ seed as u32).collect::<Vec<_>>(), 4)
    }

    #[test]
    fn prefix_reuse_and_lru() {
        let mut p = KvPool::new(10);
        let a = chain(1, 6);
        let mut ev = Vec::new();
        let mut st = Vec::new();
        assert!(p.allocate(&[], 6, &mut ev));
        p.commit(&a, 0, 6, &mut st);
        assert_eq!(st, vec![(0, 6)]);
        assert_eq!(p.active_blocks(), 6);
        p.release(&a, 0);
        assert_eq!((p.active_blocks(), p.cached_blocks()), (0, 6));
        assert_eq!(p.prefix_hits(&a), 6);
        // A different 8-block sequence needs 4 evictions: the tail of `a` goes first.
        let b = chain(2, 8);
        assert!(p.allocate(&[], 8, &mut ev));
        assert_eq!(ev, vec![a[5], a[4], a[3], a[2]]);
        assert_eq!(p.prefix_hits(&a), 2);
        p.check_invariants().unwrap();
        // Can never fit more than capacity.
        assert!(!p.can_allocate(&[], 11));
        let _ = b;
    }

    #[test]
    fn concurrent_identical_prompts_share_after_compute() {
        let mut p = KvPool::new(10);
        let a = chain(1, 4);
        let (mut ev, mut st) = (Vec::new(), Vec::new());
        // Both admitted before either computed: no hit for the second.
        assert!(p.allocate(&[], 4, &mut ev));
        assert_eq!(p.prefix_hits(&a), 0);
        assert!(p.allocate(&[], 4, &mut ev));
        p.commit(&a, 0, 4, &mut st);
        st.clear();
        p.commit(&a, 0, 4, &mut st);
        assert!(st.is_empty(), "nothing new stored by the duplicate");
        assert_eq!(p.refs(a[0]), Some(2));
        assert_eq!(p.active_blocks(), 4, "duplicate gave its blocks back");
        p.check_invariants().unwrap();
        p.release(&a, 0);
        p.release(&a, 0);
        assert_eq!(p.cached_blocks(), 4);
        p.check_invariants().unwrap();
    }

    /// Random operations: capacity is never exceeded and pinned blocks are
    /// never evicted.
    #[test]
    fn randomized_invariants() {
        let mut rng = rng_for(9, 0, 0);
        let mut p = KvPool::new(64);
        // Live sequences: (chain, pinned_upto, reserved).
        let mut live: Vec<(Vec<BlockHash>, usize, u32)> = Vec::new();
        let chains: Vec<Vec<BlockHash>> = (0..12).map(|s| chain(s, 4 + (s as usize * 3) % 20)).collect();
        for _ in 0..20_000 {
            let r = uniform01(&mut rng);
            if r < 0.45 {
                let c = chains[(rng.next_u32() % chains.len() as u32) as usize].clone();
                let hit = p.prefix_hits(&c) as usize;
                let need = c.len() as u32 - hit as u32 + 1; // +1 partial block
                let mut ev = Vec::new();
                if p.allocate(&c[..hit], need, &mut ev) {
                    for h in &ev {
                        // Evicted blocks must not be pinned by any live sequence.
                        for (lc, upto, _) in &live {
                            assert!(!lc[..*upto].contains(h), "evicted a pinned block");
                        }
                        assert!(!c[..hit].contains(h));
                    }
                    live.push((c, hit, need));
                }
            } else if r < 0.75 && !live.is_empty() {
                let i = (rng.next_u32() % live.len() as u32) as usize;
                let (c, upto, res) = &mut live[i];
                if *upto < c.len() {
                    let to = (*upto + 1 + (rng.next_u32() % 4) as usize).min(c.len());
                    let mut st = Vec::new();
                    p.commit(c, *upto, to, &mut st);
                    *res -= (to - *upto) as u32;
                    *upto = to;
                }
            } else if !live.is_empty() {
                let i = (rng.next_u32() % live.len() as u32) as usize;
                let (c, upto, res) = live.swap_remove(i);
                p.release(&c[..upto], res);
            }
            p.check_invariants().unwrap();
            assert!(p.active_blocks() + p.cached_blocks() <= p.capacity());
            for (c, upto, _) in &live {
                for h in &c[..*upto] {
                    assert!(p.refs(*h).unwrap_or(0) > 0, "pinned block lost");
                }
            }
        }
    }
}
