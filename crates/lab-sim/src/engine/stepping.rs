//! The engine loop of a prefill / decode / aggregated worker
//! (ARCHITECTURE §4.3) -- a simplified vLLM-style scheduler.
//!
//! A worker alternates *steps*; everything changes only at step boundaries:
//!
//! 1. bookkeeping of the step that just ended (prefill progress, emitted
//!    tokens, finished sequences);
//! 2. admission from the queue head while there is a batch slot and KV
//!    memory (strict FIFO: a head that does not fit blocks the queue);
//! 3. building the next step: every decoding sequence gets one token, and
//!    prefilling sequences share `max_prefill_tokens_per_step` prompt tokens
//!    in admission order ("chunked prefill");
//! 4. idling if there is nothing to do, else scheduling the step's end.
//!
//! Because prefill chunks and decode tokens share a step, a long prompt
//! stretches the step -- and therefore the inter-token latency of every
//! sequence decoding on the same card. That interference is the motivation
//! for disaggregated serving (separate prefill and decode workers).

use super::{Ev, GatewayMsg, Simulation};
use crate::network::Purpose;
use crate::request::Handoff;
use crate::worker::{QueueKind, Seq, SeqState};
use lab_types::*;

/// What happened to one sequence in the step that just ended.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Outcome {
    /// `n` prompt tokens computed; `done` = prefill complete.
    Prefilled { n: u32, done: bool },
    /// One output token generated.
    Token,
}

impl Simulation {
    /// Make sure an idle worker looks at its queue. Deferred by a zero-delay
    /// event so that several requests arriving at the same instant are
    /// admitted into the same step.
    pub(super) fn kick(&mut self, w: WorkerId) {
        let wk = &mut self.workers[w.index()];
        if !wk.alive || wk.busy || wk.wake_pending || wk.encoder.is_some() {
            return;
        }
        wk.wake_pending = true;
        self.events.push(self.now, Ev::WorkerWake { worker: w });
    }

    pub(super) fn on_wake(&mut self, w: WorkerId) {
        let wk = &mut self.workers[w.index()];
        wk.wake_pending = false;
        if wk.alive && !wk.busy {
            self.start_step(w);
        }
    }

    pub(super) fn on_step_end(&mut self, w: WorkerId, epoch: u32) {
        let wk = &self.workers[w.index()];
        if wk.epoch != epoch || !wk.alive {
            return; // the worker died during the step
        }
        self.finish_step(w);
        self.start_step(w);
    }

    /// Admit what fits, then launch the next step (or go idle).
    fn start_step(&mut self, w: WorkerId) {
        self.admit(w);
        let now = self.now;
        let engine = &self.scenario.engine;
        let wk = &mut self.workers[w.index()];
        let mut budget = engine.max_prefill_tokens_per_step;
        let (mut prefill, mut decode, mut inline_images) = (0u32, 0u32, 0u32);
        for s in wk.batch.iter_mut() {
            s.step_prefill = 0;
            s.step_decode = false;
            match s.state {
                SeqState::Decoding => {
                    s.step_decode = true;
                    decode += 1;
                }
                SeqState::Prefilling { left } if budget > 0 => {
                    let n = left.min(budget);
                    s.step_prefill = n;
                    budget -= n;
                    prefill += n;
                    inline_images += std::mem::take(&mut s.inline_images);
                }
                _ => {}
            }
        }
        if prefill == 0 && decode == 0 {
            wk.busy = false; // idle until something arrives
            return;
        }
        let model = &self.cluster.model;
        let mut dur = self.perf.step_us(&wk.gpu, model, engine, prefill, decode);
        if inline_images > 0 {
            // No encode workers: the vision encoder runs on this GPU as part
            // of the request's first prefill step.
            dur += self.perf.encode_us(&wk.gpu, model, inline_images);
        }
        let dur = dur.max(1);
        wk.busy = true;
        wk.step_end = now.saturating_add(dur);
        wk.busy_interval_us += dur;
        wk.busy_total_us += dur;
        wk.last_step_us = dur;
        wk.last_step_prefill_tokens = prefill;
        wk.last_step_decode_seqs = decode;
        let epoch = wk.epoch;
        self.events.push(wk.step_end, Ev::StepEnd { worker: w, epoch });
    }

