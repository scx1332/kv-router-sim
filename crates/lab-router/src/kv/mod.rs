//! Dynamo's KV-aware router (`kv`) and its extension (`kv-plus`).
//!
//! The router is four separable pieces, the same split as Dynamo:
//!
//! 1. **Indexer** ([`crate::indexer`]) -- which worker caches which prompt
//!    prefix. Gives each candidate its `overlap_blocks`.
//! 2. **Ledger** ([`crate::ledger`]) -- what this router has sent where and
//!    what is still outstanding: prefill tokens owed, blocks pinned, requests.
//! 3. **Cost** ([`cost`]) -- one number per candidate from 1 and 2.
//! 4. **Selector** ([`crate::selector`]) -- cheapest wins, or softmax
//!    sampling when `router_temperature > 0`.
//!
//! Per stage:
//!
//! * `Prefill` -- candidates come from [`crate::eligibility::pool`]. A
//!   candidate that will also decode (aggregated, or a decode worker
//!   prefilling locally) is scored with the whole formula; a prefill-only
//!   worker with the prefill term only (Dynamo's prefill router does not
//!   track active blocks).
//! * `Decode` -- decode workers, scored with the decode term only
//!   (`overlap_score_credit = 0`, no prefill term): the prompt has already
//!   been computed elsewhere.
//! * `Encode` -- encode workers, scored like the prefill term but in images:
//!   images still to encode there + ours - ours it has recently encoded.

pub mod cost;
pub mod encode;

pub use cost::{dynamo_cost, seconds_cost, CandidateLoad, CardSpeed, Cost, CostWeights, SecondsModel, Shape};
pub use encode::{EmbeddingCaches, DEFAULT_EMBEDDING_CACHE_IMAGES};

use crate::eligibility::{self, stage_name, DisaggKnobs, Liveness};
use crate::explain;
use crate::indexer::{KvIndexer, OverlapScores};
use crate::ledger::{ActiveSequences, LegLoad};
use crate::params::{self, on, spec, toggle, Knobs};
use crate::rng::DetRng;
use crate::selector;
use lab_types::*;
use std::collections::BTreeMap;

// ------------------------------------------------------------------ knobs

/// `kv-plus`'s extra switches.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlusKnobs {
    pub card_speed_normalisation: f64,
    pub network_aware_decode: f64,
    pub queue_wait: f64,
    pub interference: f64,
    pub decode_time_weight: f64,
    pub assumed_output_tokens: f64,
}

impl Default for PlusKnobs {
    fn default() -> Self {
        Self {
            card_speed_normalisation: 1.0,
            network_aware_decode: 1.0,
            queue_wait: 1.0,
            interference: 1.0,
            decode_time_weight: 0.0,
            assumed_output_tokens: 256.0,
        }
    }
}

/// Every knob of `kv` (and, with `plus`, of `kv-plus`).
#[derive(Debug, Clone, PartialEq)]
pub struct KvKnobs {
    pub weights: CostWeights,
    pub router_temperature: f64,
    pub use_kv_events: f64,
    pub ttl_secs: f64,
    pub disagg: DisaggKnobs,
    /// Size of the router's mirror of each encoder's embedding cache.
    pub embedding_cache_images: f64,
    /// `Some` for `kv-plus`.
    pub plus: Option<PlusKnobs>,
}

impl KvKnobs {
    pub fn new(plus: bool) -> Self {
        Self {
            weights: CostWeights::default(),
            router_temperature: 0.0,
            use_kv_events: 1.0,
            ttl_secs: 120.0,
            disagg: DisaggKnobs::default(),
            embedding_cache_images: DEFAULT_EMBEDDING_CACHE_IMAGES as f64,
            plus: plus.then(PlusKnobs::default),
        }
    }

    fn seconds_mode(&self) -> bool {
        self.plus.is_some_and(|p| on(p.card_speed_normalisation))
    }

    fn network_aware(&self) -> bool {
        self.plus.is_some_and(|p| on(p.network_aware_decode))
    }
}

