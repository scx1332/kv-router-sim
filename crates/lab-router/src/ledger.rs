//! The active-sequences ledger: what this router has sent where, and how
//! much of it is still outstanding.
//!
//! Load reports from workers are stale (published every 100 ms by default)
//! and say nothing about requests still on their way to a worker. A router
//! that only trusted them would send a burst of requests to the same "idle"
//! worker. So, like Dynamo's `ActiveSequences`, the router keeps its own
//! books, updated the instant it decides:
//!
//! | column | charged when | released when |
//! |---|---|---|
//! | `active_requests` | a stage is routed to the worker | that stage is over (see below) or `Finished`/`Failed` |
//! | `prefill_tokens` (prompt tokens still to compute) | `Prefill` routed | `PrefillDone` or `FirstToken` |
//! | pinned blocks (`active_blocks`) | `Prefill` on a decode-capable worker, or `Decode` | `Finished`/`Failed` |
//! | `encode_images` | `Encode` routed | encoding is over (`route(Prefill)` arrives) |
//!
//! A stage is over for its worker when: `Encode` -> the request is routed
//! to `Prefill` (the engine does that when encoding ends); `Prefill` on a
//! prefill-only worker -> `PrefillDone`; everything else -> `Finished`.
//!
//! **Shared prefixes are counted once.** Ten requests with the same
//! 1000-block system prompt on one worker pin 1000 blocks, not 10 000,
//! because the engine shares those KV blocks (reference counting, ARCH §4.4).
//! Dynamo does the same by default ("assume KV reuse"). So each worker keeps
//! a refcount per pinned block hash.
//!
//! **Nothing may leak.** Every entry is released on `Finished`/`Failed`; a
//! request the engine forgets to finish expires after 300 s without news
//! (Dynamo: `DYN_ROUTER_ACTIVE_REQUEST_EXPIRY_SECS`, default 300).

use crate::eligibility::stage_index;
use lab_types::*;
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::sync::Arc;

/// Requests with no lifecycle news for this long are dropped from the books.
pub const ACTIVE_REQUEST_EXPIRY_US: u64 = 300 * US_PER_S;

/// What one routed stage of a request charges its worker.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LegLoad {
    /// Prompt tokens the worker still has to compute (released when
    /// prefill is over).
    pub prefill_tokens: u64,
    /// Pin the prompt's blocks on the worker until the request finishes.
    pub pin_blocks: bool,
    /// Images the worker has to encode.
    pub images: u32,
}

#[derive(Debug, Clone, Copy)]
struct Leg {
    worker: WorkerId,
    load: LegLoad,
}

#[derive(Debug)]
struct Entry {
    touched_at: SimTime,
    hashes: Arc<[BlockHash]>,
    /// The prompt ends in a partial block (it occupies a KV block too, but has
    /// no hash: nothing can share it).
    partial_block: bool,
    legs: [Option<Leg>; 3],
}

/// One worker's column of the books.
#[derive(Debug, Default, Clone)]
struct WorkerBooks {
    active_requests: u32,
    prefill_tokens: u64,
    encode_images: u64,
    /// Refcount per pinned full block.
    pinned: FxHashMap<BlockHash, u32>,
    /// Pinned trailing partial blocks (never shared).
    partial_blocks: u32,
}

impl WorkerBooks {
    fn is_zero(&self) -> bool {
        self.active_requests == 0
            && self.prefill_tokens == 0
            && self.encode_images == 0
            && self.pinned.is_empty()
            && self.partial_blocks == 0
    }

    fn charge(&mut self, leg: &LegLoad, hashes: &[BlockHash], partial: bool) {
        self.active_requests += 1;
        self.prefill_tokens += leg.prefill_tokens;
        self.encode_images += leg.images as u64;
        if leg.pin_blocks {
            for h in hashes {
                *self.pinned.entry(*h).or_insert(0) += 1;
            }
            self.partial_blocks += partial as u32;
        }
    }

    fn release(&mut self, leg: &LegLoad, hashes: &[BlockHash], partial: bool) {
        // Saturating everywhere: the books must never underflow, even if a
        // bug elsewhere released something twice.
        self.active_requests = self.active_requests.saturating_sub(1);
        self.prefill_tokens = self.prefill_tokens.saturating_sub(leg.prefill_tokens);
        self.encode_images = self.encode_images.saturating_sub(leg.images as u64);
        if leg.pin_blocks {
            for h in hashes {
                if let Some(rc) = self.pinned.get_mut(h) {
                    *rc -= 1;
                    if *rc == 0 {
                        self.pinned.remove(h);
                    }
                }
            }
            self.partial_blocks = self.partial_blocks.saturating_sub(partial as u32);
        }
    }
}