    /// Admission (ARCHITECTURE §4.4): from the queue head, while a batch slot
    /// and KV memory are available.
    fn admit(&mut self, w: WorkerId) {
        let now = self.now;
        let bs = self.scenario.engine.kv_block_size as u64;
        let max_batch = self.scenario.engine.max_batch_size as usize;
        let kv_bytes_per_token = self.cluster.model.kv_bytes_per_token;
        let tokens_per_image = self.cluster.model.vision.as_ref().map(|v| v.tokens_per_image).unwrap_or(0);
        loop {
            let wk = &mut self.workers[w.index()];
            if wk.batch.len() >= max_batch {
                return;
            }
            let Some(&q) = wk.queue.front() else { return };
            if wk.blocked.is_some_and(|(id, v)| id == q.req && v == wk.pool.version()) {
                return; // nothing changed since the head last failed to fit
            }
            let Some(r) = self.requests.get_mut(q.req) else {
                wk.queue.pop_front();
                continue;
            };
            let p = r.prompt_tokens as u64;
            // Memory for the whole sequence is reserved up front (prompt +
            // answer; a prefill-only worker needs the prompt only).
            let tokens = if q.kind == QueueKind::Prefill && !wk.role.can_decode() { p } else { p + r.output_tokens as u64 };
            let total_blocks = tokens.div_ceil(bs) as u32;
            // Prefix-cache lookup: only blocks already *computed* count.
            let hit = wk.pool.prefix_hits(&r.prompt_hashes);
            let new_blocks = total_blocks.saturating_sub(hit);
            let mut evicted = Vec::new();
            if !wk.pool.allocate(&r.prompt_hashes[..hit as usize], new_blocks, &mut evicted) {
                // Head-of-line blocking: wait until memory is released.
                wk.blocked = Some((q.req, wk.pool.version()));
                return;
            }
            wk.blocked = None;
            wk.queue.pop_front();
            let mut seq = Seq {
                req: q.req,
                state: SeqState::AwaitingKv,
                pinned: hit,
                reserved: new_blocks,
                inline_images: 0,
                step_prefill: 0,
                step_decode: false,
            };
            let mut kv_from = None;
            match q.kind {
                QueueKind::Prefill => {
                    wk.queued_prefill_tokens -= q.prompt_tokens as u64;
                    // At least one token is always computed (the engine needs
                    // logits for the last prompt position).
                    let cached = (hit as u64 * bs).min(p.saturating_sub(1)) as u32;
                    seq.state = SeqState::Prefilling { left: r.prompt_tokens - cached };
                    if r.encode_worker.is_none() && !r.image_ids.is_empty() {
                        // Images whose tokens are all inside the cached prefix
                        // need no encoding.
                        seq.inline_images = (0..r.image_ids.len() as u32)
                            .filter(|&i| r.images_start + (i + 1) * tokens_per_image > cached)
                            .count() as u32;
                    }
                    r.cached_tokens = Some(cached);
                    r.set_phase(RequestPhase::Prefilling, now);
                    r.timeline.prefill_start_us = Some(now);
                    wk.cached_tokens_total += cached as u64;
                    self.totals.prompt_tokens += p;
                    self.totals.cached_tokens += cached as u64;
                    self.acc.admitted_prompt_tokens += p;
                    self.acc.admitted_cached_tokens += cached as u64;
                }
                QueueKind::Decode => {
                    // Pull the prompt KV this worker does not already cache.
                    let missing = p - (hit as u64 * bs).min(p);
                    let from = r.handoff.map(|h| h.worker).or(r.prefill_worker).unwrap_or(w);
                    kv_from = Some((from, missing * kv_bytes_per_token));
                    r.set_phase(RequestPhase::KvTransfer, now);
                    r.timeline.transfer_start_us = Some(now);
                }
            }
            wk.batch.push(seq);
            let node = wk.node;
            if !evicted.is_empty() {
                self.publish_kv(KvEvent::Removed { worker: w, blocks: evicted });
            }
            if let Some((from, bytes)) = kv_from {
                let from_node = self.workers[from.index()].node;
                self.start_transfer(q.req, from_node, node, bytes, Purpose::Kv { from, to: w });
            }
        }
    }

    /// Bookkeeping at the end of a step.
    fn finish_step(&mut self, w: WorkerId) {
        let mut outcomes = std::mem::take(&mut self.scratch_outcomes);
        outcomes.clear();
        {
            let wk = &mut self.workers[w.index()];
            wk.busy = false;
            for (i, s) in wk.batch.iter_mut().enumerate() {
                if s.step_prefill > 0 {
                    let n = std::mem::take(&mut s.step_prefill);
                    if let SeqState::Prefilling { left } = s.state {
                        let left = left.saturating_sub(n);
                        s.state = SeqState::Prefilling { left };
                        wk.prefill_tokens_total += n as u64;
                        wk.prefill_tokens_interval += n as u64;
                        outcomes.push((i, Outcome::Prefilled { n, done: left == 0 }));
                    }
                }
                if std::mem::take(&mut s.step_decode) && s.state == SeqState::Decoding {
                    outcomes.push((i, Outcome::Token));
                }
            }
        }
        for &(i, o) in &outcomes {
            match o {
                Outcome::Prefilled { n, done } => {
                    self.acc.prefill_tokens += n as u64;
                    let req = self.workers[w.index()].batch[i].req;
                    if let Some(r) = self.requests.get_mut(req) {
                        r.prefilled_tokens += n;
                    }
                    if done {
                        self.prefill_complete(w, i);
                    }
                }
                Outcome::Token => self.emit_token(w, i),
            }
        }
        self.scratch_outcomes = outcomes;
        self.workers[w.index()].batch.retain(|s| s.state != SeqState::Gone);
    }