impl Knobs for KvKnobs {
    fn specs(&self) -> Vec<ParamSpec> {
        let mut s = vec![
            spec(
                "overlap_score_credit",
                "How much prefill work one cached prompt block is credited with, in blocks. 1 = \
                 exactly what it saves (Dynamo default); 0 ignores the cache (pure load balancing). \
                 Above 1 does not chase hits harder: the credit then also cancels prefill already \
                 queued on the worker, and max(0, ...) clamps every worker whose credit exceeds its \
                 work to the same 0, so a full and a partial hit can look alike and the decode term \
                 decides.",
                1.0,
                0.0,
                4.0,
                0.05,
            ),
            spec(
                "prefill_load_scale",
                "Weight of prefill work (prompt tokens still to compute, in blocks) against KV blocks \
                 held for decoding. Above 1 favours time-to-first-token; below 1 favours spreading \
                 decode memory. Dynamo default 1.",
                1.0,
                0.0,
                10.0,
                0.1,
            ),
            spec(
                "decode_active_request_weight",
                "Extra cost per request already in flight on the worker, in block-equivalents. Dynamo \
                 default 0 (experimental there): useful when decode steps slow down with batch size. \
                 Unused in kv-plus's seconds mode, which prices the batch through queue_wait and \
                 interference instead.",
                0.0,
                0.0,
                512.0,
                1.0,
            ),
            spec(
                "router_temperature",
                "0 = always pick the cheapest worker (ties at random). Above 0 = sample with a softmax \
                 over costs normalised to [0, 1]: 0.1 strongly prefers the cheapest, 10 is close to \
                 uniform. Randomness spreads load when many workers look alike.",
                0.0,
                0.0,
                100.0,
                0.05,
            ),
            toggle(
                "use_kv_events",
                "1 = learn what each worker caches from its KV events (exact, slightly delayed). \
                 0 = no events (Dynamo --no-router-kv-events): predict caches from this router's own \
                 decisions and forget each prediction ttl_secs later. Switching forgets everything \
                 the router knew about caches.",
                true,
            ),
            spec(
                "ttl_secs",
                "With use_kv_events = 0: how long the prediction 'this worker caches that prompt' is \
                 trusted after the router last sent the prompt there (Dynamo: router_ttl_secs, default 120 s).",
                120.0,
                1.0,
                3600.0,
                1.0,
            ),
        ];
        s.extend(DisaggKnobs::specs());
        s.push(spec(
            "embedding_cache_images",
            "Encode stage: how many recent images the router assumes each encoder keeps cached. The \
             router cannot see the engine's setting, so set this to the scenario's \
             engine.embedding_cache_images (engine default 256). Too large and the router sends \
             images back to encoders that have already evicted them; 0 turns image affinity off.",
            DEFAULT_EMBEDDING_CACHE_IMAGES as f64,
            0.0,
            65_536.0,
            1.0,
        ));
        if self.plus.is_some() {
            s.extend([
                toggle(
                    "card_speed_normalisation",
                    "1 = price each candidate in estimated seconds of waiting on its own card: prefill \
                     at its prefill_tps, plus queue_wait and interference below. Faster cards get \
                     proportionally more work. 0 = Dynamo's block counts (and the three seconds-mode \
                     knobs below do nothing).",
                    true,
                ),
                toggle(
                    "queue_wait",
                    "Seconds mode: 1 = when the router already has max_batch_size requests in flight on \
                     a worker, add the wait for a batch slot (requests ahead x how often a full batch \
                     frees one). Without it, a fast card looks cheap even when requests queue there.",
                    true,
                ),
                toggle(
                    "interference",
                    "Seconds mode: 1 = add what this request's work costs the sequences sharing the \
                     worker. Aggregated: the pause its uncached prefill forces on them (sequences in \
                     the batch x prefill seconds), which keeps cache misses off busy cards. Decode \
                     stage: how much one more sequence slows every decode step (decode_batch_slope), \
                     which spreads decodes in proportion to card speed.",
                    true,
                ),
                spec(
                    "decode_time_weight",
                    "Seconds mode: weight of the answer's decode time in the batch it would join. 0 = \
                     rank by waiting only (time to first token and stalls). 1 = minimise end-to-end \
                     time: fast-decoding cards then win even when requests queue for them, which costs \
                     time to first token under bursts.",
                    0.0,
                    0.0,
                    1.0,
                    0.05,
                ),
                toggle(
                    "network_aware_decode",
                    "1 = at the decode stage, add the time to copy the KV the candidate lacks from the \
                     prefill worker's node (uncontended estimate from the path's latency and bottleneck \
                     bandwidth). Prefers decode workers close to the prefill worker or already holding \
                     the session's history. 0 = ignore the network (in seconds mode, decode workers \
                     with free slots then differ only by batch slowdown and decode_time_weight).",
                    true,
                ),
                spec(
                    "assumed_output_tokens",
                    "Seconds mode: answer length assumed when the request carries no \
                     expected_output_tokens hint. Sets how fast a full batch frees slots (queue_wait) \
                     and the decode time (decode_time_weight).",
                    256.0,
                    1.0,
                    8192.0,
                    1.0,
                ),
            ]);
        }
        s
    }

