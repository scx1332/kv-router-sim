//! A request's journey through the cluster (ARCHITECTURE §3):
//!
//! ```text
//! arrive ─► [route Encode ─► image upload ─► encode ─►] route Prefill
//!        ─► [embedding transfer ─►] prefill queue ─► prefill
//!        ─► (prefill worker can decode?) ── yes ─► decode on the same worker
//!                                        └─ no ──► route Decode ─► decode queue
//!                                                  ─► KV transfer ─► decode
//!        ─► tokens stream to the gateway ─► finish
//! ```
//!
//! The router lives in the gateway, so every decision is taken there, at the
//! time the gateway *learns* something (worker -> gateway messages cost the
//! path latency).

use super::{Ev, GatewayMsg, Simulation};
use crate::network::Purpose;
use crate::request::Request;
use crate::worker::{QueueKind, Queued};
use lab_types::*;

impl Simulation {
    // ------------------------------------------------------------ arrival

    pub(super) fn on_session_arrival(&mut self) {
        if self.arrivals_closed() {
            return;
        }
        let id = SessionId(self.sessions_started);
        self.sessions_started += 1;
        self.totals.sessions_started += 1;
        self.workload.note_arrival(self.now);
        let session = self.workload.new_session(id);
        self.sessions.insert(id.0, session);
        self.open_sessions += 1;
        self.start_turn(id);
        self.schedule_next_arrival();
    }

    /// The user sends the next turn of a session (turn 1 right at arrival).
    pub(super) fn start_turn(&mut self, sid: SessionId) {
        if self.past_duration() {
            self.end_session(sid);
            return;
        }
        let Some(session) = self.sessions.get_mut(&sid.0) else { return };
        let Some(spec) = self.workload.next_turn(session) else {
            self.end_session(sid);
            return;
        };
        let now = self.now;
        let id = self.requests.next_id();
        let has_images = !spec.image_ids.is_empty();
        self.requests.insert(Box::new(Request {
            id,
            session: sid,
            class: session.class,
            turn: spec.turn,
            prompt_tokens: spec.prompt_tokens,
            output_tokens: spec.output_tokens,
            prompt_hashes: spec.prompt_hashes,
            all_hashes: spec.all_hashes,
            image_ids: spec.image_ids,
            images_start: spec.images_start,
            think_time_us: spec.think_time_us,
            phase: RequestPhase::PrefillQueued,
            phase_since: now,
            encode_worker: None,
            prefill_worker: None,
            decode_worker: None,
            cached_tokens: None,
            prefilled_tokens: 0,
            generated: 0,
            timeline: Timeline { arrival_us: now, ..Default::default() },
            kv_transfer_bytes: 0,
            last_obs_us: 0,
            itl_sum_us: 0,
            itl_max_us: 0,
            itl_count: 0,
            at_worker: None,
            handoff: None,
            embed_src: None,
            transfer: None,
            ctrl_ready_us: now,
            routed: false,
        }));
        self.totals.arrived += 1;
        self.acc.arrivals += 1;
        if has_images && self.has_encoders {
            self.route_encode(id);
        } else {
            self.route_prefill(id);
        }
    }

    fn end_session(&mut self, sid: SessionId) {
        if self.sessions.remove(&sid.0).is_some() {
            self.open_sessions -= 1;
        }
    }

    // ------------------------------------------------------------ routing

