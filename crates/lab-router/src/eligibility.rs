//! Who may serve a stage: the candidate pool every policy chooses from.
//!
//! Every policy shares these rules, so a policy only has to decide *which*
//! candidate wins, never *whether* a worker is allowed:
//!
//! | stage | pool (alive workers only, ascending id) |
//! |---|---|
//! | `Encode`  | `Encode` workers |
//! | `Prefill` | no alive `Prefill` worker: `Aggregated` + `Decode` workers (they prefill locally) |
//! |           | otherwise (classic disaggregation): `Prefill` + `Aggregated` workers |
//! |           | ... unless conditional disaggregation is on and the prompt is short: `Aggregated` + `Decode` |
//! | `Decode`  | every worker that `can_decode()` (`Decode`, `Aggregated`) |
//!
//! `Aggregated` workers are full engines that never take part in a
//! prefill -> decode hand-off, so they are always a valid entry point for a
//! request. `Decode` workers *can* prefill, but in the classic flow they only
//! receive KV from prefill workers; letting them prefill short prompts
//! themselves (skipping the KV transfer) is Dynamo's "conditional
//! disaggregation", off by default.

use crate::params::{on, spec, toggle};
use lab_types::*;

/// Index of a stage in per-stage arrays (`[T; 3]`).
pub fn stage_index(stage: Stage) -> usize {
    match stage {
        Stage::Encode => 0,
        Stage::Prefill => 1,
        Stage::Decode => 2,
    }
}

/// Short name for explain notes.
pub fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Encode => "encode",
        Stage::Prefill => "prefill",
        Stage::Decode => "decode",
    }
}

// ------------------------------------------------------------- liveness

/// The router's own view of which workers are up, from `init` and
/// `WorkerStatus` events. A worker is used only if both this view and the
/// engine's `ClusterInfo` say it is alive: routing to a dead worker fails the
/// request, so we err on the side of "dead".
#[derive(Debug, Clone, Default)]
pub struct Liveness {
    alive: Vec<bool>,
}

impl Liveness {
    pub fn init(&mut self, cluster: &ClusterInfo) {
        self.alive = cluster.workers.iter().map(|w| w.alive).collect();
    }

    pub fn len(&self) -> usize {
        self.alive.len()
    }

    pub fn is_empty(&self) -> bool {
        self.alive.is_empty()
    }

    /// Record a status change. Returns `false` for unknown workers.
    pub fn set(&mut self, worker: WorkerId, alive: bool) -> bool {
        match self.alive.get_mut(worker.index()) {
            Some(a) => {
                *a = alive;
                true
            }
            None => false,
        }
    }

    /// The router's own view only (for events, which carry no cluster).
    pub fn believed_alive(&self, worker: WorkerId) -> bool {
        self.alive.get(worker.index()).copied().unwrap_or(true)
    }

    pub fn is_alive(&self, cluster: &ClusterInfo, worker: WorkerId) -> bool {
        let engine_says = cluster.workers.get(worker.index()).is_some_and(|w| w.alive);
        let we_say = self.alive.get(worker.index()).copied().unwrap_or(true);
        engine_says && we_say
    }
}

// --------------------------------------------------- disaggregation knobs

/// Knobs for conditional disaggregation (Dynamo: `--router-conditional-disagg`
/// with the `isl_bounding` policy). Shared by every policy except `template`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisaggKnobs {
    /// 0/1: may short prompts skip the prefill workers?
    pub conditional_disagg: f64,
    /// Prompt tokens still to compute (after the best decode worker's cached
    /// prefix) below which a request prefills locally on a decode worker.
    pub eff_isl_threshold: f64,
}

impl Default for DisaggKnobs {
    fn default() -> Self {
        Self { conditional_disagg: 0.0, eff_isl_threshold: 2048.0 }
    }
}

impl DisaggKnobs {
    pub const CONDITIONAL: &'static str = "conditional_disagg";
    pub const THRESHOLD: &'static str = "conditional_disagg_eff_isl_threshold";

