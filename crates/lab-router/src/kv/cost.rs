//! The cost functions, as pure arithmetic (no state), so each can be checked
//! against numbers worked out by hand.
//!
//! # Dynamo's cost (`kv`), lower is better
//!
//! ```text
//! raw_prefill_blocks      = active_prefill_blocks + incoming_prompt_blocks
//! adjusted_prefill_blocks = max(0, raw_prefill_blocks - overlap_score_credit * overlap_blocks)
//! potential_decode_blocks = active_decode_blocks + incoming_active_blocks
//! active_request_blocks   = decode_active_request_weight * active_requests
//! cost = prefill_load_scale * adjusted_prefill_blocks
//!      + potential_decode_blocks + active_request_blocks
//! ```
//!
//! Read it as "how much work would this worker have if it took the
//! request": the prefill backlog plus our prompt, minus what its cache saves
//! us, plus the KV it would hold for decoding. Overlap only ever *discounts*
//! prefill work -- a cache hit is worth exactly the blocks it saves, no more
//! (at `overlap_score_credit = 1`).
//!
//! The explain table shows the cost split into additive terms with
//! Dynamo's names (they sum to the cost):
//!
//! | term | value |
//! |---|---|
//! | `active_prefill_blocks`  | `prefill_load_scale * active_prefill_blocks` |
//! | `incoming_prompt_blocks` | `prefill_load_scale * incoming_prompt_blocks` |
//! | `overlap_credit`         | `-prefill_load_scale * overlap_score_credit * overlap_blocks` |
//! | `prefill_clamp`          | what `max(0, ..)` adds back (0 unless the credit exceeds the work) |
//! | `active_decode_blocks`   | as is |
//! | `incoming_active_blocks` | as is |
//! | `active_request_blocks`  | `decode_active_request_weight * active_requests` |
//!
//! # `kv-plus` in seconds
//!
//! Block counts treat every card alike. [`seconds_cost`] prices what placing
//! the request on a card adds to users' waiting, in estimated seconds, from
//! the same numbers the simulator's performance model uses (ARCH §4.2):
//!
//! * `*_prefill_s`, `overlap_credit_s`: every prefill-side term above, times
//!   `kv_block_size * compute_scale / prefill_tps` seconds per block -- the
//!   prefill this request waits for before its first token.
//! * `queue_wait_s` (switch `queue_wait`): a worker runs at most
//!   `max_batch_size` sequences; past that, requests queue for a slot. If the
//!   router already has `a` requests in flight there, `a + 1 - max_batch_size`
//!   must leave first, and a full batch frees a slot every
//!   `output_tokens * step(full batch) / max_batch_size` seconds.
//! * Interference with the sequences sharing the worker (switch
//!   `interference`), the dominant kind on each worker:
//!   * `prefill_stall_s`, aggregated workers: prefill and decode share engine
//!     steps, so while this prompt's uncached tokens are computed every
//!     sequence decoding there waits too. Cost = sequences in the batch *
//!     uncached prefill seconds.
//!   * `batch_slowdown_s`, decode stage: no prefill there, but each extra
//!     sequence makes every decode step `decode_batch_slope` longer. Cost =
//!     sequences in the batch times
//!     `output_tokens * compute_scale / decode_tps * decode_batch_slope`:
//!     what the batch adds to this answer's decode time, which is also what
//!     this answer adds to theirs.
//! * `decode_s` (weight `decode_time_weight`, default 0): the time to
//!   generate the answer in the batch it would join,
//!   `output_tokens * compute_scale / decode_tps * (1 + decode_batch_slope * others)`.
//!
//! Why the answer's decode time is left out by default: once tokens stream, a
//! slower stream hurts far less than a late first token, and the decode time
//! is large (seconds per answer) next to the waiting terms, so counting it
//! makes fast cards win even when requests must queue for them. Only its
//! load-dependent part enters, as `batch_slowdown_s` at the decode stage
//! (with `decode_time_weight = 1`, `decode_s` holds this answer's own
//! slowdown and `batch_slowdown_s` reads as the one it causes the others).
//! Measured on `burst-overload`: with
//! `decode_time_weight = 1` and neither `queue_wait` nor `interference`,
//! kv-plus meets the SLA for about 65% of requests on average over ten
//! seeds (kv: 89%, default kv-plus: 92%); on the preset's own seed it puts
//! six times as many requests on the RTX 4090s as on the 3090s.
//!
//! Why `batch_slowdown_s` only at the decode stage: on an aggregated worker
//! the prefill stall is the far larger interference and is priced instead.
//! Adding the batch slowdown there as well tilted work further towards the
//! fast cards and lowered `burst-overload`'s SLA ok by about two points.
//!
//! What the estimate ignores: slots also stay busy while a sequence
//! prefills or waits for its KV transfer, and prefill steps slow decoding,
//! so a busy card frees slots more slowly than the formula says; output
//! lengths vary (`assumed_output_tokens` is a mean); the engine's chunked
//! prefill and step overhead are not visible to the router.