    fn get(&self, name: &str) -> Option<f64> {
        let w = &self.weights;
        match name {
            "overlap_score_credit" => Some(w.overlap_score_credit),
            "prefill_load_scale" => Some(w.prefill_load_scale),
            "decode_active_request_weight" => Some(w.decode_active_request_weight),
            "router_temperature" => Some(self.router_temperature),
            "use_kv_events" => Some(self.use_kv_events),
            "ttl_secs" => Some(self.ttl_secs),
            "card_speed_normalisation" => self.plus.map(|p| p.card_speed_normalisation),
            "embedding_cache_images" => Some(self.embedding_cache_images),
            "network_aware_decode" => self.plus.map(|p| p.network_aware_decode),
            "queue_wait" => self.plus.map(|p| p.queue_wait),
            "interference" => self.plus.map(|p| p.interference),
            "decode_time_weight" => self.plus.map(|p| p.decode_time_weight),
            "assumed_output_tokens" => self.plus.map(|p| p.assumed_output_tokens),
            other => self.disagg.get(other),
        }
    }

    fn store(&mut self, name: &str, value: f64) -> bool {
        let w = &mut self.weights;
        match (name, self.plus.as_mut()) {
            ("overlap_score_credit", _) => w.overlap_score_credit = value,
            ("prefill_load_scale", _) => w.prefill_load_scale = value,
            ("decode_active_request_weight", _) => w.decode_active_request_weight = value,
            ("router_temperature", _) => self.router_temperature = value,
            ("use_kv_events", _) => self.use_kv_events = value,
            ("ttl_secs", _) => self.ttl_secs = value,
            ("card_speed_normalisation", Some(p)) => p.card_speed_normalisation = value,
            ("embedding_cache_images", _) => self.embedding_cache_images = value,
            ("network_aware_decode", Some(p)) => p.network_aware_decode = value,
            ("queue_wait", Some(p)) => p.queue_wait = value,
            ("interference", Some(p)) => p.interference = value,
            ("decode_time_weight", Some(p)) => p.decode_time_weight = value,
            ("assumed_output_tokens", Some(p)) => p.assumed_output_tokens = value,
            (other, _) => return self.disagg.store(other, value),
        }
        true
    }
}

pub fn descriptor(plus: bool) -> RouterDescriptor {
    let (kind, title, description) = if plus {
        (
            "kv-plus",
            "KV-aware + card speed + network",
            "kv plus what Dynamo's block-count cost cannot see, each behind its own switch: costs \
             in estimated seconds of waiting on each worker's own card (prefill at its speed, the \
             wait for a batch slot when its batch is full, the slowdown a request causes the \
             sequences sharing the worker), and decode placement that adds the time to copy the \
             missing KV across the network. With card_speed_normalisation and network_aware_decode off it behaves \
             exactly like kv. A starting point for your own ideas.",
        )
    } else {
        (
            "kv",
            "KV-aware (Dynamo)",
            "Dynamo's KV router: send each request where the cached prefix and the load together \
             make it cheapest. Cost = prefill work left after the cache hit + KV blocks the worker \
             would hold for decoding (+ an optional per-request charge).",
        )
    };
    RouterDescriptor {
        kind: kind.into(),
        title: title.into(),
        description: description.into(),
        params: KvKnobs::new(plus).specs(),
    }
}