    pub fn specs() -> Vec<ParamSpec> {
        vec![
            toggle(
                Self::CONDITIONAL,
                "Conditional disaggregation (only matters when the cluster has prefill workers). \
                 Off = classic flow: prefill workers prefill, decode workers decode. On = a request \
                 whose new prompt tokens are below the threshold is prefilled directly on a decode \
                 worker, skipping the prefill hop and the KV transfer.",
                false,
            ),
            spec(
                Self::THRESHOLD,
                "With conditional_disagg on: prompts needing fewer new tokens than this (prompt \
                 minus the best decode worker's cached prefix, if the router knows it) prefill \
                 locally on a decode worker. Dynamo's default is 2048.",
                2048.0,
                0.0,
                65_536.0,
                128.0,
            ),
        ]
    }

    pub fn get(&self, name: &str) -> Option<f64> {
        match name {
            Self::CONDITIONAL => Some(self.conditional_disagg),
            Self::THRESHOLD => Some(self.eff_isl_threshold),
            _ => None,
        }
    }

    pub fn store(&mut self, name: &str, value: f64) -> bool {
        match name {
            Self::CONDITIONAL => self.conditional_disagg = value,
            Self::THRESHOLD => self.eff_isl_threshold = value,
            _ => return false,
        }
        true
    }
}

// ------------------------------------------------------------------ pool

/// The candidates for one decision, plus a sentence on why the pool is what
/// it is (shown in the explain note).
#[derive(Debug, Clone, PartialEq)]
pub struct Pool {
    pub workers: Vec<WorkerId>,
    pub why: String,
    /// `true` when the pool is decode-capable workers prefilling locally
    /// although prefill workers exist (conditional disaggregation).
    pub local_prefill: bool,
}

impl Pool {
    pub fn is_empty(&self) -> bool {
        self.workers.is_empty()
    }

    /// Rejection reason for an empty pool.
    pub fn reject_reason(&self, stage: Stage) -> String {
        match stage {
            Stage::Encode => "no alive encode worker".to_string(),
            Stage::Prefill => "no alive worker can prefill".to_string(),
            Stage::Decode => "no alive worker can decode".to_string(),
        }
    }
}

/// Build the candidate pool for `stage`.
///
/// `overlaps` (per worker, in blocks) is the router's belief about cached
/// prefixes, if it has one; conditional disaggregation uses it to discount
/// the cached part of the prompt. Policies without a cache view pass `None`
/// and the whole prompt counts as new.
pub fn pool(
    stage: Stage,
    req: &RouteRequest,
    cluster: &ClusterInfo,
    liveness: &Liveness,
    knobs: &DisaggKnobs,
    overlaps: Option<&[u32]>,
) -> Pool {
    let alive_with = |pred: &dyn Fn(WorkerRole) -> bool| -> Vec<WorkerId> {
        cluster
            .workers
            .iter()
            .filter(|w| pred(w.role) && liveness.is_alive(cluster, w.id))
            .map(|w| w.id)
            .collect()
    };
    match stage {
        Stage::Encode => Pool {
            workers: alive_with(&|r| r.can_encode()),
            why: "encode workers".into(),
            local_prefill: false,
        },
        Stage::Decode => Pool {
            workers: alive_with(&|r| r.can_decode()),
            why: "decode-capable workers (KV will be transferred from the prefill worker)".into(),
            local_prefill: false,
        },
        Stage::Prefill => {
            let has_prefill_workers = cluster
                .workers
                .iter()
                .any(|w| w.role == WorkerRole::Prefill && liveness.is_alive(cluster, w.id));
            let local = |r: WorkerRole| matches!(r, WorkerRole::Aggregated | WorkerRole::Decode);
            if !has_prefill_workers {
                return Pool {
                    workers: alive_with(&local),
                    // Distinguish "this cluster never had prefill workers" from
                    // "they exist but are all dead" so the note does not mislead.
                    why: if cluster.workers.iter().any(|w| w.role == WorkerRole::Prefill) {
                        "all prefill workers are dead: aggregated/decode workers prefill locally".into()
                    } else {
                        "no dedicated prefill workers: aggregated/decode workers prefill locally".into()
                    },
                    local_prefill: false,
                };
            }
            if on(knobs.conditional_disagg) {
                let new_tokens = new_tokens_on_best_decode_worker(req, cluster, liveness, overlaps);
                if (new_tokens as f64) < knobs.eff_isl_threshold {
                    return Pool {
                        workers: alive_with(&local),
                        why: format!(
                            "conditional disagg: {new_tokens} new prompt tokens < threshold {} -> \
                             prefill locally on a decode worker",
                            knobs.eff_isl_threshold
                        ),
                        local_prefill: true,
                    };
                }
            }
            Pool {
                workers: alive_with(&|r| matches!(r, WorkerRole::Prefill | WorkerRole::Aggregated)),
                why: "disaggregated: prefill workers (and aggregated workers, if any)".into(),
                local_prefill: false,
            }
        }
    }
}