use lab_types::{GpuSpec, ModelSpec};

/// The knobs that enter Dynamo's formula.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostWeights {
    pub overlap_score_credit: f64,
    pub prefill_load_scale: f64,
    pub decode_active_request_weight: f64,
}

impl Default for CostWeights {
    /// Dynamo's defaults.
    fn default() -> Self {
        Self { overlap_score_credit: 1.0, prefill_load_scale: 1.0, decode_active_request_weight: 0.0 }
    }
}

/// What the router knows about one candidate, in blocks.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CandidateLoad {
    /// Prompt tokens the worker still owes for requests already sent to it,
    /// divided by the block size (fractional).
    pub active_prefill_blocks: f64,
    /// This request's prompt tokens / block size (fractional: Dynamo divides
    /// tokens by the block size, so a partial last block counts partially).
    pub incoming_prompt_blocks: f64,
    /// Leading prompt blocks the indexer says the worker caches.
    pub overlap_blocks: f64,
    /// Distinct blocks pinned by requests in flight on the worker.
    pub active_decode_blocks: f64,
    /// Blocks this request would add to those (its blocks not already pinned
    /// there, plus its partial last block).
    pub incoming_active_blocks: f64,
    /// Requests in flight on the worker (excluding this one).
    pub active_requests: f64,
}

/// Which parts of the formula apply to a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// The worker will prefill *and* decode (aggregated, or a decode worker
    /// prefilling locally): the whole formula.
    Full,
    /// Prefill-only worker in a disaggregated deployment: Dynamo's prefill
    /// router tracks no active blocks, so only the prefill term applies.
    PrefillOnly,
    /// Decode stage of a disaggregated request: the prompt is already
    /// computed, so no prefill term and no overlap credit.
    DecodeOnly,
}

impl Shape {
    fn has_prefill(self) -> bool {
        matches!(self, Shape::Full | Shape::PrefillOnly)
    }
    fn has_decode(self) -> bool {
        matches!(self, Shape::Full | Shape::DecodeOnly)
    }
}

/// A cost and the named terms that add up to it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cost {
    pub total: f64,
    pub terms: Vec<(&'static str, f64)>,
}

impl Cost {
    /// Append a term that is part of the sum.
    pub fn add(&mut self, name: &'static str, value: f64) {
        self.total += value;
        self.terms.push((name, value));
    }
}