// ----------------------------------------------------------------- router

/// See the module docs.
pub struct KvRouter {
    kind: &'static str,
    knobs: KvKnobs,
    rng: DetRng,
    liveness: Liveness,
    roles: Vec<WorkerRole>,
    block_size: u32,
    indexer: KvIndexer,
    ledger: ActiveSequences,
    images: EmbeddingCaches,
}

impl KvRouter {
    pub fn new(plus: bool, seed: u64) -> Self {
        let knobs = KvKnobs::new(plus);
        let indexer = KvIndexer::new(0, on(knobs.use_kv_events), (knobs.ttl_secs * 1e6) as u64);
        Self {
            kind: if plus { "kv-plus" } else { "kv" },
            knobs,
            rng: DetRng::new(seed),
            liveness: Liveness::default(),
            roles: Vec::new(),
            block_size: 1,
            indexer,
            ledger: ActiveSequences::default(),
            images: EmbeddingCaches::default(),
        }
    }

    pub fn knobs(&self) -> &KvKnobs {
        &self.knobs
    }

    pub fn ledger(&self) -> &ActiveSequences {
        &self.ledger
    }

    pub fn indexer(&self) -> &KvIndexer {
        &self.indexer
    }

    fn ttl_us(&self) -> u64 {
        (self.knobs.ttl_secs * 1e6) as u64
    }

    /// `route` before `init`, or a cluster that grew without `init`: adapt
    /// instead of indexing out of bounds.
    fn ensure_cluster(&mut self, cluster: &ClusterInfo) {
        if self.roles.len() != cluster.workers.len() || self.block_size != cluster.kv_block_size.max(1) {
            self.init(cluster);
        }
    }

    /// Time-driven housekeeping, run on every call.
    fn maintain(&mut self, now: SimTime) {
        self.ledger.expire(now);
        self.indexer.expire(now);
    }

    /// Forget everything about one worker's cache and in-flight work.
    fn forget_worker(&mut self, worker: WorkerId) {
        self.indexer.clear_worker(worker);
        self.ledger.drop_worker(worker);
        self.images.clear(worker);
    }

    fn can_decode(&self, worker: WorkerId) -> bool {
        self.roles.get(worker.index()).is_some_and(|r| r.can_decode())
    }

    fn selection_note(&self, sel: &selector::Selection) -> String {
        if self.knobs.router_temperature > 0.0 {
            format!("softmax sample at router_temperature {}", self.knobs.router_temperature)
        } else if sel.tied > 1 {
            format!("lowest cost wins ({}-way tie broken at random)", sel.tied)
        } else {
            "lowest cost wins".to_string()
        }
    }

    // ------------------------------------------------------- encode stage

    fn route_encode(&mut self, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        let cl = ctx.cluster;
        let pool = eligibility::pool(Stage::Encode, req, cl, &self.liveness, &self.knobs.disagg, None);
        if pool.is_empty() {
            self.ledger.finish(req.id);
            return explain::reject_empty(self.kind, Stage::Encode, &pool);
        }
        let seconds = self.knobs.seconds_mode();
        let incoming = req.image_ids.len() as f64;
        let mut costs = Vec::with_capacity(pool.workers.len());
        let mut rows = Vec::with_capacity(pool.workers.len());
        for &w in &pool.workers {
            let cached = self.images.cached(w, &req.image_ids) as f64;
            let active = self.ledger.encode_images(w) as f64;
            // Same shape as the prefill term: backlog + ours - what is cached.
            let mut c = Cost::default();
            if seconds {
                let per = CardSpeed::of(&cl.worker(w).gpu, &cl.model).encode_s_per_image;
                c.add("active_encode_s", active * per);
                c.add("incoming_images_s", incoming * per);
                c.add("cached_images_s", -cached * per);
            } else {
                c.add("active_encode_images", active);
                c.add("incoming_images", incoming);
                c.add("cached_images", -cached);
            }
            costs.push(c.total);
            rows.push(explain::row(w, 0, c.total, &c.terms));
        }
        let Some(sel) = selector::select(&costs, self.knobs.router_temperature, &mut self.rng) else {
            return explain::reject_empty(self.kind, Stage::Encode, &pool); // unreachable: pool is not empty
        };
        let chosen = pool.workers[sel.index];
        let uncached = (req.image_ids.len() as u32).saturating_sub(self.images.cached(chosen, &req.image_ids));
        self.ledger.assign(ctx.now, req, Stage::Encode, chosen, LegLoad { images: uncached, ..Default::default() });
        self.images.record(chosen, &req.image_ids);
        let note = format!(
            "encode · {} · cost = images still to encode there + this request's images - those it \
             recently encoded{} · {}",
            pool.why,
            if seconds { ", in seconds at each card's encode_ips" } else { "" },
            self.selection_note(&sel)
        );
        let rows = explain::with_probabilities(rows, sel.probabilities.as_deref());
        explain::assign(self.kind, chosen, rows, note)
    }