/// See the module docs.
#[derive(Debug)]
pub struct ActiveSequences {
    block_size: u32,
    workers: Vec<WorkerBooks>,
    requests: FxHashMap<RequestId, Entry>,
    /// `(touched_at, request)` in time order; stale pairs are skipped lazily.
    expiry: VecDeque<(SimTime, RequestId)>,
    expired_total: u64,
}

impl Default for ActiveSequences {
    fn default() -> Self {
        Self::new(0, 1)
    }
}

impl ActiveSequences {
    pub fn new(n_workers: usize, block_size: u32) -> Self {
        Self {
            block_size: block_size.max(1),
            workers: vec![WorkerBooks::default(); n_workers],
            requests: FxHashMap::default(),
            expiry: VecDeque::new(),
            expired_total: 0,
        }
    }

    /// Re-size for a (possibly changed) cluster, keeping what still applies.
    pub fn resize(&mut self, n_workers: usize, block_size: u32) {
        if block_size.max(1) != self.block_size {
            // Hashes of a different block size mean different blocks.
            *self = Self::new(n_workers, block_size);
            return;
        }
        for w in n_workers..self.workers.len() {
            self.drop_worker(WorkerId(w as u32));
        }
        self.workers.resize(n_workers, WorkerBooks::default());
    }

    // ----------------------------------------------------------- updates

    /// Charge `worker` for `stage` of `req`. Routing the same stage again
    /// replaces the earlier charge.
    pub fn assign(&mut self, now: SimTime, req: &RouteRequest, stage: Stage, worker: WorkerId, load: LegLoad) {
        if worker.index() >= self.workers.len() {
            return;
        }
        let full = req.block_hashes.len() as u64;
        let partial = req.prompt_tokens as u64 > full * self.block_size as u64;
        let entry = self.requests.entry(req.id).or_insert_with(|| Entry {
            touched_at: now,
            hashes: req.block_hashes.clone(),
            partial_block: partial,
            legs: [None; 3],
        });
        let slot = stage_index(stage);
        if let Some(old) = entry.legs[slot].take() {
            if let Some(b) = self.workers.get_mut(old.worker.index()) {
                b.release(&old.load, &entry.hashes, entry.partial_block);
            }
        }
        self.workers[worker.index()].charge(&load, &entry.hashes, entry.partial_block);
        entry.legs[slot] = Some(Leg { worker, load });
        self.touch(now, req.id);
    }

    /// The stage is over: release its charge (no-op if never charged).
    pub fn release_stage(&mut self, now: SimTime, request: RequestId, stage: Stage) {
        let Some(entry) = self.requests.get_mut(&request) else { return };
        if let Some(leg) = entry.legs[stage_index(stage)].take() {
            if let Some(b) = self.workers.get_mut(leg.worker.index()) {
                b.release(&leg.load, &entry.hashes, entry.partial_block);
            }
        }
        if entry.legs.iter().all(Option::is_none) {
            self.requests.remove(&request);
        } else {
            self.touch(now, request);
        }
    }

    /// Prefill is over (first token seen, or the prefill worker reported
    /// done): no worker owes prompt tokens for this request any more.
    pub fn prefill_complete(&mut self, now: SimTime, request: RequestId) {
        let Some(entry) = self.requests.get_mut(&request) else { return };
        for leg in entry.legs.iter_mut().flatten() {
            if let Some(b) = self.workers.get_mut(leg.worker.index()) {
                b.prefill_tokens = b.prefill_tokens.saturating_sub(leg.load.prefill_tokens);
            }
            leg.load.prefill_tokens = 0;
        }
        self.touch(now, request);
    }

    /// The request is gone (finished, failed, rejected, expired): release
    /// everything it holds anywhere.
    pub fn finish(&mut self, request: RequestId) {
        let Some(entry) = self.requests.remove(&request) else { return };
        for leg in entry.legs.iter().flatten() {
            if let Some(b) = self.workers.get_mut(leg.worker.index()) {
                b.release(&leg.load, &entry.hashes, entry.partial_block);
            }
        }
    }