    /// Ask the router for `stage`. On reject or an invalid choice the
    /// request is finished (rejected / failed) and None is returned.
    fn route(&mut self, id: RequestId, stage: Stage) -> Option<WorkerId> {
        let rr = {
            let r = self.requests.get(id)?;
            RouteRequest {
                id,
                session: r.session,
                arrival_us: r.timeline.arrival_us,
                prompt_tokens: r.prompt_tokens,
                block_hashes: r.prompt_hashes.clone(),
                image_ids: r.image_ids.clone(),
                expected_output_tokens: None,
                encode_worker: r.encode_worker,
                prefill_worker: r.prefill_worker,
            }
        };
        let ctx = RouteContext { now: self.now, cluster: &self.cluster, loads: &self.loads };
        let RouteDecision { outcome, explain } = self.router.route(stage, &rr, &ctx);
        let chosen = match &outcome {
            RouteOutcome::Assign(w) => Some(*w),
            RouteOutcome::Reject(_) => None,
        };
        self.push_log(LogEvent::Routed { at_us: self.now, request: id, stage, worker: chosen, explain });
        match outcome {
            RouteOutcome::Reject(reason) => {
                self.finish_request(
                    id,
                    RequestStatus::Rejected,
                    Some(format!("rejected by the router at the {} stage: {reason}", stage_name(stage))),
                );
                None
            }
            RouteOutcome::Assign(w) => {
                // The router has accounted for the request by now, so it must
                // hear about its end even if the choice was invalid.
                if let Some(r) = self.requests.get_mut(id) {
                    r.routed = true;
                }
                if let Err(msg) = self.check_assignment(stage, w) {
                    self.finish_request(id, RequestStatus::Failed, Some(msg));
                    return None;
                }
                let r = self.requests.get_mut(id)?;
                match stage {
                    Stage::Encode => r.encode_worker = Some(w),
                    Stage::Prefill => r.prefill_worker = Some(w),
                    Stage::Decode => r.decode_worker = Some(w),
                }
                Some(w)
            }
        }
    }

    fn check_assignment(&self, stage: Stage, w: WorkerId) -> Result<(), String> {
        let Some(info) = self.cluster.workers.get(w.index()) else {
            return Err(format!(
                "invalid routing: router chose unknown worker {w} for the {} stage (the cluster has {} workers)",
                stage_name(stage),
                self.cluster.workers.len()
            ));
        };
        if !self.workers[w.index()].alive {
            return Err(format!(
                "invalid routing: router chose {w} ({}) for the {} stage, but it is dead",
                info.name,
                stage_name(stage)
            ));
        }
        let ok = match stage {
            Stage::Encode => info.role.can_encode(),
            Stage::Prefill => info.role.can_prefill(),
            Stage::Decode => info.role.can_decode(),
        };
        if !ok {
            return Err(format!(
                "invalid routing: router chose {w} ({}, role {:?}) for the {} stage",
                info.name,
                info.role,
                stage_name(stage)
            ));
        }
        Ok(())
    }

    /// Images go to an encode worker first.
    fn route_encode(&mut self, id: RequestId) {
        let Some(w) = self.route(id, Stage::Encode) else { return };
        let now = self.now;
        let image_bytes = self.cluster.model.vision.as_ref().map(|v| v.image_bytes).unwrap_or(0);
        let Some(r) = self.requests.get_mut(id) else { return };
        r.at_worker = Some(w);
        r.set_phase(RequestPhase::EncodeQueued, now);
        let bytes = r.image_ids.len() as u64 * image_bytes;
        let (gw, node) = (self.cluster.gateway, self.workers[w.index()].node);
        self.start_transfer(id, gw, node, bytes, Purpose::ImageUpload { to: w });
    }

    /// Route the prefill stage and send the request (and, for VLM requests,
    /// its images or embeddings) to the chosen worker.
    fn route_prefill(&mut self, id: RequestId) {
        let Some(w) = self.route(id, Stage::Prefill) else { return };
        let now = self.now;
        let gw = self.cluster.gateway;
        let node = self.workers[w.index()].node;
        let latency = self.cluster.path_latency_us(gw, node);
        let vision = self.cluster.model.vision.clone();
        let Some(r) = self.requests.get_mut(id) else { return };
        r.at_worker = Some(w);
        r.ctrl_ready_us = now + latency;
        let n_images = r.image_ids.len() as u64;
        match (n_images, r.encode_worker, vision) {
            (n, Some(enc), Some(v)) if n > 0 => {
                // Remote encode: the embeddings travel encode -> prefill node.
                r.embed_src = Some(enc);
                r.set_phase(RequestPhase::EmbeddingTransfer, now);
                let bytes = n * v.tokens_per_image as u64 * v.embed_bytes_per_token;
                let from = self.workers[enc.index()].node;
                self.start_transfer(id, from, node, bytes, Purpose::Embedding { from: enc, to: w });
            }
            (n, None, Some(v)) if n > 0 => {
                // No encode workers: upload the raw images to the prefill
                // worker, which will encode them inline.
                r.set_phase(RequestPhase::PrefillQueued, now);
                self.start_transfer(id, gw, node, n * v.image_bytes, Purpose::ImageUpload { to: w });
            }
            _ => {
                r.set_phase(RequestPhase::PrefillQueued, now);
                self.events.push(now + latency, Ev::ReachWorker { req: id, worker: w, kind: QueueKind::Prefill });
            }
        }
    }