/// The prefill side, split so the parts add up: returns the terms and
/// `adjusted_prefill_blocks`.
fn prefill_terms(load: &CandidateLoad, w: &CostWeights) -> ([(&'static str, f64); 4], f64) {
    let raw = load.active_prefill_blocks + load.incoming_prompt_blocks;
    let credit = w.overlap_score_credit * load.overlap_blocks;
    let adjusted = (raw - credit).max(0.0);
    let clamp = adjusted - (raw - credit);
    let s = w.prefill_load_scale;
    (
        [
            ("active_prefill_blocks", s * load.active_prefill_blocks),
            ("incoming_prompt_blocks", s * load.incoming_prompt_blocks),
            ("overlap_credit", -s * credit),
            ("prefill_clamp", s * clamp),
        ],
        adjusted,
    )
}

/// Dynamo's cost (module docs). `total` is computed from the formula
/// itself; the terms are the same quantity split for display.
pub fn dynamo_cost(load: &CandidateLoad, w: &CostWeights, shape: Shape) -> Cost {
    let mut terms = Vec::with_capacity(7);
    let mut total = 0.0;
    if shape.has_prefill() {
        let (parts, adjusted) = prefill_terms(load, w);
        terms.extend(parts);
        total += w.prefill_load_scale * adjusted;
    }
    if shape.has_decode() {
        let potential_decode_blocks = load.active_decode_blocks + load.incoming_active_blocks;
        let active_request_blocks = w.decode_active_request_weight * load.active_requests;
        terms.push(("active_decode_blocks", load.active_decode_blocks));
        terms.push(("incoming_active_blocks", load.incoming_active_blocks));
        terms.push(("active_request_blocks", active_request_blocks));
        total += potential_decode_blocks + active_request_blocks;
    }
    Cost { total, terms }
}

/// How fast one card runs the served model, from the same numbers the
/// engine's `LinearPerfModel` uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CardSpeed {
    /// Seconds to prefill one prompt token.
    pub prefill_s_per_token: f64,
    /// Seconds per decode step with a batch of one.
    pub decode_s_per_token: f64,
    /// Step slowdown per extra sequence in the batch.
    pub decode_batch_slope: f64,
    /// Seconds to encode one image.
    pub encode_s_per_image: f64,
}

impl CardSpeed {
    pub fn of(gpu: &GpuSpec, model: &ModelSpec) -> Self {
        // A misconfigured 0 tokens/s card becomes "very slow", not a NaN.
        let rate = |x: f64| if x.is_finite() && x > 0.0 { x } else { 1e-9 };
        let s = if model.compute_scale.is_finite() && model.compute_scale > 0.0 { model.compute_scale } else { 1.0 };
        Self {
            prefill_s_per_token: s / rate(gpu.prefill_tps),
            decode_s_per_token: s / rate(gpu.decode_tps),
            decode_batch_slope: gpu.decode_batch_slope.max(0.0),
            encode_s_per_image: 1.0 / rate(gpu.encode_ips),
        }
    }
}

/// What kv-plus's seconds model knows about one candidate card.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SecondsModel {
    pub block_size: u32,
    pub speed: CardSpeed,
    /// `WorkerInfo::max_batch_size` (at least 1).
    pub max_batch: f64,
    /// Answer length: the request's hint or `assumed_output_tokens`.
    pub output_tokens: f64,
    pub queue_wait: bool,
    pub interference: bool,
    pub decode_time_weight: f64,
}

impl SecondsModel {
    /// Seconds per decode step with `others` other sequences in the batch.
    pub fn step_s(&self, others: f64) -> f64 {
        self.speed.decode_s_per_token * (1.0 + self.speed.decode_batch_slope * others)
    }

    /// How often a full batch frees a slot: `max_batch` answers finish every
    /// `output_tokens` full-batch steps.
    pub fn slot_s(&self) -> f64 {
        self.output_tokens * self.step_s(self.max_batch - 1.0) / self.max_batch
    }
}