    // --------------------------------------------- prefill / decode stage

    /// Time to copy the KV `to` lacks from the prefill worker's node.
    fn transfer_seconds(&self, cl: &ClusterInfo, req: &RouteRequest, to: WorkerId, overlap: u32) -> f64 {
        let Some(from) = req.prefill_worker else { return 0.0 };
        let (Some(a), Some(b)) = (cl.workers.get(from.index()), cl.workers.get(to.index())) else { return 0.0 };
        let n = cl.paths.n as usize;
        let in_range = a.node.index() < n
            && b.node.index() < n
            && cl.paths.latency_us.len() >= n * n
            && cl.paths.bandwidth_gbps.len() >= n * n;
        let cached_tokens = overlap as u64 * self.block_size as u64;
        let missing_tokens = (req.prompt_tokens as u64).saturating_sub(cached_tokens);
        if !in_range || missing_tokens == 0 {
            return 0.0;
        }
        let bytes = missing_tokens.saturating_mul(cl.model.kv_bytes_per_token);
        cl.est_transfer_us(a.node, b.node, bytes) as f64 / 1e6
    }

    fn candidate_cost(
        &self,
        stage: Stage,
        shape: Shape,
        load: &CandidateLoad,
        ctx: (&ClusterInfo, &RouteRequest),
        w: WorkerId,
    ) -> Cost {
        let (cl, req) = ctx;
        let overlap = load.overlap_blocks as u32;
        let weights = &self.knobs.weights;
        let speed = CardSpeed::of(&cl.worker(w).gpu, &cl.model);
        let mut cost = match self.knobs.plus {
            Some(p) if on(p.card_speed_normalisation) => {
                let model = SecondsModel {
                    block_size: self.block_size,
                    speed,
                    max_batch: cl.worker(w).max_batch_size.max(1) as f64,
                    output_tokens: req.expected_output_tokens.map_or(p.assumed_output_tokens, f64::from),
                    queue_wait: on(p.queue_wait),
                    interference: on(p.interference),
                    decode_time_weight: p.decode_time_weight,
                };
                seconds_cost(load, weights, shape, &model)
            }
            _ => dynamo_cost(load, weights, shape),
        };
        if stage == Stage::Decode && self.knobs.network_aware() {
            let t = self.transfer_seconds(cl, req, w, overlap);
            if self.knobs.seconds_mode() {
                cost.add("kv_transfer_s", t);
            } else {
                // Same currency as the block terms: how many blocks this
                // card could have prefilled while the copy is in flight.
                cost.add("kv_transfer_blocks", t / (self.block_size as f64 * speed.prefill_s_per_token));
            }
        }
        cost
    }