    fn route_decode(&mut self, id: RequestId) {
        let Some(d) = self.route(id, Stage::Decode) else { return };
        let latency = self.cluster.path_latency_us(self.cluster.gateway, self.workers[d.index()].node);
        let Some(r) = self.requests.get_mut(id) else { return };
        r.at_worker = Some(d);
        self.events.push(self.now + latency, Ev::ReachWorker { req: id, worker: d, kind: QueueKind::Decode });
    }

    // --------------------------------------------------------- transfers

    pub(super) fn start_transfer(&mut self, id: RequestId, from: NodeId, to: NodeId, bytes: u64, purpose: Purpose) {
        let st = self.net.start(self.now, &self.cluster, from, to, bytes, id, purpose);
        if let Some(r) = self.requests.get_mut(id) {
            r.transfer = Some(st.id);
            if let Purpose::Kv { .. } = purpose {
                r.kv_transfer_bytes += bytes;
                self.totals.kv_transfer_bytes += bytes;
                self.acc.kv_transfer_bytes += bytes;
            }
        }
        self.events.push(st.end, Ev::TransferDone { id: st.id });
        if self.log_enabled {
            self.push_log(LogEvent::Transfer {
                at_us: self.now,
                end_us: st.end,
                request: id,
                kind: purpose.kind(),
                from,
                to,
                links: st.links,
                bytes,
            });
        }
    }

    pub(super) fn on_transfer_done(&mut self, tid: u64) {
        let Some(t) = self.net.finish(tid, self.now) else { return }; // cancelled
        let id = t.req;
        let Some(r) = self.requests.get_mut(id) else { return };
        if r.transfer == Some(tid) {
            r.transfer = None;
        }
        match t.purpose {
            Purpose::ImageUpload { to } => {
                if self.workers[to.index()].encoder.is_some() {
                    self.enc_enqueue(id, to);
                } else {
                    self.enqueue(id, to, QueueKind::Prefill);
                }
            }
            Purpose::Embedding { to, .. } => {
                r.embed_src = None;
                let ready = r.ctrl_ready_us;
                if ready > self.now {
                    self.events.push(ready, Ev::ReachWorker { req: id, worker: to, kind: QueueKind::Prefill });
                } else {
                    self.enqueue(id, to, QueueKind::Prefill);
                }
            }
            Purpose::Kv { to, .. } => self.kv_arrived(id, to),
        }
    }

    // ------------------------------------------------------------ queues

    pub(super) fn on_reach_worker(&mut self, id: RequestId, w: WorkerId, kind: QueueKind) {
        match self.requests.get(id) {
            Some(r) if r.at_worker == Some(w) => self.enqueue(id, w, kind),
            _ => {} // the request died on the way
        }
    }