/// `kv-plus` with card-speed normalisation (module docs). Every term is in
/// seconds; they sum to the total.
pub fn seconds_cost(load: &CandidateLoad, w: &CostWeights, shape: Shape, m: &SecondsModel) -> Cost {
    let mut cost = Cost::default();
    let s_per_block = m.block_size as f64 * m.speed.prefill_s_per_token;
    if shape.has_prefill() {
        let (parts, _) = prefill_terms(load, w);
        let names = ["active_prefill_s", "incoming_prompt_s", "overlap_credit_s", "prefill_clamp_s"];
        for (name, (_, blocks)) in names.into_iter().zip(parts) {
            cost.add(name, blocks * s_per_block);
        }
    }
    if shape.has_decode() {
        let max_batch = m.max_batch.max(1.0);
        // Sequences that will share the batch with this one.
        let others = load.active_requests.min(max_batch - 1.0).max(0.0);
        if m.queue_wait {
            let ahead = (load.active_requests + 1.0 - max_batch).max(0.0);
            cost.add("queue_wait_s", ahead * m.slot_s());
        }
        if m.interference {
            if shape == Shape::Full {
                // Physical uncached tokens: the credit knob weighs the prefill
                // term, it does not change how long the GPU computes.
                let uncached_blocks = (load.incoming_prompt_blocks - load.overlap_blocks).max(0.0);
                cost.add("prefill_stall_s", others * uncached_blocks * s_per_block);
            } else {
                // Each extra sequence makes every step `slope * step(1)`
                // longer: ours slows the others' tokens, and theirs ours,
                // by the same amount over the answer.
                let per_token = m.speed.decode_s_per_token * m.speed.decode_batch_slope;
                cost.add("batch_slowdown_s", others * m.output_tokens * per_token);
            }
        }
        if m.decode_time_weight > 0.0 {
            cost.add("decode_s", m.decode_time_weight * m.output_tokens * m.step_s(others));
        }
    }
    cost
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn sum(c: &Cost) -> f64 {
        c.terms.iter().map(|t| t.1).sum()
    }

    fn get(c: &Cost, name: &str) -> f64 {
        c.terms.iter().find(|t| t.0 == name).map(|t| t.1).unwrap()
    }

    /// Block size 16. The worker owes 320 prompt tokens (20 blocks); our
    /// prompt is 800 tokens (50 blocks), 30 of them cached there; it pins 100
    /// blocks and our request would add 20 more; 4 requests in flight.
    fn example() -> CandidateLoad {
        CandidateLoad {
            active_prefill_blocks: 320.0 / 16.0,
            incoming_prompt_blocks: 800.0 / 16.0,
            overlap_blocks: 30.0,
            active_decode_blocks: 100.0,
            incoming_active_blocks: 20.0,
            active_requests: 4.0,
        }
    }

    #[test]
    fn dynamo_defaults_by_hand() {
        // raw = 20 + 50 = 70; adjusted = 70 - 1*30 = 40; decode = 100 + 20;
        // requests = 0 * 4; cost = 1*40 + 120 + 0 = 160.
        let c = dynamo_cost(&example(), &CostWeights::default(), Shape::Full);
        assert!(close(c.total, 160.0));
        assert!(close(sum(&c), c.total));
        assert!(close(get(&c, "overlap_credit"), -30.0));
        assert!(close(get(&c, "prefill_clamp"), 0.0));
    }

    #[test]
    fn dynamo_tuned_by_hand() {
        // credit 0.5, scale 2, request weight 8:
        // adjusted = 70 - 15 = 55 -> 110; decode 120; requests 32 -> 262.
        let w = CostWeights { overlap_score_credit: 0.5, prefill_load_scale: 2.0, decode_active_request_weight: 8.0 };
        let c = dynamo_cost(&example(), &w, Shape::Full);
        assert!(close(c.total, 262.0));
        assert!(close(sum(&c), c.total));
        assert!(close(get(&c, "active_request_blocks"), 32.0));
    }

    #[test]
    fn credit_beyond_the_work_is_clamped() {
        // credit 3: 70 - 90 = -20 -> 0. Terms: 20 + 50 - 90 + 20 = 0.
        let w = CostWeights { overlap_score_credit: 3.0, ..Default::default() };
        let c = dynamo_cost(&example(), &w, Shape::Full);
        assert!(close(c.total, 120.0));
        assert!(close(get(&c, "prefill_clamp"), 20.0));
        assert!(close(sum(&c), c.total));
    }

    #[test]
    fn disaggregated_shapes() {
        let w = CostWeights::default();
        let p = dynamo_cost(&example(), &w, Shape::PrefillOnly);
        assert!(close(p.total, 40.0));
        assert_eq!(p.terms.len(), 4);
        let d = dynamo_cost(&example(), &w, Shape::DecodeOnly);
        assert!(close(d.total, 120.0), "overlap gives no credit at decode");
        assert_eq!(d.terms.len(), 3);
    }

    fn model_4090(max_batch: f64) -> SecondsModel {
        let gpu = crate::testkit::gpu("rtx-4090"); // 10k prefill tok/s, 110 decode tok/s, slope 0.03
        let mut model = crate::testkit::model();
        model.compute_scale = 2.0;
        SecondsModel {
            block_size: 16,
            speed: CardSpeed::of(&gpu, &model),
            max_batch,
            output_tokens: 100.0,
            queue_wait: true,
            interference: true,
            decode_time_weight: 0.0,
        }
    }

    #[test]
    fn seconds_by_hand() {
        // Batch cap far away: no queue. 4 sequences in flight.
        let m = model_4090(32.0);
        let c = seconds_cost(&example(), &CostWeights::default(), Shape::Full, &m);
        // prefill: 40 blocks * 16 tok * 2 / 10_000 = 0.128 s
        // stall: 4 others * 20 uncached blocks * 16 tok * 2 / 10_000 = 0.256 s
        assert!(close(get(&c, "active_prefill_s") + get(&c, "incoming_prompt_s") + get(&c, "overlap_credit_s"), 0.128));
        assert!(close(get(&c, "prefill_stall_s"), 0.256));
        assert!(close(get(&c, "queue_wait_s"), 0.0));
        assert!(close(c.total, 0.128 + 0.256));
        assert!(close(sum(&c), c.total));
        assert!(c.terms.iter().all(|t| t.0 != "decode_s"), "weight 0: no decode term");
        // With decode_time_weight 0.5: + 0.5 * 100 tok * 2 / 110 * (1 + 0.03 * 4).
        let half = SecondsModel { decode_time_weight: 0.5, ..m };
        let c = seconds_cost(&example(), &CostWeights::default(), Shape::Full, &half);
        assert!(close(get(&c, "decode_s"), 0.5 * 100.0 * 2.0 / 110.0 * 1.12));
        let zero = GpuSpec { prefill_tps: 0.0, ..crate::testkit::gpu("rtx-4090") };
        assert!(CardSpeed::of(&zero, &crate::testkit::model()).prefill_s_per_token.is_finite());
    }

    #[test]
    fn queue_wait_starts_at_the_batch_cap() {
        // Cap 4: with 4 in flight we are 1st in the queue, with 6 the 3rd.
        let m = model_4090(4.0);
        // A full batch: 100 tok * 2 / 110 * (1 + 0.03 * 3) s per answer, 4 answers at once.
        let slot = 100.0 * 2.0 / 110.0 * 1.09 / 4.0;
        assert!(close(m.slot_s(), slot));
        for (in_flight, ahead) in [(2.0, 0.0), (3.0, 0.0), (4.0, 1.0), (6.0, 3.0)] {
            let load = CandidateLoad { active_requests: in_flight, ..example() };
            let c = seconds_cost(&load, &CostWeights::default(), Shape::DecodeOnly, &m);
            assert!(close(get(&c, "queue_wait_s"), ahead * slot), "{in_flight} in flight");
            assert!(c.terms.iter().all(|t| t.0 != "prefill_stall_s"), "no prefill at the decode stage");
            // Decode stage interference: others * 100 tok * 2/110 s * 0.03,
            // with at most 3 others in a batch of 4.
            let others = f64::min(in_flight, 3.0);
            assert!(close(get(&c, "batch_slowdown_s"), others * 100.0 * 2.0 / 110.0 * 0.03));
            assert!(close(sum(&c), c.total));
        }
        // The stall counts only the sequences that fit in the batch with us.
        let load = CandidateLoad { active_requests: 6.0, ..example() };
        let c = seconds_cost(&load, &CostWeights::default(), Shape::Full, &m);
        assert!(close(get(&c, "prefill_stall_s"), 3.0 * 20.0 * 16.0 * 2.0 / 10_000.0));
        // Prefill-only workers: neither term.
        let c = seconds_cost(&load, &CostWeights::default(), Shape::PrefillOnly, &m);
        assert_eq!(c.terms.len(), 4);
        // Switched off: gone.
        let off = SecondsModel { queue_wait: false, interference: false, ..m };
        assert!(close(seconds_cost(&load, &CostWeights::default(), Shape::Full, &off).total, 0.128));
    }

    /// The formula as specified: `max(0, raw - credit * overlap)`. Above
    /// credit 1 the discount also eats the work already queued on the worker,
    /// and every worker whose discount exceeds its work is clamped to the
    /// same 0 -- a full hit and a partial hit can no longer be told apart.
    #[test]
    fn credit_above_one_erases_differences() {
        // 100-block prompt; worker A caches 90 blocks (the history), B 30
        // (the system prompt) and owes 20 blocks of other prefill.
        let a = CandidateLoad { incoming_prompt_blocks: 100.0, overlap_blocks: 90.0, ..Default::default() };
        let b = CandidateLoad { active_prefill_blocks: 20.0, overlap_blocks: 30.0, ..a };
        let prefill = |l: &CandidateLoad, credit: f64| {
            let w = CostWeights { overlap_score_credit: credit, ..Default::default() };
            dynamo_cost(l, &w, Shape::PrefillOnly).total
        };
        assert_eq!((prefill(&a, 1.0), prefill(&b, 1.0)), (10.0, 90.0)); // A clearly better
        assert_eq!((prefill(&a, 2.0), prefill(&b, 2.0)), (0.0, 60.0)); // A's own 10 blocks are gone
        assert_eq!((prefill(&a, 4.0), prefill(&b, 4.0)), (0.0, 0.0)); // tie: B's 20 queued blocks vanished too
    }
}
