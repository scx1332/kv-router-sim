//! Bounding the event log on its way to the browser.
//!
//! At 1x speed a cluster produces a handful of log events per 100 ms; flat
//! out it can produce tens of thousands. A browser cannot render that, and a
//! WebSocket message per event would swamp it. So between two `events`
//! messages the server collects events in an [`EventBatcher`] with a fixed
//! budget per kind, and reports how many it discarded in `dropped`.
//!
//! The policy, by tier:
//!
//! | tier | events | kept per batch |
//! |---|---|---|
//! | A | `Note`, `WorkerStatus`, `Done` that *failed or was rejected* | all, up to [`TIER_A_CAP`] (first come) |
//! | B | `Done` (completed) | uniform sample of [`DONE_CAP`] |
//! | C | `Routed` | uniform sample of [`ROUTED_CAP`] |
//! | C | `Transfer` | uniform sample of [`TRANSFER_CAP`] |
//!
//! Why: tier A is rare and explains what happened (a worker died, a router
//! was swapped, requests failed) -- losing it would mislead. Completed
//! requests and routing decisions are plentiful and interchangeable, so a
//! uniform sample (reservoir sampling, Algorithm R) keeps the *mix*
//! representative -- e.g. the share of decisions that went to each worker --
//! with bounded memory however many events arrive. Transfers are only
//! animation fodder; at high speed they last microseconds of wall time.
//!
//! Kept events are emitted in their original (simulated-time) order.
//! Sampling is independent per kind, so at high speed the dashboard may see
//! a request's `Done` without its `Routed` and vice versa.

use lab_types::{LogEvent, RequestStatus};

pub const TIER_A_CAP: usize = 200;
pub const DONE_CAP: usize = 100;
pub const ROUTED_CAP: usize = 100;
pub const TRANSFER_CAP: usize = 100;

/// Fixed-size uniform sample of a stream (Algorithm R).
#[derive(Debug)]
struct Reservoir {
    cap: usize,
    seen: u64,
    items: Vec<(u64, LogEvent)>,
}

impl Reservoir {
    fn new(cap: usize) -> Self {
        Self { cap, seen: 0, items: Vec::new() }
    }

    /// Returns true if an event was discarded (the new one or an old one).
    fn push(&mut self, seq: u64, ev: LogEvent, rng: &mut XorShift) -> bool {
        self.seen += 1;
        if self.items.len() < self.cap {
            self.items.push((seq, ev));
            return false;
        }
        // Keep the new event with probability cap / seen, replacing a
        // uniformly chosen old one: every event seen so far is then kept
        // with the same probability.
        let j = rng.below(self.seen);
        if (j as usize) < self.cap {
            self.items[j as usize] = (seq, ev);
        }
        true
    }

    fn drain_into(&mut self, out: &mut Vec<(u64, LogEvent)>) {
        out.append(&mut self.items);
        self.seen = 0;
    }
}

/// Tiny deterministic PRNG for sampling (no need for a crate here).
#[derive(Debug)]
struct XorShift(u64);

impl XorShift {
    fn below(&mut self, n: u64) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x % n.max(1)
    }
}

/// Collects the events of one batch window. See the module docs.
#[derive(Debug)]
pub struct EventBatcher {
    tier_a: Vec<(u64, LogEvent)>,
    done: Reservoir,
    routed: Reservoir,
    transfers: Reservoir,
    seq: u64,
    dropped: u64,
    rng: XorShift,
}

impl Default for EventBatcher {
    fn default() -> Self {
        Self {
            tier_a: Vec::new(),
            done: Reservoir::new(DONE_CAP),
            routed: Reservoir::new(ROUTED_CAP),
            transfers: Reservoir::new(TRANSFER_CAP),
            seq: 0,
            dropped: 0,
            rng: XorShift(0x9E37_79B9_7F4A_7C15),
        }
    }
}

impl EventBatcher {
    pub fn push(&mut self, ev: LogEvent) {
        self.seq += 1;
        let seq = self.seq;
        let discarded = match &ev {
            LogEvent::Note { .. } | LogEvent::WorkerStatus { .. } => self.push_tier_a(seq, ev),
            LogEvent::Done { record, .. } if record.status != RequestStatus::Completed => self.push_tier_a(seq, ev),
            LogEvent::Done { .. } => self.done.push(seq, ev, &mut self.rng),
            LogEvent::Routed { .. } => self.routed.push(seq, ev, &mut self.rng),
            LogEvent::Transfer { .. } => self.transfers.push(seq, ev, &mut self.rng),
        };
        self.dropped += discarded as u64;
    }

