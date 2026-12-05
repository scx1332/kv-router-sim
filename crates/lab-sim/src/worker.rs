//! State of one worker (one inference engine on one GPU card).
//!
//! The scheduling logic that drives it lives in `engine/stepping.rs`; this
//! module holds the data and the read-only views built from it.

use crate::kv_pool::KvPool;
use crate::sampling::FastMap;
use lab_types::*;
use std::collections::{BTreeMap, VecDeque};

/// What a sequence in the running batch is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeqState {
    /// `left` prompt tokens still to compute (chunked prefill).
    Prefilling { left: u32 },
    /// Admitted on a decode worker; its prompt KV is still being copied in
    /// from the prefill worker. Holds its batch slot and memory meanwhile.
    AwaitingKv,
    /// Generating one token per engine step.
    Decoding,
    /// Left the batch during this step's bookkeeping (removed afterwards).
    Gone,
}

/// One running sequence.
#[derive(Debug, Clone)]
pub(crate) struct Seq {
    pub req: RequestId,
    pub state: SeqState,
    /// `all_hashes[..pinned]` are pinned in the worker's pool.
    pub pinned: u32,
    /// Anonymous blocks reserved (not yet computed).
    pub reserved: u32,
    /// Images to vision-encode inline with the first prefill chunk (only
    /// when the cluster has no encode workers).
    pub inline_images: u32,
    /// Work assigned to this sequence in the step in progress.
    pub step_prefill: u32,
    pub step_decode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueKind {
    /// Needs its prompt prefilled here.
    Prefill,
    /// Disaggregated hand-off: prompt KV is on a prefill worker; decode here.
    Decode,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Queued {
    pub req: RequestId,
    pub kind: QueueKind,
    pub prompt_tokens: u32,
}

/// LRU cache of image embeddings on an encode worker: an image already
/// encoded recently costs nothing to encode again.
#[derive(Debug, Default)]
pub(crate) struct EmbeddingCache {
    cap: usize,
    clock: u64,
    by_id: FastMap<u64, u64>,
    by_stamp: BTreeMap<u64, u64>,
}

impl EmbeddingCache {
    pub fn new(cap: u32) -> Self {
        Self { cap: cap as usize, ..Default::default() }
    }
    pub fn contains(&self, id: u64) -> bool {
        self.by_id.contains_key(&id)
    }
    pub fn touch(&mut self, id: u64) {
        if self.cap == 0 {
            return;
        }
        self.clock += 1;
        if let Some(old) = self.by_id.insert(id, self.clock) {
            self.by_stamp.remove(&old);
        }
        self.by_stamp.insert(self.clock, id);
        while self.by_id.len() > self.cap {
            if let Some((_, victim)) = self.by_stamp.pop_first() {
                self.by_id.remove(&victim);
            }
        }
    }
    pub fn clear(&mut self) {
        self.by_id.clear();
        self.by_stamp.clear();
    }
}

/// Encode-worker state: a FIFO of image jobs, one at a time.
#[derive(Debug, Default)]
pub(crate) struct EncoderState {
    pub queue: VecDeque<RequestId>,
    /// Request being encoded (None if the GPU is idle, or if the request
    /// died mid-encode -- `busy` then still covers the wasted GPU time).
    pub current: Option<RequestId>,
    pub busy: bool,
    pub cache: EmbeddingCache,
}

#[derive(Debug)]
pub(crate) struct Worker {
    pub id: WorkerId,
    pub name: String,
    pub role: WorkerRole,
    pub node: NodeId,
    pub gpu: GpuSpec,
    pub alive: bool,
    /// Bumped on every kill so stale step-end events are ignored.
    pub epoch: u32,

    pub queue: VecDeque<Queued>,
    /// Running sequences in admission order (chunked prefill serves them
    /// in that order).
    pub batch: Vec<Seq>,
    pub pool: KvPool,
    /// Prompt tokens of queued prefill requests.
    pub queued_prefill_tokens: u64,
    /// Head of the queue could not get memory at this pool version.
    pub blocked: Option<(RequestId, u64)>,
    pub encoder: Option<EncoderState>,

    /// A step (or encode job) is executing until `step_end`.
    pub busy: bool,
    pub wake_pending: bool,
    pub step_end: SimTime,

    pub last_step_us: u64,
    pub last_step_prefill_tokens: u32,
    pub last_step_decode_seqs: u32,

    // Metrics: current interval, last interval, lifetime.
    pub busy_interval_us: u64,
    pub output_tokens_interval: u64,
    pub prefill_tokens_interval: u64,
    pub util: f64,
    pub output_tps: f64,
    pub prefill_tps: f64,
    pub busy_total_us: u64,
    pub completed: u64,
    pub output_tokens_total: u64,
    pub prefill_tokens_total: u64,
    pub cached_tokens_total: u64,
}

impl Worker {
    pub fn new(info: &WorkerInfo, engine: &EngineConfig) -> Self {
        Self {
            id: info.id,
            name: info.name.clone(),
            role: info.role,
            node: info.node,
            gpu: info.gpu.clone(),
            alive: true,
            epoch: 0,
            queue: VecDeque::new(),
            batch: Vec::with_capacity(info.max_batch_size.min(1024) as usize),
            pool: KvPool::new(info.kv_capacity_blocks),
            queued_prefill_tokens: 0,
            blocked: None,
            encoder: (info.role == WorkerRole::Encode)
                .then(|| EncoderState { cache: EmbeddingCache::new(engine.embedding_cache_images), ..Default::default() }),
            busy: false,
            wake_pending: false,
            step_end: 0,
            last_step_us: 0,
            last_step_prefill_tokens: 0,
            last_step_decode_seqs: 0,
            busy_interval_us: 0,
            output_tokens_interval: 0,
            prefill_tokens_interval: 0,
            util: 0.0,
            output_tps: 0.0,
            prefill_tps: 0.0,
            busy_total_us: 0,
            completed: 0,
            output_tokens_total: 0,
            prefill_tokens_total: 0,
            cached_tokens_total: 0,
        }
    }

    /// Requests waiting for admission (or for the encoder).
    pub fn queue_len(&self) -> u32 {
        match &self.encoder {
            Some(e) => e.queue.len() as u32,
            None => self.queue.len() as u32,
        }
    }

    pub fn pending_prefill_tokens(&self) -> u64 {
        let running: u64 = self
            .batch
            .iter()
            .map(|s| match s.state {
                SeqState::Prefilling { left } => left as u64,
                _ => 0,
            })
            .sum();
        self.queued_prefill_tokens + running
    }

    /// (prefilling, decoding, awaiting_kv)
    pub fn phase_counts(&self) -> (u32, u32, u32) {
        let (mut p, mut d, mut a) = (0, 0, 0);
        for s in &self.batch {
            match s.state {
                SeqState::Prefilling { .. } => p += 1,
                SeqState::Decoding => d += 1,
                SeqState::AwaitingKv => a += 1,
                SeqState::Gone => {}
            }
        }
        if let Some(e) = &self.encoder {
            p += e.current.is_some() as u32;
        }
        (p, d, a)
    }

    pub fn running(&self) -> u32 {
        match &self.encoder {
            Some(e) => e.current.is_some() as u32,
            None => self.batch.len() as u32,
        }
    }

    /// Part of the step in progress that lies after `t`.
    pub fn busy_after(&self, t: SimTime) -> u64 {
        if self.busy {
            self.step_end.saturating_sub(t)
        } else {
            0
        }
    }

    pub fn load(&self, now: SimTime) -> WorkerLoad {
        let (_, decoding, _) = self.phase_counts();
        WorkerLoad {
            worker: self.id,
            at_us: now,
            alive: self.alive,
            queued_requests: self.queue_len(),
            pending_prefill_tokens: self.pending_prefill_tokens(),
            running: self.running(),
            decoding,
            kv_active_blocks: self.pool.active_blocks(),
            kv_cached_blocks: self.pool.cached_blocks(),
            kv_capacity_blocks: self.pool.capacity(),
            last_step_us: self.last_step_us,
        }
    }

    pub fn state(&self) -> WorkerState {
        let (prefilling, decoding, awaiting_kv) = self.phase_counts();
        WorkerState {
            id: self.id,
            alive: self.alive,
            queue_len: self.queue_len(),
            pending_prefill_tokens: self.pending_prefill_tokens(),
            prefilling,
            decoding,
            awaiting_kv,
            kv_active_blocks: self.pool.active_blocks(),
            kv_cached_blocks: self.pool.cached_blocks(),
            kv_capacity_blocks: self.pool.capacity(),
            util: self.util,
            last_step_us: self.last_step_us,
            last_step_prefill_tokens: self.last_step_prefill_tokens,
            last_step_decode_seqs: self.last_step_decode_seqs,
            output_tps: self.output_tps,
            prefill_tps: self.prefill_tps,
            completed: self.completed,
            output_tokens_total: self.output_tokens_total,
            prefill_tokens_total: self.prefill_tokens_total,
            cached_tokens_total: self.cached_tokens_total,
        }
    }

    pub fn point(&self) -> WorkerPoint {
        let cap = self.pool.capacity();
        WorkerPoint {
            util: self.util,
            running: self.running(),
            queue_len: self.queue_len(),
            kv_used_frac: if cap > 0 {
                (self.pool.active_blocks() + self.pool.cached_blocks()) as f64 / cap as f64
            } else {
                0.0
            },
            output_tps: self.output_tps,
        }
    }
}
