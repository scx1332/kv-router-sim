//! Small builders for `RouteExplain`, the "why did it go there" table the
//! dashboard shows for every decision: one row per eligible worker, with the
//! cost and the named terms it is made of.

use crate::eligibility::{stage_name, Pool};
use lab_types::*;

/// One row of the table.
pub fn row(worker: WorkerId, overlap_blocks: u32, cost: f64, terms: &[(&str, f64)]) -> CandidateScore {
    CandidateScore {
        worker,
        overlap_blocks,
        cost,
        terms: terms.iter().map(|&(name, value)| CostTerm { name: name.to_string(), value }).collect(),
        probability: None,
    }
}

/// Fill in selection probabilities (sampling policies), in row order.
pub fn with_probabilities(mut rows: Vec<CandidateScore>, probabilities: Option<&[f64]>) -> Vec<CandidateScore> {
    if let Some(p) = probabilities {
        for (r, &p) in rows.iter_mut().zip(p) {
            r.probability = Some(p);
        }
    }
    rows
}

/// A decision with its explanation.
pub fn assign(policy: &str, worker: WorkerId, candidates: Vec<CandidateScore>, note: String) -> RouteDecision {
    RouteDecision::assign(worker).with_explain(RouteExplain {
        policy: policy.to_string(),
        candidates,
        note: Some(note),
    })
}

/// Rejection because nobody is eligible.
pub fn reject_empty(policy: &str, stage: Stage, pool: &Pool) -> RouteDecision {
    let reason = pool.reject_reason(stage);
    RouteDecision::reject(reason.clone()).with_explain(RouteExplain {
        policy: policy.to_string(),
        candidates: Vec::new(),
        note: Some(format!("{}: {reason}", stage_name(stage))),
    })
}

/// "w3" style list for notes.
pub fn worker_list(workers: &[WorkerId]) -> String {
    workers.iter().map(|w| w.to_string()).collect::<Vec<_>>().join(", ")
}