    fn push_tier_a(&mut self, seq: u64, ev: LogEvent) -> bool {
        if self.tier_a.len() < TIER_A_CAP {
            self.tier_a.push((seq, ev));
            false
        } else {
            true
        }
    }

    /// Nothing to send (no events kept, none dropped).
    pub fn is_empty(&self) -> bool {
        self.dropped == 0
            && self.tier_a.is_empty()
            && self.done.items.is_empty()
            && self.routed.items.is_empty()
            && self.transfers.items.is_empty()
    }

    /// The batch, in original order, and how many events were discarded;
    /// resets for the next window.
    pub fn take(&mut self) -> (Vec<LogEvent>, u32) {
        let mut all = std::mem::take(&mut self.tier_a);
        self.done.drain_into(&mut all);
        self.routed.drain_into(&mut all);
        self.transfers.drain_into(&mut all);
        all.sort_unstable_by_key(|(seq, _)| *seq);
        let dropped = std::mem::take(&mut self.dropped).min(u32::MAX as u64) as u32;
        (all.into_iter().map(|(_, e)| e).collect(), dropped)
    }

    /// Forget everything (a new run started).
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_types::*;

    fn note(t: u64) -> LogEvent {
        LogEvent::Note { at_us: t, text: format!("n{t}") }
    }

    fn routed(t: u64) -> LogEvent {
        LogEvent::Routed { at_us: t, request: RequestId(t), stage: Stage::Prefill, worker: Some(WorkerId(0)), explain: None }
    }

    fn done(t: u64, status: RequestStatus) -> LogEvent {
        let record = RequestRecord {
            id: RequestId(t),
            session: SessionId(0),
            class: "c".into(),
            turn: 1,
            status,
            error: None,
            prompt_tokens: 1,
            cached_tokens: 0,
            output_tokens: 1,
            images: 0,
            encode_worker: None,
            prefill_worker: None,
            decode_worker: None,
            kv_transfer_bytes: 0,
            timeline: Timeline::default(),
            ttft_us: None,
            itl_mean_us: None,
            itl_max_us: None,
            e2e_us: None,
            sla_ok: false,
        };
        LogEvent::Done { at_us: t, record }
    }

    fn at(e: &LogEvent) -> u64 {
        match e {
            LogEvent::Routed { at_us, .. }
            | LogEvent::Transfer { at_us, .. }
            | LogEvent::Done { at_us, .. }
            | LogEvent::WorkerStatus { at_us, .. }
            | LogEvent::Note { at_us, .. } => *at_us,
        }
    }

    #[test]
    fn small_batches_pass_through_in_order() {
        let mut b = EventBatcher::default();
        assert!(b.is_empty());
        b.push(routed(1));
        b.push(note(2));
        b.push(done(3, RequestStatus::Completed));
        assert!(!b.is_empty());
        let (ev, dropped) = b.take();
        assert_eq!(dropped, 0);
        assert_eq!(ev.iter().map(at).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(b.is_empty());
    }

    #[test]
    fn floods_are_bounded_and_counted_and_tier_a_survives() {
        let mut b = EventBatcher::default();
        let mut pushed = 0u64;
        for t in 0..50_000u64 {
            b.push(routed(t));
            b.push(done(t, RequestStatus::Completed));
            pushed += 2;
            if t % 1000 == 0 {
                b.push(done(t, RequestStatus::Failed));
                b.push(note(t));
                pushed += 2;
            }
        }
        let (ev, dropped) = b.take();
        assert_eq!(ev.len() as u64 + dropped as u64, pushed);
        assert_eq!(ev.len(), ROUTED_CAP + DONE_CAP + 100);
        // Every failure and note of the window is kept.
        let failed = ev.iter().filter(|e| matches!(e, LogEvent::Done { record, .. } if record.status == RequestStatus::Failed)).count();
        assert_eq!(failed, 50);
        assert_eq!(ev.iter().filter(|e| matches!(e, LogEvent::Note { .. })).count(), 50);
        // Chronological, and the sample spans the whole window.
        assert!(ev.windows(2).all(|w| at(&w[0]) <= at(&w[1])));
        let routed_ts: Vec<u64> = ev.iter().filter(|e| matches!(e, LogEvent::Routed { .. })).map(at).collect();
        assert!(routed_ts[0] < 10_000 && *routed_ts.last().unwrap() > 40_000, "{routed_ts:?}");
    }

    #[test]
    fn tier_a_has_a_cap_too() {
        let mut b = EventBatcher::default();
        for t in 0..(TIER_A_CAP as u64 + 7) {
            b.push(note(t));
        }
        let (ev, dropped) = b.take();
        assert_eq!((ev.len(), dropped), (TIER_A_CAP, 7));
    }
}