    /// The prompt KV of batch entry `i` is fully computed: its blocks become
    /// shareable. An engine that can decode emits the first token now; a
    /// prefill-only engine hands the request off.
    fn prefill_complete(&mut self, w: WorkerId, i: usize) {
        let now = self.now;
        let wk = &mut self.workers[w.index()];
        let seq = &mut wk.batch[i];
        let Some(r) = self.requests.get_mut(seq.req) else { return };
        r.timeline.prefill_end_us = Some(now);
        let all = r.all_hashes.clone();
        let n_prompt = r.prompt_hashes.len();
        let mut runs = std::mem::take(&mut self.scratch_runs);
        runs.clear();
        let from = seq.pinned as usize;
        if n_prompt > from {
            wk.pool.commit(&all, from, n_prompt, &mut runs);
            seq.reserved -= (n_prompt - from) as u32;
            seq.pinned = n_prompt as u32;
        }
        let local_decode = wk.role.can_decode();
        if local_decode {
            seq.state = SeqState::Decoding;
            r.set_phase(RequestPhase::Decoding, now);
        } else {
            // Disaggregated: keep the prompt KV pinned for the decode worker
            // to pull, free the batch slot, and tell the gateway.
            seq.state = SeqState::Gone;
            r.handoff = Some(Handoff { worker: w, pinned: seq.pinned, reserved: seq.reserved });
            r.at_worker = None;
            r.set_phase(RequestPhase::DecodeQueued, now);
            let id = r.id;
            let to_gw = self.cluster.path_latency_us(wk.node, self.cluster.gateway);
            self.events.push(now + to_gw, Ev::AtGateway { req: id, msg: GatewayMsg::PrefillDone });
        }
        self.publish_stored(w, &all, &runs);
        self.scratch_runs = runs;
        if local_decode {
            self.emit_token(w, i);
        }
    }

    /// Batch entry `i` produced a token. It travels to the gateway (path
    /// latency), where TTFT / ITL are measured.
    fn emit_token(&mut self, w: WorkerId, i: usize) {
        let now = self.now;
        let dt = self.scenario.engine.sample_interval_us;
        let wk = &mut self.workers[w.index()];
        let seq = &mut wk.batch[i];
        let Some(r) = self.requests.get_mut(seq.req) else { return };
        let id = r.id;
        let obs = (now + self.cluster.path_latency_us(wk.node, self.cluster.gateway)).max(r.last_obs_us);
        if r.generated == 0 {
            self.events.push(obs, Ev::AtGateway { req: id, msg: GatewayMsg::FirstToken });
        } else {
            let gap = obs - r.last_obs_us;
            self.itl_intervals.record(obs.saturating_sub(1) / dt, gap);
            self.itl_all.record(gap);
            r.itl_sum_us += gap;
            r.itl_max_us = r.itl_max_us.max(gap);
            r.itl_count += 1;
        }
        r.last_obs_us = obs;
        r.generated += 1;
        wk.output_tokens_interval += 1;
        wk.output_tokens_total += 1;
        self.acc.output_tokens += 1;
        self.totals.output_tokens += 1;
        if r.generated < r.output_tokens {
            return;
        }
        // Done at the worker: the answer's KV blocks become shareable (the
        // next turn re-sends this answer), then all memory is released.
        let all = r.all_hashes.clone();
        r.at_worker = None;
        let mut runs = std::mem::take(&mut self.scratch_runs);
        runs.clear();
        let from = seq.pinned as usize;
        if all.len() > from {
            wk.pool.commit(&all, from, all.len(), &mut runs);
            seq.reserved -= (all.len() - from) as u32;
            seq.pinned = all.len() as u32;
        }
        wk.pool.release(&all[..seq.pinned as usize], seq.reserved);
        seq.pinned = 0;
        seq.reserved = 0;
        seq.state = SeqState::Gone;
        wk.completed += 1;
        self.events.push(obs, Ev::AtGateway { req: id, msg: GatewayMsg::Finished });
        self.publish_stored(w, &all, &runs);
        self.scratch_runs = runs;
    }
}