    /// The request joins worker `w`'s admission queue.
    fn enqueue(&mut self, id: RequestId, w: WorkerId, kind: QueueKind) {
        let now = self.now;
        let bs = self.scenario.engine.kv_block_size as u64;
        let wk = &self.workers[w.index()];
        if !wk.alive {
            let msg = format!("worker {w} ({}) died before the request reached it", wk.name);
            self.finish_request(id, RequestStatus::Failed, Some(msg));
            return;
        }
        let Some(r) = self.requests.get_mut(id) else { return };
        let p = r.prompt_tokens as u64;
        let tokens = if kind == QueueKind::Prefill && !wk.role.can_decode() { p } else { p + r.output_tokens as u64 };
        let blocks = tokens.div_ceil(bs);
        if blocks > wk.pool.capacity() as u64 {
            let msg = format!(
                "request needs {blocks} KV blocks ({tokens} tokens) but {} only has room for {} blocks",
                wk.name,
                wk.pool.capacity()
            );
            self.finish_request(id, RequestStatus::Failed, Some(msg));
            return;
        }
        match kind {
            QueueKind::Prefill => {
                r.set_phase(RequestPhase::PrefillQueued, now);
                r.timeline.prefill_enqueue_us = Some(now);
            }
            QueueKind::Decode => {
                r.set_phase(RequestPhase::DecodeQueued, now);
                r.timeline.decode_enqueue_us = Some(now);
            }
        }
        let prompt_tokens = r.prompt_tokens;
        let wk = &mut self.workers[w.index()];
        if kind == QueueKind::Prefill {
            wk.queued_prefill_tokens += prompt_tokens as u64;
        }
        wk.queue.push_back(Queued { req: id, kind, prompt_tokens });
        self.kick(w);
    }

    // ------------------------------------------------------------ encode

    fn enc_enqueue(&mut self, id: RequestId, w: WorkerId) {
        if !self.workers[w.index()].alive {
            let msg = format!("encode worker {w} died before the images arrived");
            self.finish_request(id, RequestStatus::Failed, Some(msg));
            return;
        }
        if let Some(enc) = &mut self.workers[w.index()].encoder {
            enc.queue.push_back(id);
        }
        self.enc_start_next(w);
    }

    /// Start the next encode job if the encoder is idle. Images whose
    /// embeddings are still in the encoder's LRU cache are free.
    fn enc_start_next(&mut self, w: WorkerId) {
        let now = self.now;
        let wk = &mut self.workers[w.index()];
        if !wk.alive {
            return;
        }
        let Some(enc) = wk.encoder.as_mut() else { return };
        if enc.busy {
            return;
        }
        while let Some(id) = enc.queue.pop_front() {
            let Some(r) = self.requests.get_mut(id) else { continue };
            let uncached = r.image_ids.iter().filter(|&&img| !enc.cache.contains(img)).count() as u32;
            let dur = self.perf.encode_us(&wk.gpu, &self.cluster.model, uncached);
            enc.busy = true;
            enc.current = Some(id);
            wk.busy = true;
            wk.step_end = now.saturating_add(dur);
            wk.busy_interval_us += dur;
            wk.busy_total_us += dur;
            wk.last_step_us = dur;
            r.set_phase(RequestPhase::Encoding, now);
            r.timeline.encode_start_us = Some(now);
            let epoch = wk.epoch;
            self.events.push(wk.step_end, Ev::EncodeDone { worker: w, epoch });
            return;
        }
    }

    pub(super) fn on_encode_done(&mut self, w: WorkerId, epoch: u32) {
        let now = self.now;
        let to_gw = self.cluster.path_latency_us(self.workers[w.index()].node, self.cluster.gateway);
        let wk = &mut self.workers[w.index()];
        if wk.epoch != epoch || !wk.alive {
            return;
        }
        wk.busy = false;
        let Some(enc) = wk.encoder.as_mut() else { return };
        enc.busy = false;
        if let Some(id) = enc.current.take() {
            if let Some(r) = self.requests.get_mut(id) {
                for &img in r.image_ids.iter() {
                    enc.cache.touch(img);
                }
                r.timeline.encode_end_us = Some(now);
                r.set_phase(RequestPhase::EmbeddingTransfer, now);
                // The embeddings wait on this worker until the gateway says
                // where to send them.
                r.at_worker = None;
                r.embed_src = Some(w);
                wk.completed += 1;
                self.events.push(now + to_gw, Ev::AtGateway { req: id, msg: GatewayMsg::EncodeDone });
            }
        }
        self.enc_start_next(w);
    }