    /// The worker died: forget every charge on it. The engine fails its
    /// requests (we will get `Failed`), but we do not wait for that.
    pub fn drop_worker(&mut self, worker: WorkerId) {
        let Self { workers, requests, .. } = self;
        let Some(books) = workers.get_mut(worker.index()) else { return };
        // Order of visiting entries does not matter: we only clear legs.
        requests.retain(|_, e| {
            for slot in e.legs.iter_mut() {
                if slot.is_some_and(|l| l.worker == worker) {
                    *slot = None;
                }
            }
            e.legs.iter().any(Option::is_some)
        });
        *books = WorkerBooks::default();
    }

    /// Drop requests with no news for `ACTIVE_REQUEST_EXPIRY_US`.
    pub fn expire(&mut self, now: SimTime) {
        while let Some(&(t, id)) = self.expiry.front() {
            if t.saturating_add(ACTIVE_REQUEST_EXPIRY_US) > now {
                break;
            }
            self.expiry.pop_front();
            if self.requests.get(&id).is_some_and(|e| e.touched_at == t) {
                self.finish(id);
                self.expired_total += 1;
            }
        }
    }

    fn touch(&mut self, now: SimTime, request: RequestId) {
        let Some(e) = self.requests.get_mut(&request) else { return };
        e.touched_at = e.touched_at.max(now);
        self.expiry.push_back((e.touched_at, request));
        // Each touch leaves an older pair behind; compact so the queue stays
        // proportional to the live requests rather than to history.
        if self.expiry.len() > 2 * self.requests.len() + 1024 {
            let requests = &self.requests;
            self.expiry.retain(|(t, id)| requests.get(id).is_some_and(|e| e.touched_at == *t));
        }
    }

    // ----------------------------------------------------------- queries

    pub fn active_requests(&self, worker: WorkerId) -> u32 {
        self.workers.get(worker.index()).map_or(0, |b| b.active_requests)
    }

    /// Prompt tokens still owed by `worker`.
    pub fn prefill_tokens(&self, worker: WorkerId) -> u64 {
        self.workers.get(worker.index()).map_or(0, |b| b.prefill_tokens)
    }

    pub fn encode_images(&self, worker: WorkerId) -> u64 {
        self.workers.get(worker.index()).map_or(0, |b| b.encode_images)
    }

    /// Distinct blocks pinned on `worker` (shared prefixes counted once,
    /// plus one block per trailing partial block).
    pub fn active_blocks(&self, worker: WorkerId) -> u64 {
        self.workers.get(worker.index()).map_or(0, |b| b.pinned.len() as u64 + b.partial_blocks as u64)
    }

    /// Leading blocks of `hashes` already pinned on `worker`.
    ///
    /// Binary search is valid because the pinned set is prefix-closed along
    /// any chain: we only ever pin whole chains from block 0, and a sequence
    /// hash at position i pins down the whole prefix before it. So if block i
    /// is pinned, blocks 0..i are too. O(log n) lookups instead of O(n).
    pub fn pinned_prefix(&self, worker: WorkerId, hashes: &[BlockHash]) -> usize {
        let Some(b) = self.workers.get(worker.index()) else { return 0 };
        if b.pinned.is_empty() {
            return 0;
        }
        let (mut lo, mut hi) = (0usize, hashes.len());
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if b.pinned.contains_key(&hashes[mid - 1]) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }

    /// Blocks `req` would add to `worker`'s pinned set if it ran there
    /// (Dynamo: the incoming request's blocks "not already active on this
    /// worker"). Its trailing partial block always counts.
    pub fn incoming_blocks(&self, worker: WorkerId, req: &RouteRequest) -> u64 {
        let full = req.block_hashes.len();
        let partial = req.prompt_tokens as u64 > full as u64 * self.block_size as u64;
        (full - self.pinned_prefix(worker, &req.block_hashes)) as u64 + partial as u64
    }

    /// Requests the books currently track.
    pub fn tracked_requests(&self) -> usize {
        self.requests.len()
    }

    /// Requests dropped by the safety expiry so far.
    pub fn expired_total(&self) -> u64 {
        self.expired_total
    }

    /// Length of the lazy expiry queue (for leak tests).
    pub fn expiry_queue_len(&self) -> usize {
        self.expiry.len()
    }

