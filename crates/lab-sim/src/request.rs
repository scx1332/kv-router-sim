//! Engine-side state of in-flight requests.

use lab_types::*;
use std::collections::VecDeque;
use std::sync::Arc;

/// KV blocks a prefill-only worker keeps pinned for a request after its
/// prefill finished, until the decode worker has pulled them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Handoff {
    pub worker: WorkerId,
    /// `all_hashes[..pinned]` are pinned on `worker`.
    pub pinned: u32,
    /// Anonymous (partial-block) reservation.
    pub reserved: u32,
}

/// One request (= one conversation turn) while it is in flight.
#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub id: RequestId,
    pub session: SessionId,
    pub class: u32,
    pub turn: u32,
    pub prompt_tokens: u32,
    /// Ground truth answer length; the router never sees it.
    pub output_tokens: u32,
    pub prompt_hashes: Arc<[BlockHash]>,
    /// Hashes of the full blocks of prompt + answer (`prompt_hashes` is a
    /// prefix of it).
    pub all_hashes: Arc<[BlockHash]>,
    pub image_ids: Arc<[u64]>,
    /// Token offset of the first image in the prompt.
    pub images_start: u32,
    pub think_time_us: u64,

    pub phase: RequestPhase,
    pub phase_since: SimTime,
    pub encode_worker: Option<WorkerId>,
    pub prefill_worker: Option<WorkerId>,
    pub decode_worker: Option<WorkerId>,
    pub cached_tokens: Option<u32>,
    pub prefilled_tokens: u32,
    /// Tokens emitted by the worker so far.
    pub generated: u32,
    pub timeline: Timeline,
    pub kv_transfer_bytes: u64,

    /// Gateway time at which the latest token is observed.
    pub last_obs_us: SimTime,
    pub itl_sum_us: u64,
    pub itl_max_us: u64,
    pub itl_count: u32,

    // --- where the request physically is (used for cleanup on failure) ---
    /// The worker whose queue/batch holds the request, or that it is on its
    /// way to (control message or bulk transfer in flight).
    pub at_worker: Option<WorkerId>,
    /// A prefill-only worker still pinning the request's prompt KV.
    pub handoff: Option<Handoff>,
    /// Encode worker holding the request's embeddings until they are sent.
    pub embed_src: Option<WorkerId>,
    /// Bulk transfer in flight for this request.
    pub transfer: Option<u64>,
    /// When the gateway's control message reaches the prefill worker (the
    /// request may not join the queue before both it and the embeddings
    /// have arrived).
    pub ctrl_ready_us: SimTime,
    /// The router assigned at least one stage (so it is tracking the request).
    pub routed: bool,
}

impl Request {
    pub fn set_phase(&mut self, phase: RequestPhase, now: SimTime) {
        if self.phase != phase {
            self.phase = phase;
            self.phase_since = now;
        }
    }

    /// Does the request currently depend on worker `w` (so that `w` dying
    /// must fail it)?
    pub fn involves(&self, w: WorkerId) -> bool {
        self.at_worker == Some(w) || self.embed_src == Some(w) || self.handoff.is_some_and(|h| h.worker == w)
    }

    pub fn brief(&self, class: &str) -> RequestBrief {
        RequestBrief {
            id: self.id,
            session: self.session,
            class: class.to_string(),
            turn: self.turn,
            phase: self.phase,
            phase_since_us: self.phase_since,
            arrival_us: self.timeline.arrival_us,
            encode_worker: self.encode_worker,
            prefill_worker: self.prefill_worker,
            decode_worker: self.decode_worker,
            prompt_tokens: self.prompt_tokens,
            cached_tokens: self.cached_tokens,
            prefilled_tokens: self.prefilled_tokens,
            output_tokens: self.output_tokens,
            generated_tokens: self.generated,
            first_token_us: self.timeline.first_token_us,
        }
    }
}

/// In-flight requests by id. Ids are allocated sequentially and requests
/// finish roughly in order, so a deque with a moving base gives O(1) lookup
/// and oldest-first iteration.
#[derive(Debug, Default)]
pub(crate) struct RequestSlab {
    base: u64,
    slots: VecDeque<Option<Box<Request>>>,
    live: usize,
}

impl RequestSlab {
    /// The id the next inserted request must have.
    pub fn next_id(&self) -> RequestId {
        RequestId(self.base + self.slots.len() as u64)
    }

    pub fn insert(&mut self, r: Box<Request>) {
        debug_assert_eq!(r.id, self.next_id());
        self.slots.push_back(Some(r));
        self.live += 1;
    }

    pub fn get(&self, id: RequestId) -> Option<&Request> {
        let i = id.0.checked_sub(self.base)? as usize;
        self.slots.get(i)?.as_deref()
    }

    pub fn get_mut(&mut self, id: RequestId) -> Option<&mut Request> {
        let i = id.0.checked_sub(self.base)? as usize;
        self.slots.get_mut(i)?.as_deref_mut()
    }

    pub fn remove(&mut self, id: RequestId) -> Option<Box<Request>> {
        let i = id.0.checked_sub(self.base)? as usize;
        let r = self.slots.get_mut(i)?.take()?;
        self.live -= 1;
        while matches!(self.slots.front(), Some(None)) {
            self.slots.pop_front();
            self.base += 1;
        }
        Some(r)
    }

    pub fn len(&self) -> usize {
        self.live
    }

    /// Oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &Request> {
        self.slots.iter().filter_map(|s| s.as_deref())
    }
}