/// Prompt tokens the best (most-cached) alive decode worker would still have
/// to compute. Dynamo asks this of the decode worker it would pick; we take
/// the most optimistic decode worker, which needs no load model.
fn new_tokens_on_best_decode_worker(
    req: &RouteRequest,
    cluster: &ClusterInfo,
    liveness: &Liveness,
    overlaps: Option<&[u32]>,
) -> u32 {
    let best_overlap_blocks = overlaps
        .map(|o| {
            cluster
                .workers
                .iter()
                .filter(|w| w.role == WorkerRole::Decode && liveness.is_alive(cluster, w.id))
                .map(|w| o.get(w.id.index()).copied().unwrap_or(0))
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let cached = best_overlap_blocks.saturating_mul(cluster.kv_block_size);
    req.prompt_tokens.saturating_sub(cached)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use WorkerRole::*;

    fn ids(p: &Pool) -> Vec<u32> {
        p.workers.iter().map(|w| w.0).collect()
    }

    fn live(c: &ClusterInfo) -> Liveness {
        let mut l = Liveness::default();
        l.init(c);
        l
    }

    #[test]
    fn aggregated_cluster() {
        let c = star(16, &[Aggregated, Aggregated, Encode], "rtx-4090");
        let l = live(&c);
        let r = request(1, &tokens(1, 100), 16);
        let k = DisaggKnobs::default();
        assert_eq!(ids(&pool(Stage::Encode, &r, &c, &l, &k, None)), vec![2]);
        assert_eq!(ids(&pool(Stage::Prefill, &r, &c, &l, &k, None)), vec![0, 1]);
        assert_eq!(ids(&pool(Stage::Decode, &r, &c, &l, &k, None)), vec![0, 1]);
    }

    #[test]
    fn disaggregated_cluster_classic_and_conditional() {
        let c = star(16, &[Prefill, Prefill, Decode, Decode], "rtx-4090");
        let mut l = live(&c);
        let short = request(1, &tokens(1, 100), 16);
        let long = request(2, &tokens(2, 5000), 16);
        let mut k = DisaggKnobs::default();
        // Classic flow regardless of prompt length.
        assert_eq!(ids(&pool(Stage::Prefill, &short, &c, &l, &k, None)), vec![0, 1]);
        assert_eq!(ids(&pool(Stage::Decode, &short, &c, &l, &k, None)), vec![2, 3]);
        // Conditional disaggregation: short prompts go local.
        k.conditional_disagg = 1.0;
        let p = pool(Stage::Prefill, &short, &c, &l, &k, None);
        assert_eq!(ids(&p), vec![2, 3]);
        assert!(p.local_prefill);
        assert_eq!(ids(&pool(Stage::Prefill, &long, &c, &l, &k, None)), vec![0, 1]);
        // ... unless a decode worker already caches most of the long prompt.
        let overlaps = [0, 0, 0, (5000 - 1000) / 16];
        assert_eq!(ids(&pool(Stage::Prefill, &long, &c, &l, &k, Some(&overlaps))), vec![2, 3]);
        // All prefill workers dead: decode workers prefill locally.
        k.conditional_disagg = 0.0;
        l.set(WorkerId(0), false);
        l.set(WorkerId(1), false);
        assert_eq!(ids(&pool(Stage::Prefill, &long, &c, &l, &k, None)), vec![2, 3]);
        // Nothing alive.
        l.set(WorkerId(2), false);
        l.set(WorkerId(3), false);
        assert!(pool(Stage::Prefill, &long, &c, &l, &k, None).is_empty());
        assert!(pool(Stage::Decode, &long, &c, &l, &k, None).is_empty());
    }

    #[test]
    fn engine_view_and_router_view_must_both_say_alive() {
        let mut c = aggregated(2);
        let l = live(&c);
        c.workers[1].alive = false;
        let r = request(1, &tokens(1, 10), 16);
        assert_eq!(ids(&pool(Stage::Prefill, &r, &c, &l, &DisaggKnobs::default(), None)), vec![0]);
    }
}