    fn route_kv(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        let cl = ctx.cluster;
        let bs = self.block_size as f64;
        let overlaps: OverlapScores = self.indexer.find_matches(&req.block_hashes);
        let pool = eligibility::pool(stage, req, cl, &self.liveness, &self.knobs.disagg, Some(overlaps.as_slice()));
        if pool.is_empty() {
            self.ledger.finish(req.id);
            return explain::reject_empty(self.kind, stage, &pool);
        }

        let mut costs = Vec::with_capacity(pool.workers.len());
        let mut rows = Vec::with_capacity(pool.workers.len());
        let mut shapes = Vec::with_capacity(pool.workers.len());
        for &w in &pool.workers {
            let shape = match stage {
                Stage::Decode => Shape::DecodeOnly,
                _ if self.can_decode(w) => Shape::Full,
                _ => Shape::PrefillOnly,
            };
            let overlap = overlaps.get(w).min(req.block_hashes.len() as u32);
            let load = CandidateLoad {
                active_prefill_blocks: self.ledger.prefill_tokens(w) as f64 / bs,
                incoming_prompt_blocks: req.prompt_tokens as f64 / bs,
                overlap_blocks: overlap as f64,
                active_decode_blocks: self.ledger.active_blocks(w) as f64,
                incoming_active_blocks: self.ledger.incoming_blocks(w, req) as f64,
                active_requests: self.ledger.active_requests(w) as f64,
            };
            let cost = self.candidate_cost(stage, shape, &load, (cl, req), w);
            costs.push(cost.total);
            rows.push(explain::row(w, overlap, cost.total, &cost.terms));
            shapes.push(shape);
        }

        let Some(sel) = selector::select(&costs, self.knobs.router_temperature, &mut self.rng) else {
            return explain::reject_empty(self.kind, stage, &pool); // unreachable: pool is not empty
        };
        let chosen = pool.workers[sel.index];

        // Book the decision immediately: the next request must see it.
        let leg = match stage {
            Stage::Decode => LegLoad { prefill_tokens: 0, pin_blocks: true, images: 0 },
            _ => {
                // Work owed = prompt tokens not covered by the cached prefix.
                let cached = overlaps.get(chosen) as u64 * self.block_size as u64;
                let owed = (req.prompt_tokens as u64).saturating_sub(cached);
                LegLoad { prefill_tokens: owed, pin_blocks: self.can_decode(chosen), images: 0 }
            }
        };
        self.ledger.assign(ctx.now, req, stage, chosen, leg);
        // Approximate mode: the chosen worker will hold this prompt's KV.
        self.indexer.on_routed(ctx.now, chosen, &req.block_hashes);

        let note = format!(
            "{} · {} · {} · {}",
            stage_name(stage),
            pool.why,
            self.formula_note(stage, &shapes),
            self.selection_note(&sel)
        );
        let rows = explain::with_probabilities(rows, sel.probabilities.as_deref());
        explain::assign(self.kind, chosen, rows, note)
    }

    fn formula_note(&self, stage: Stage, shapes: &[Shape]) -> String {
        let mut s = String::new();
        if let (Some(p), true) = (self.knobs.plus, self.knobs.seconds_mode()) {
            s.push_str("cost in estimated seconds of waiting on each card:");
            if stage != Stage::Decode {
                s.push_str(" prefill backlog + uncached prompt at its prefill_tps");
            }
            if shapes.iter().any(|&sh| sh != Shape::PrefillOnly) {
                if on(p.queue_wait) {
                    s.push_str(" + wait for a batch slot when its batch is full");
                }
                if on(p.interference) && shapes.contains(&Shape::Full) {
                    s.push_str(" + pause the uncached prefill forces on the sequences decoding there");
                }
                if on(p.interference) && shapes.contains(&Shape::DecodeOnly) {
                    s.push_str(" + how much the batch there slows the answer's decode steps");
                }
                if p.decode_time_weight > 0.0 {
                    s.push_str(&format!(" + {} x the answer's decode time", p.decode_time_weight));
                }
            }
        } else {
            let full = "prefill_load_scale*max(0, active_prefill_blocks + incoming_prompt_blocks \
                        - overlap_score_credit*overlap_blocks) + active_decode_blocks + \
                        incoming_active_blocks + decode_active_request_weight*active_requests";
            if stage == Stage::Decode {
                s.push_str("cost = active_decode_blocks + incoming_active_blocks + active_request_blocks (decode stage: no prefill term, no overlap credit)");
            } else if shapes.iter().all(|&sh| sh == Shape::PrefillOnly) {
                s.push_str("cost = prefill term only (prefill-only workers): prefill_load_scale*max(0, active_prefill_blocks + incoming_prompt_blocks - overlap_score_credit*overlap_blocks)");
            } else {
                s.push_str("cost = ");
                s.push_str(full);
                if shapes.contains(&Shape::PrefillOnly) {
                    s.push_str(" (prefill-only workers: prefill term only)");
                }
            }
        }
        if stage == Stage::Decode && self.knobs.network_aware() {
            s.push_str(" + time to copy the missing KV from the prefill worker");
        }
        s
    }
}