    /// True when nothing is tracked and every worker's column is zero.
    pub fn is_idle(&self) -> bool {
        self.requests.is_empty() && self.workers.iter().all(WorkerBooks::is_zero)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;

    const BS: u32 = 16;

    fn pin(tokens: u64) -> LegLoad {
        LegLoad { prefill_tokens: tokens, pin_blocks: true, images: 0 }
    }

    #[test]
    fn aggregated_lifecycle() {
        let mut l = ActiveSequences::new(2, BS);
        let r = request(1, &tokens(1, 100), BS); // 6 full blocks + 4-token partial
        let w = WorkerId(1);
        l.assign(0, &r, Stage::Prefill, w, pin(100));
        assert_eq!(l.active_requests(w), 1);
        assert_eq!(l.prefill_tokens(w), 100);
        assert_eq!(l.active_blocks(w), 7);
        l.prefill_complete(10, r.id);
        assert_eq!(l.prefill_tokens(w), 0);
        assert_eq!(l.active_blocks(w), 7, "decode keeps the blocks pinned");
        l.finish(r.id);
        assert!(l.is_idle());
    }

    #[test]
    fn disaggregated_lifecycle_with_encode() {
        let mut l = ActiveSequences::new(3, BS);
        let r = request(1, &tokens(1, 64), BS);
        let (enc, pre, dec) = (WorkerId(0), WorkerId(1), WorkerId(2));
        l.assign(0, &r, Stage::Encode, enc, LegLoad { images: 2, ..Default::default() });
        assert_eq!((l.active_requests(enc), l.encode_images(enc)), (1, 2));
        // Encoding done -> route(Prefill).
        l.release_stage(1, r.id, Stage::Encode);
        l.assign(1, &r, Stage::Prefill, pre, LegLoad { prefill_tokens: 64, ..Default::default() });
        assert_eq!((l.active_requests(enc), l.encode_images(enc)), (0, 0));
        assert_eq!(l.active_blocks(pre), 0, "prefill-only workers do not pin in the ledger");
        // PrefillDone -> route(Decode).
        l.release_stage(2, r.id, Stage::Prefill);
        l.assign(2, &r, Stage::Decode, dec, pin(0));
        assert_eq!(l.active_requests(pre), 0);
        assert_eq!(l.prefill_tokens(pre), 0);
        assert_eq!(l.active_blocks(dec), 4);
        l.prefill_complete(3, r.id);
        l.finish(r.id);
        assert!(l.is_idle());
    }

    #[test]
    fn shared_prefixes_are_counted_once() {
        let mut l = ActiveSequences::new(1, BS);
        let sys = tokens(7, 160); // 10 blocks
        let a = request(1, &concat(&[sys.clone(), tokens(1, 32)]), BS); // 12 blocks
        let b = request(2, &concat(&[sys.clone(), tokens(2, 48)]), BS); // 13 blocks
        let w = WorkerId(0);
        l.assign(0, &a, Stage::Prefill, w, pin(0));
        assert_eq!(l.pinned_prefix(w, &b.block_hashes), 10);
        assert_eq!(l.incoming_blocks(w, &b), 3);
        l.assign(0, &b, Stage::Prefill, w, pin(0));
        assert_eq!(l.active_blocks(w), 10 + 2 + 3);
        l.finish(a.id);
        assert_eq!(l.active_blocks(w), 13);
        l.finish(b.id);
        assert!(l.is_idle());
    }

    #[test]
    fn pinned_prefix_binary_search_matches_linear_scan() {
        let mut l = ActiveSequences::new(1, BS);
        let w = WorkerId(0);
        let base = tokens(3, 16 * 40);
        for (i, len) in [5usize, 17, 31].iter().enumerate() {
            l.assign(0, &request(i as u64, &base[..16 * len], BS), Stage::Prefill, w, pin(0));
        }
        for q in 0..=40usize {
            let r = request(99, &concat(&[base[..16 * q].to_vec(), tokens(9, 32)]), BS);
            let linear = r.block_hashes.iter().take_while(|h| l.workers[0].pinned.contains_key(h)).count();
            assert_eq!(l.pinned_prefix(w, &r.block_hashes), linear, "q={q}");
        }
    }

    #[test]
    fn abnormal_orders_return_to_zero() {
        let mut l = ActiveSequences::new(3, BS);
        let r = request(1, &tokens(1, 100), BS);
        // Finished without FirstToken.
        l.assign(0, &r, Stage::Prefill, WorkerId(0), pin(100));
        l.finish(r.id);
        assert!(l.is_idle());
        // Failed mid-encode / mid-prefill / mid-decode (finish = Failed).
        for stage in [Stage::Encode, Stage::Prefill, Stage::Decode] {
            l.assign(0, &r, stage, WorkerId(1), pin(100));
            l.finish(r.id);
            assert!(l.is_idle(), "{stage:?}");
        }
        // Events for unknown requests / workers.
        l.prefill_complete(0, RequestId(77));
        l.release_stage(0, RequestId(77), Stage::Prefill);
        l.finish(RequestId(77));
        l.drop_worker(WorkerId(99));
        l.assign(0, &r, Stage::Prefill, WorkerId(99), pin(5));
        assert!(l.is_idle());
        // Same stage routed twice: the first charge is replaced.
        l.assign(0, &r, Stage::Prefill, WorkerId(0), pin(100));
        l.assign(0, &r, Stage::Prefill, WorkerId(1), pin(100));
        assert_eq!(l.active_requests(WorkerId(0)), 0);
        assert_eq!(l.active_requests(WorkerId(1)), 1);
        // FirstToken twice, then release twice.
        l.prefill_complete(1, r.id);
        l.prefill_complete(2, r.id);
        l.finish(r.id);
        l.finish(r.id);
        assert!(l.is_idle());
        // Zero full blocks.
        let tiny = request(2, &tokens(2, 5), BS);
        l.assign(0, &tiny, Stage::Prefill, WorkerId(2), pin(5));
        assert_eq!(l.active_blocks(WorkerId(2)), 1);
        assert_eq!(l.incoming_blocks(WorkerId(2), &tiny), 1);
        l.finish(tiny.id);
        assert!(l.is_idle());
    }

    #[test]
    fn worker_death_drops_its_charges_only() {
        let mut l = ActiveSequences::new(3, BS);
        let r = request(1, &tokens(1, 64), BS);
        l.assign(0, &r, Stage::Prefill, WorkerId(0), LegLoad { prefill_tokens: 64, ..Default::default() });
        l.release_stage(0, r.id, Stage::Prefill);
        l.assign(0, &r, Stage::Decode, WorkerId(1), pin(0));
        let r2 = request(2, &tokens(2, 64), BS);
        l.assign(0, &r2, Stage::Prefill, WorkerId(2), pin(64));
        l.drop_worker(WorkerId(1));
        assert_eq!(l.tracked_requests(), 1);
        assert_eq!(l.active_requests(WorkerId(2)), 1);
        // Late Failed for the dropped request is harmless.
        l.finish(r.id);
        l.finish(r2.id);
        assert!(l.is_idle());
    }

    #[test]
    fn requests_without_news_expire() {
        let mut l = ActiveSequences::new(1, BS);
        let a = request(1, &tokens(1, 64), BS);
        let b = request(2, &tokens(2, 64), BS);
        l.assign(0, &a, Stage::Prefill, WorkerId(0), pin(64));
        l.assign(100 * US_PER_S, &b, Stage::Prefill, WorkerId(0), pin(64));
        l.prefill_complete(250 * US_PER_S, a.id); // news for `a` renews its lease
        l.expire(399 * US_PER_S);
        assert_eq!(l.tracked_requests(), 2);
        l.expire(400 * US_PER_S);
        assert_eq!(l.tracked_requests(), 1, "b expired");
        l.expire(550 * US_PER_S);
        assert!(l.is_idle());
        assert_eq!(l.expired_total(), 2);
    }

    #[test]
    fn expiry_queue_stays_bounded() {
        let mut l = ActiveSequences::new(1, BS);
        let r = request(1, &tokens(1, 32), BS);
        for i in 0..100_000u64 {
            let mut r = r.clone();
            r.id = RequestId(i);
            l.assign(i, &r, Stage::Prefill, WorkerId(0), pin(32));
            l.prefill_complete(i, r.id);
            l.finish(r.id);
        }
        assert!(l.is_idle());
        assert!(l.expiry_queue_len() <= 1024 + 2, "{}", l.expiry_queue_len());
    }

    #[test]
    fn resize_drops_vanished_workers() {
        let mut l = ActiveSequences::new(3, BS);
        let r = request(1, &tokens(1, 64), BS);
        l.assign(0, &r, Stage::Prefill, WorkerId(2), pin(64));
        l.resize(2, BS);
        assert!(l.is_idle());
        l.assign(0, &r, Stage::Prefill, WorkerId(1), pin(64));
        l.resize(2, 32); // new block size: start over
        assert!(l.is_idle());
    }
}
