//! Workload generator: when sessions arrive, what each turn's prompt looks
//! like, how long answers are.
//!
//! A *session* is a conversation. Every turn re-sends the whole history
//! (that is how chat APIs work: the server is stateless), so the prompt of
//! turn k starts with the prompt + answer of turn k-1. That growing shared
//! prefix -- plus system prompts and documents shared *across* sessions -- is
//! what a prefix (KV) cache can reuse, and what KV-aware routing exploits.
//!
//! Tokens are synthetic `u32`s. Pool items (system prompts, documents,
//! images) are generated from the scenario seed and their pool index, so the
//! same item always yields the same tokens and therefore the same KV block
//! hashes on every worker.

use crate::sampling::{self, derive_seed, mix64, rng_for, streams, Rng, Zipf};
use lab_types::kv::{chain_hash, local_block_hash};
use lab_types::*;
use rand_core::RngCore;
use std::sync::Arc;

/// A pool of reusable items with Zipf popularity and pre-sampled lengths.
struct PoolRt {
    zipf: Zipf,
    /// Token length of each item (empty for image pools).
    lens: Vec<u32>,
    /// Seed namespace of this pool's items.
    stream: u64,
    class: u32,
}

impl PoolRt {
    fn new(seed: u64, pool: &Pool, stream: u64, class: u32, with_lens: bool) -> Self {
        let lens = if with_lens {
            (0..pool.count)
                .map(|k| {
                    // Each item's length comes from its own stream, so it does
                    // not depend on which item happened to be used first.
                    let mut r = rng_for(seed, stream, item_key(class, k) ^ 0x5EED);
                    match &pool.tokens {
                        Some(d) => sampling::sample_count(d, &mut r, 1),
                        None => 0,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        Self { zipf: Zipf::new(pool.count, pool.zipf_s), lens, stream, class }
    }

    fn item_seed(&self, seed: u64, item: u32) -> u64 {
        derive_seed(seed, self.stream, item_key(self.class, item))
    }
}

fn item_key(class: u32, item: u32) -> u64 {
    ((class as u64) << 32) | item as u64
}

/// Deterministic token `i` of the item whose seed is `item_seed`.
fn item_token(item_seed: u64, i: u32) -> u32 {
    (mix64(item_seed ^ (i as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93)) >> 32) as u32
}

struct ClassRt {
    name: Arc<str>,
    cfg: TrafficClass,
    sys: Option<PoolRt>,
    docs: Option<PoolRt>,
    images: Option<PoolRt>,
}

/// One conversation in progress.
pub(crate) struct Session {
    pub class: u32,
    rng: Rng,
    pub turns_total: u32,
    /// Turns started so far.
    pub turn: u32,
    /// Tokens in the history (all previous prompts + answers).
    len: u32,
    /// Tokens of the trailing, not yet full, KV block.
    tail: Vec<u32>,
    /// Sequence hashes of every full block of the history.
    hashes: Vec<BlockHash>,
    image_ids: Arc<[u64]>,
    /// Token offset where the images start in the history.
    images_start: u32,
}

impl Session {
    fn push_token(&mut self, t: u32, bs: usize) {
        self.tail.push(t);
        self.len += 1;
        if self.tail.len() == bs {
            let h = chain_hash(self.hashes.last().copied(), local_block_hash(&self.tail));
            self.hashes.push(h);
            self.tail.clear();
        }
    }
}

/// Everything the engine needs to create the request for one turn.
pub(crate) struct TurnSpec {
    pub turn: u32,
    pub prompt_tokens: u32,
    pub output_tokens: u32,
    /// Hashes of the prompt's full blocks (what the router sees).
    pub prompt_hashes: Arc<[BlockHash]>,
    /// Hashes of the full blocks of prompt + answer (what the KV cache will
    /// hold once the request finishes).
    pub all_hashes: Arc<[BlockHash]>,
    pub image_ids: Arc<[u64]>,
    pub images_start: u32,
    /// Pause after this turn's answer before the next turn is sent.
    pub think_time_us: u64,
}

pub(crate) struct Workload {
    seed: u64,
    classes: Vec<ClassRt>,
    class_cdf: Vec<f64>,
    arrival: Arrival,
    /// Upper bound of the (unscaled) arrival rate, for thinning.
    max_rate: f64,
    arrival_rng: Rng,
    last_arrival_us: SimTime,
    block_size: usize,
    max_context: u32,
    tokens_per_image: u32,
}

impl Workload {
    pub fn new(s: &Scenario) -> Self {
        let seed = s.seed;
        let classes: Vec<ClassRt> = s
            .workload
            .classes
            .iter()
            .enumerate()
            .map(|(ci, c)| {
                let ci = ci as u32;
                ClassRt {
                    name: Arc::from(c.name.as_str()),
                    cfg: c.clone(),
                    sys: (c.system_prompts.count > 0)
                        .then(|| PoolRt::new(seed, &c.system_prompts, streams::SYSTEM_PROMPT, ci, true)),
                    docs: c.docs.as_ref().map(|d| PoolRt::new(seed, &d.pool, streams::DOC, ci, true)),
                    images: c.images.as_ref().map(|im| PoolRt::new(seed, &im.pool, streams::IMAGE, ci, false)),
                }
            })
            .collect();
        let mut acc = 0.0;
        let class_cdf = classes
            .iter()
            .map(|c| {
                acc += c.cfg.weight.max(0.0);
                acc
            })
            .collect();
        let max_rate = match &s.workload.arrival {
            Arrival::Poisson { rate } | Arrival::Constant { rate } => *rate,
            Arrival::Ramp { from, to, .. } => from.max(*to),
            Arrival::Bursty { base, burst, .. } => base.max(*burst),
            Arrival::Steps { steps } => steps.iter().map(|s| s.rate).fold(0.0, f64::max),
        };
        Self {
            seed,
            classes,
            class_cdf,
            arrival: s.workload.arrival.clone(),
            max_rate,
            arrival_rng: rng_for(seed, streams::ARRIVALS, 0),
            last_arrival_us: 0,
            block_size: s.engine.kv_block_size as usize,
            max_context: s.model.max_context_tokens,
            tokens_per_image: s.model.vision.as_ref().map(|v| v.tokens_per_image).unwrap_or(0),
        }
    }

    pub fn class_name(&self, class: u32) -> &Arc<str> {
        &self.classes[class as usize].name
    }

    /// Session arrival rate (sessions/s, unscaled) at simulated time `t_s`.
    pub fn rate_at(&self, t_s: f64) -> f64 {
        match &self.arrival {
            Arrival::Poisson { rate } | Arrival::Constant { rate } => *rate,
            Arrival::Ramp { from, to, over_s } => {
                if *over_s <= 0.0 || t_s >= *over_s {
                    *to
                } else {
                    from + (to - from) * t_s / over_s
                }
            }
            Arrival::Bursty { base, burst, period_s, duty } => {
                // Each period starts calm and ends with the burst.
                let phase = (t_s / period_s).fract();
                if phase >= 1.0 - duty {
                    *burst
                } else {
                    *base
                }
            }
            Arrival::Steps { steps } => {
                steps.iter().take_while(|s| s.at_s <= t_s).last().map(|s| s.rate).unwrap_or(0.0)
            }
        }
    }

    /// True if the rate is zero from `t_s` on, forever.
    fn silent_forever_after(&self, t_s: f64) -> bool {
        match &self.arrival {
            Arrival::Poisson { rate } | Arrival::Constant { rate } => *rate <= 0.0,
            Arrival::Ramp { to, over_s, .. } => t_s >= *over_s && *to <= 0.0,
            Arrival::Bursty { base, burst, .. } => *base <= 0.0 && *burst <= 0.0,
            Arrival::Steps { steps } => steps.iter().all(|s| s.at_s <= t_s) && self.rate_at(t_s) <= 0.0,
        }
    }

    /// Time of the next session arrival after `now`, or None if there will
    /// be none before `horizon_us`. `scale` multiplies the rate.
    pub fn next_arrival(&mut self, now: SimTime, scale: f64, horizon_us: Option<SimTime>) -> Option<SimTime> {
        if scale.is_nan() || scale <= 0.0 || self.max_rate.is_nan() || self.max_rate <= 0.0 {
            return None;
        }
        let horizon = horizon_us.unwrap_or(SimTime::MAX);
        let t = match &self.arrival {
            // (Gaps are at least 1 us so that time always advances.)
            Arrival::Constant { rate } => {
                let gap = ((1e6 / (rate * scale)).round() as u64).max(1);
                self.last_arrival_us.saturating_add(gap).max(now)
            }
            Arrival::Poisson { rate } => {
                let gap = (sampling::exponential(&mut self.arrival_rng, 1.0 / (rate * scale)) * 1e6) as u64;
                now.saturating_add(gap.max(1))
            }
            _ => {
                // Time-varying Poisson by thinning (Lewis & Shedler): propose
                // at the peak rate, accept with probability rate(t) / peak.
                let peak = self.max_rate * scale;
                let mut t_s = now as f64 / 1e6;
                let mut accepted = None;
                for _ in 0..1_000_000 {
                    t_s += sampling::exponential(&mut self.arrival_rng, 1.0 / peak);
                    if t_s * 1e6 >= horizon as f64 {
                        break;
                    }
                    if sampling::uniform01(&mut self.arrival_rng) * peak < self.rate_at(t_s) * scale {
                        accepted = Some(((t_s * 1e6) as u64).max(now + 1));
                        break;
                    }
                    if self.silent_forever_after(t_s) {
                        break;
                    }
                }
                accepted?
            }
        };
        (t < horizon).then_some(t)
    }

    /// Record that a session arrived at `t` (for constant-rate spacing).
    pub fn note_arrival(&mut self, t: SimTime) {
        self.last_arrival_us = t;
    }

    pub fn new_session(&self, id: SessionId) -> Session {
        let mut rng = rng_for(self.seed, streams::SESSION, id.0);
        let total = *self.class_cdf.last().unwrap_or(&0.0);
        let x = sampling::uniform01(&mut rng) * total;
        let class = self.class_cdf.partition_point(|&c| c <= x).min(self.classes.len() - 1);
        let c = &self.classes[class];
        let turns_total = sampling::sample_count(&c.cfg.turns, &mut rng, 1);
        let image_ids: Arc<[u64]> = match (&c.images, &c.cfg.images) {
            (Some(pool), Some(cfg)) => {
                let n = sampling::sample_count(&cfg.per_session, &mut rng, 0);
                (0..n).map(|_| pool.item_seed(self.seed, pool.zipf.sample(&mut rng))).collect()
            }
            _ => Arc::from(Vec::new()),
        };
        Session {
            class: class as u32,
            rng,
            turns_total,
            turn: 0,
            len: 0,
            tail: Vec::with_capacity(self.block_size),
            hashes: Vec::new(),
            image_ids,
            images_start: 0,
        }
    }

    /// Build the next turn of `s`, or None if the session is over (all turns
    /// done, or the prompt would not fit in the model's context window).
    pub fn next_turn(&self, s: &mut Session) -> Option<TurnSpec> {
        let k = s.turn + 1;
        if k > s.turns_total {
            return None;
        }
        let c = &self.classes[s.class as usize];
        let bs = self.block_size;

        // 1. Decide the shape of the turn (lengths only).
        let sys_item = if k == 1 { c.sys.as_ref().map(|p| p.zipf.sample(&mut s.rng)) } else { None };
        let n_docs = match &c.cfg.docs {
            Some(d) => sampling::sample_count(&d.per_turn, &mut s.rng, 0),
            None => 0,
        };
        let docs: Vec<u32> = match &c.docs {
            Some(p) => (0..n_docs).map(|_| p.zipf.sample(&mut s.rng)).collect(),
            None => Vec::new(),
        };
        let user_len = sampling::sample_count(&c.cfg.user_tokens, &mut s.rng, 1);
        let mut out_len = sampling::sample_count(&c.cfg.output_tokens, &mut s.rng, 1);
        let think_s = sampling::sample(&c.cfg.think_time_s, &mut s.rng).max(0.0);

        let sys_len = match (&c.sys, sys_item) {
            (Some(p), Some(i)) => p.lens[i as usize],
            _ => 0,
        };
        let img_len = if k == 1 { s.image_ids.len() as u32 * self.tokens_per_image } else { 0 };
        let docs_len: u32 = match &c.docs {
            Some(p) => docs.iter().map(|&d| p.lens[d as usize]).sum(),
            None => 0,
        };
        let prompt = s.len as u64 + sys_len as u64 + img_len as u64 + docs_len as u64 + user_len as u64;
        if prompt >= self.max_context as u64 {
            return None;
        }
        let prompt = prompt as u32;
        out_len = out_len.min(self.max_context - prompt).max(1);

        // 2. Generate the tokens (this extends the session's hash chain).
        if let (Some(p), Some(i)) = (&c.sys, sys_item) {
            let seed = p.item_seed(self.seed, i);
            for t in 0..sys_len {
                s.push_token(item_token(seed, t), bs);
            }
        }
        if k == 1 {
            s.images_start = s.len;
            for idx in 0..s.image_ids.len() {
                let id = s.image_ids[idx];
                for t in 0..self.tokens_per_image {
                    s.push_token(item_token(id, t), bs);
                }
            }
        }
        if let Some(p) = &c.docs {
            for &d in &docs {
                let seed = p.item_seed(self.seed, d);
                for t in 0..p.lens[d as usize] {
                    s.push_token(item_token(seed, t), bs);
                }
            }
        }
        for _ in 0..user_len {
            let t = s.rng.next_u32();
            s.push_token(t, bs);
        }
        debug_assert_eq!(s.len, prompt);
        let prompt_hashes: Arc<[BlockHash]> = Arc::from(&s.hashes[..prompt as usize / bs]);
        // The answer the "model" will produce, fixed now so its KV blocks
        // have well-defined hashes (the next turn re-sends it).
        for _ in 0..out_len {
            let t = s.rng.next_u32();
            s.push_token(t, bs);
        }
        let all_hashes: Arc<[BlockHash]> = Arc::from(&s.hashes[..]);
        s.turn = k;
        Some(TurnSpec {
            turn: k,
            prompt_tokens: prompt,
            output_tokens: out_len,
            prompt_hashes,
            all_hashes,
            image_ids: s.image_ids.clone(),
            images_start: s.images_start,
            think_time_us: (think_s * 1e6).round() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::parse_scenario_toml;

    const S: &str = r#"
name = "w"
gateway = "gw"
seed = 3
[model]
name = "m"
weights_gb = 5.0
kv_bytes_per_token = 1000
max_context_tokens = 100000
[[nodes]]
name = "gw"
[[links]]
a = "gw"
b = "gw2"
bandwidth_gbps = 1.0
latency_us = 1
[[nodes]]
name = "gw2"
[workload]
arrival = { kind = "poisson", rate = 2.0 }
[[workload.classes]]
name = "chat"
system_prompts = { count = 1, tokens = { dist = "fixed", value = 100 } }
turns = { dist = "fixed", value = 3 }
user_tokens = { dist = "fixed", value = 10 }
output_tokens = { dist = "fixed", value = 20 }
think_time_s = { dist = "fixed", value = 1.0 }
[router]
kind = "x"
"#;

    #[test]
    fn turns_extend_the_history() {
        let sc = parse_scenario_toml(S).unwrap();
        let w = Workload::new(&sc);
        let mut s = w.new_session(SessionId(0));
        let t1 = w.next_turn(&mut s).unwrap();
        assert_eq!((t1.prompt_tokens, t1.output_tokens), (110, 20));
        assert_eq!(t1.prompt_hashes.len(), 110 / 32);
        assert_eq!(t1.all_hashes.len(), 130 / 32);
        let t2 = w.next_turn(&mut s).unwrap();
        assert_eq!(t2.prompt_tokens, 140);
        // Turn 2's prompt starts with turn 1's prompt + answer.
        assert_eq!(t2.prompt_hashes[..t1.all_hashes.len()], t1.all_hashes[..]);
        assert!(w.next_turn(&mut s).is_some());
        assert!(w.next_turn(&mut s).is_none(), "3 turns only");

        // Same system prompt for every session -> shared first blocks;
        // different user messages -> divergence after it.
        let mut s2 = w.new_session(SessionId(1));
        let u1 = w.next_turn(&mut s2).unwrap();
        assert_eq!(u1.prompt_hashes[..3], t1.prompt_hashes[..3]);
        assert_ne!(u1.all_hashes[3], t1.all_hashes[3]);
    }

    #[test]
    fn rates() {
        let mut sc = parse_scenario_toml(S).unwrap();
        sc.workload.arrival = Arrival::Bursty { base: 1.0, burst: 10.0, period_s: 10.0, duty: 0.2 };
        let w = Workload::new(&sc);
        assert_eq!(w.rate_at(1.0), 1.0);
        assert_eq!(w.rate_at(8.5), 10.0);
        assert_eq!(w.rate_at(11.0), 1.0);
        sc.workload.arrival = Arrival::Steps {
            steps: vec![RateStep { at_s: 5.0, rate: 2.0 }, RateStep { at_s: 10.0, rate: 0.0 }],
        };
        let mut w = Workload::new(&sc);
        assert_eq!(w.rate_at(1.0), 0.0);
        assert_eq!(w.rate_at(6.0), 2.0);
        // Arrivals only inside [5, 10).
        let mut t = 0;
        let mut n = 0;
        while let Some(nt) = w.next_arrival(t, 1.0, None) {
            assert!((5_000_000..10_000_000).contains(&nt), "{nt}");
            t = nt;
            n += 1;
        }
        assert!(n > 2);
    }
}