    // ------------------------------------------------------------ hand-off

    /// The decode worker has received the prompt KV: the sequence can start
    /// decoding, and the prefill worker can unpin its copy (it stays cached).
    fn kv_arrived(&mut self, id: RequestId, to: WorkerId) {
        let now = self.now;
        let Some(r) = self.requests.get_mut(id) else { return };
        let all = r.all_hashes.clone();
        let n_prompt = r.prompt_hashes.len();
        r.timeline.transfer_end_us = Some(now);
        r.set_phase(RequestPhase::Decoding, now);
        let handoff = r.handoff.take();
        let wk = &mut self.workers[to.index()];
        let mut runs = std::mem::take(&mut self.scratch_runs);
        runs.clear();
        if let Some(seq) = wk.batch.iter_mut().find(|s| s.req == id) {
            let from = seq.pinned as usize;
            if n_prompt > from {
                wk.pool.commit(&all, from, n_prompt, &mut runs);
                seq.reserved -= (n_prompt - from) as u32;
                seq.pinned = n_prompt as u32;
            }
            seq.state = crate::worker::SeqState::Decoding;
        }
        self.publish_stored(to, &all, &runs);
        self.scratch_runs = runs;
        if let Some(h) = handoff {
            self.workers[h.worker.index()].pool.release(&all[..h.pinned as usize], h.reserved);
            self.kick(h.worker);
        }
        self.kick(to);
    }

    pub(super) fn publish_stored(&mut self, w: WorkerId, hashes: &[BlockHash], runs: &[(usize, usize)]) {
        for &(s, e) in runs {
            self.publish_kv(KvEvent::Stored {
                worker: w,
                parent: if s > 0 { Some(hashes[s - 1]) } else { None },
                blocks: hashes[s..e].to_vec(),
            });
        }
    }

    // ------------------------------------------------------------ gateway

    pub(super) fn on_gateway(&mut self, id: RequestId, msg: GatewayMsg) {
        if self.requests.get(id).is_none() {
            return; // died meanwhile
        }
        match msg {
            GatewayMsg::EncodeDone => self.route_prefill(id),
            GatewayMsg::PrefillDone => {
                let worker = self.requests.get(id).and_then(|r| r.prefill_worker);
                if let Some(worker) = worker {
                    self.router.on_event(self.now, &RouterEvent::PrefillDone { request: id, worker });
                }
                self.route_decode(id);
            }
            GatewayMsg::FirstToken => {
                let now = self.now;
                let Some(r) = self.requests.get_mut(id) else { return };
                r.timeline.first_token_us = Some(now);
                let ttft = now - r.timeline.arrival_us;
                let worker = r.decode_worker.or(r.prefill_worker);
                self.acc.ttft.record(ttft);
                self.ttft_all.record(ttft);
                if let Some(worker) = worker {
                    self.router.on_event(now, &RouterEvent::FirstToken { request: id, worker });
                }
            }
            GatewayMsg::Finished => self.finish_request(id, RequestStatus::Completed, None),
        }
    }

    // ------------------------------------------------------------ the end