impl Router for KvRouter {
    fn kind(&self) -> &str {
        self.kind
    }

    fn init(&mut self, cluster: &ClusterInfo) {
        let n = cluster.workers.len();
        let bs = cluster.kv_block_size.max(1);
        if bs != self.block_size {
            // Hashes made with another block size name other blocks.
            self.indexer = KvIndexer::new(n, on(self.knobs.use_kv_events), self.ttl_us());
        } else {
            self.indexer.resize(n);
        }
        self.block_size = bs;
        self.ledger.resize(n, bs);
        self.images.resize(n);
        self.liveness.init(cluster);
        self.roles = cluster.workers.iter().map(|w| w.role).collect();
        // A second `init` mid-run keeps what is still true, but nothing
        // about workers that are down now.
        for w in cluster.workers.iter().filter(|w| !w.alive) {
            self.forget_worker(w.id);
        }
    }

    fn route(&mut self, stage: Stage, req: &RouteRequest, ctx: &RouteContext<'_>) -> RouteDecision {
        self.ensure_cluster(ctx.cluster);
        self.maintain(ctx.now);
        match stage {
            Stage::Encode => self.route_encode(req, ctx),
            Stage::Prefill => {
                // The engine routes Prefill when encoding has ended.
                self.ledger.release_stage(ctx.now, req.id, Stage::Encode);
                self.route_kv(stage, req, ctx)
            }
            Stage::Decode => self.route_kv(stage, req, ctx),
        }
    }

    fn on_event(&mut self, now: SimTime, event: &RouterEvent) {
        self.maintain(now);
        match event {
            RouterEvent::Kv(kv) => {
                // A dead worker's cache is gone; late `Stored` news about it
                // (events are delayed) must not resurrect it.
                if let KvEvent::Stored { worker, .. } = kv {
                    if !self.liveness.believed_alive(*worker) {
                        return;
                    }
                }
                self.indexer.on_kv_event(kv);
            }
            RouterEvent::PrefillDone { request, worker } => {
                self.ledger.prefill_complete(now, *request);
                if !self.can_decode(*worker) {
                    // The prefill-only worker is done with this request.
                    self.ledger.release_stage(now, *request, Stage::Prefill);
                }
            }
            RouterEvent::FirstToken { request, .. } => self.ledger.prefill_complete(now, *request),
            RouterEvent::Finished { request, .. } | RouterEvent::Failed { request } => self.ledger.finish(*request),
            RouterEvent::WorkerStatus { worker, alive } => {
                // Dead or freshly revived, the worker holds nothing.
                if self.liveness.set(*worker, *alive) {
                    self.forget_worker(*worker);
                }
            }
        }
    }

    fn params(&self) -> BTreeMap<String, f64> {
        params::to_map(&self.knobs)
    }

    fn set_param(&mut self, name: &str, value: f64) -> Result<(), String> {
        let was_events = on(self.knobs.use_kv_events);
        params::set_checked(&mut self.knobs, name, value)?;
        match name {
            "use_kv_events" if on(value) != was_events => {
                // What one mode knows is meaningless to the other.
                self.indexer = KvIndexer::new(self.roles.len(), on(value), self.ttl_us());
            }
            "ttl_secs" => self.indexer.set_ttl_us(self.ttl_us()),
            "embedding_cache_images" => self.images.set_capacity(value as usize),
            _ => {}
        }
        Ok(())
    }
}