    /// The request leaves the system. For failures and rejections, every
    /// resource it holds (queue slot, batch slot, pinned KV, transfer) is
    /// released first.
    pub(super) fn finish_request(&mut self, id: RequestId, status: RequestStatus, error: Option<String>) {
        let Some(mut r) = self.requests.remove(id) else { return };
        let now = self.now;
        if status != RequestStatus::Completed {
            self.release_resources(&mut r);
        }
        r.timeline.finish_us = Some(now);
        let arrival = r.timeline.arrival_us;
        let ttft = r.timeline.first_token_us.map(|t| t - arrival);
        let e2e = (status == RequestStatus::Completed).then(|| now - arrival);
        let itl_mean = (r.itl_count > 0).then(|| r.itl_sum_us as f64 / r.itl_count as f64);
        let sla = &self.scenario.sla;
        let sla_ok = status == RequestStatus::Completed
            && ttft.is_some_and(|t| t as f64 <= sla.ttft_ms * 1000.0)
            && itl_mean.is_none_or(|m| m <= sla.itl_ms * 1000.0);
        match status {
            RequestStatus::Completed => {
                self.totals.completed += 1;
                self.acc.completions += 1;
                if let Some(e) = e2e {
                    self.acc.e2e.record(e);
                    self.e2e_all.record(e);
                }
                if sla_ok {
                    self.totals.sla_ok += 1;
                    self.acc.sla_ok += 1;
                }
                self.router.on_event(now, &RouterEvent::Finished { request: id, output_tokens: r.generated });
            }
            RequestStatus::Failed | RequestStatus::Rejected => {
                if status == RequestStatus::Failed {
                    self.totals.failed += 1;
                } else {
                    self.totals.rejected += 1;
                }
                self.acc.failures += 1;
                if r.routed {
                    self.router.on_event(now, &RouterEvent::Failed { request: id });
                }
            }
        }
        let record = RequestRecord {
            id,
            session: r.session,
            class: self.workload.class_name(r.class).to_string(),
            turn: r.turn,
            status,
            error,
            prompt_tokens: r.prompt_tokens,
            cached_tokens: r.cached_tokens.unwrap_or(0),
            output_tokens: r.generated,
            images: r.image_ids.len() as u32,
            encode_worker: r.encode_worker,
            prefill_worker: r.prefill_worker,
            decode_worker: r.decode_worker,
            kv_transfer_bytes: r.kv_transfer_bytes,
            ttft_us: ttft,
            itl_mean_us: itl_mean,
            itl_max_us: (r.itl_count > 0).then_some(r.itl_max_us),
            e2e_us: e2e,
            sla_ok,
            timeline: std::mem::take(&mut r.timeline),
        };
        self.push_record(record);

        // A finished turn lets the session continue after the user's think
        // time; a failed or rejected one ends it.
        let sid = r.session;
        let next_at = now.saturating_add(r.think_time_us);
        let continues = status == RequestStatus::Completed
            && self.sessions.get(&sid.0).is_some_and(|s| s.turn < s.turns_total)
            && self.duration_us.is_none_or(|d| next_at < d);
        if continues {
            self.events.push(next_at, Ev::TurnStart { session: sid });
        } else {
            self.end_session(sid);
        }
    }

    fn release_resources(&mut self, r: &mut Request) {
        let now = self.now;
        if let Some(t) = r.transfer.take() {
            self.net.finish(t, now);
        }
        if let Some(w) = r.at_worker.take() {
            let wk = &mut self.workers[w.index()];
            if let Some(enc) = wk.encoder.as_mut() {
                if let Some(pos) = enc.queue.iter().position(|&x| x == r.id) {
                    enc.queue.remove(pos);
                }
                if enc.current == Some(r.id) {
                    // The GPU keeps grinding until the job's end event.
                    enc.current = None;
                }
            } else {
                if let Some(pos) = wk.queue.iter().position(|q| q.req == r.id) {
                    let q = wk.queue.remove(pos).expect("position is valid");
                    if q.kind == QueueKind::Prefill {
                        wk.queued_prefill_tokens -= q.prompt_tokens as u64;
                    }
                    wk.blocked = None;
                }
                if let Some(pos) = wk.batch.iter().position(|s| s.req == r.id) {
                    let s = wk.batch.remove(pos);
                    wk.pool.release(&r.all_hashes[..s.pinned as usize], s.reserved);
                }
                self.kick(w);
            }
        }
        if let Some(h) = r.handoff.take() {
            self.workers[h.worker.index()].pool.release(&r.all_hashes[..h.pinned as usize], h.reserved);
            self.kick(h.worker);
        }
        r.embed_src = None;
    }
}

fn stage_name(s: Stage) -> &'static str {
    match s {
        Stage::Encode => "encode",
        Stage::Prefill => "prefill",
        Stage::Decode => "decode",
    }
}
