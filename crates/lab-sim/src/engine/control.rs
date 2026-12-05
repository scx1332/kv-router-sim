//! Live changes to a running simulation (ARCHITECTURE §4.7). None of these
//! panic; bad arguments return an error and change nothing.

use super::Simulation;
use crate::setup::compute_paths;
use crate::SimError;
use lab_types::*;

impl Simulation {
    /// Multiply the scenario's session arrival rate (0 pauses new sessions;
    /// negative or non-finite values are ignored; values above
    /// [`MAX_ARRIVAL_SCALE`](super::MAX_ARRIVAL_SCALE) are clamped).
    pub fn set_arrival_scale(&mut self, scale: f64) {
        if !scale.is_finite() || scale < 0.0 {
            return;
        }
        self.arrival_scale = scale.min(super::MAX_ARRIVAL_SCALE);
        // Poisson arrivals are memoryless, so the pending arrival can simply
        // be redrawn at the new rate from now on.
        self.arrival_epoch += 1;
        self.schedule_next_arrival();
    }

    /// Hot-swap the routing policy. The new router gets `init`, a
    /// `WorkerStatus` for every dead worker, and `Stored` events describing
    /// every worker's current cache (KV events still in flight to the old
    /// router are dropped: the priming already includes them). It knows
    /// nothing about requests already in flight, and will see their
    /// `FirstToken` / `Finished` events anyway.
    pub fn set_router(&mut self, router: Box<dyn Router>) {
        self.router = router;
        self.router.init(&self.cluster);
        self.kv_outbox.clear();
        self.kv_epoch += 1;
        let now = self.now;
        for wi in 0..self.workers.len() {
            let w = WorkerId(wi as u32);
            if !self.workers[wi].alive {
                self.router.on_event(now, &RouterEvent::WorkerStatus { worker: w, alive: false });
                continue;
            }
            // Re-assemble chains so routers get few, long events.
            let blocks = self.workers[wi].pool.blocks_for_priming();
            let mut chains: Vec<(Option<BlockHash>, Vec<BlockHash>)> = Vec::new();
            let mut tails: crate::sampling::FastMap<BlockHash, usize> = Default::default();
            for (_, parent, h) in blocks {
                match parent.and_then(|p| tails.remove(&p)) {
                    Some(ci) => {
                        chains[ci].1.push(h);
                        tails.insert(h, ci);
                    }
                    None => {
                        chains.push((parent, vec![h]));
                        tails.insert(h, chains.len() - 1);
                    }
                }
            }
            for (parent, blocks) in chains {
                self.router.on_event(now, &RouterEvent::Kv(KvEvent::Stored { worker: w, parent, blocks }));
            }
        }
        let text = format!("router switched to `{}`", self.router.kind());
        self.push_log(LogEvent::Note { at_us: now, text });
    }

    pub fn set_router_param(&mut self, name: &str, value: f64) -> Result<(), String> {
        self.router.set_param(name, value)
    }

    /// Kill or revive a worker. Killing fails every request that depends on
    /// it (queued, running, pinned KV awaiting hand-off, transfers to/from
    /// it), clears its KV cache (`KvEvent::Cleared`) and notifies the router.
    /// Reviving brings it back empty.
    pub fn set_worker_alive(&mut self, worker: WorkerId, alive: bool) -> Result<(), SimError> {
        let Some(wk) = self.workers.get(worker.index()) else {
            return Err(SimError::UnknownWorker(worker));
        };
        if wk.alive == alive {
            return Ok(());
        }
        let now = self.now;
        if alive {
            let wk = &mut self.workers[worker.index()];
            wk.alive = true;
            wk.busy = false;
            wk.wake_pending = false;
            self.cluster.workers[worker.index()].alive = true;
        } else {
            let wk = &mut self.workers[worker.index()];
            wk.alive = false;
            wk.epoch += 1; // invalidates the step / encode job in progress
            let unfinished = wk.busy_after(now);
            wk.busy_interval_us = wk.busy_interval_us.saturating_sub(unfinished);
            wk.busy_total_us = wk.busy_total_us.saturating_sub(unfinished);
            wk.busy = false;
            wk.wake_pending = false;
            if let Some(enc) = wk.encoder.as_mut() {
                enc.busy = false;
            }
            self.cluster.workers[worker.index()].alive = false;
        }
        self.router.on_event(now, &RouterEvent::WorkerStatus { worker, alive });
        self.push_log(LogEvent::WorkerStatus { at_us: now, worker, alive });
        if alive {
            return Ok(());
        }
        let name = self.workers[worker.index()].name.clone();
        let victims: Vec<RequestId> = self.requests.iter().filter(|r| r.involves(worker)).map(|r| r.id).collect();
        for id in victims {
            self.finish_request(id, RequestStatus::Failed, Some(format!("worker {worker} ({name}) failed")));
        }
        let wk = &mut self.workers[worker.index()];
        wk.queue.clear();
        wk.batch.clear();
        wk.queued_prefill_tokens = 0;
        wk.blocked = None;
        if let Some(enc) = wk.encoder.as_mut() {
            enc.queue.clear();
            enc.current = None;
            enc.cache.clear();
        }
        wk.pool.clear();
        if wk.encoder.is_none() {
            // Always announced (even for an empty pool): it is the router's
            // "this engine restarted" signal.
            self.publish_kv(KvEvent::Cleared { worker });
        }
        Ok(())
    }

    /// Re-parameterise a link live. Transfers already running keep their
    /// rate; paths are recomputed (a latency change can re-route traffic).
    pub fn set_link(&mut self, link: LinkId, bandwidth_gbps: Option<f64>, latency_us: Option<u64>) -> Result<(), SimError> {
        if link.index() >= self.cluster.links.len() {
            return Err(SimError::UnknownLink(link));
        }
        if let Some(b) = bandwidth_gbps {
            if !(b.is_finite() && b > 0.0) {
                return Err(SimError::InvalidArgument(format!("bandwidth_gbps must be > 0 (got {b})")));
            }
        }
        if let Some(l) = latency_us {
            if l > crate::setup::MAX_LATENCY_US {
                return Err(SimError::InvalidArgument(format!(
                    "latency_us must be <= {} (got {l})",
                    crate::setup::MAX_LATENCY_US
                )));
            }
        }
        self.net.set_link(link, bandwidth_gbps, latency_us);
        let l = &mut self.cluster.links[link.index()];
        if let Some(b) = bandwidth_gbps {
            l.bandwidth_gbps = b;
        }
        if let Some(lat) = latency_us {
            l.latency_us = lat;
        }
        self.cluster.paths = compute_paths(self.cluster.nodes.len(), &self.cluster.links, &self.scenario.engine);
        let text = format!(
            "link {link} set to {} Gb/s, {} us",
            self.cluster.links[link.index()].bandwidth_gbps,
            self.cluster.links[link.index()].latency_us
        );
        self.push_log(LogEvent::Note { at_us: self.now, text });
        Ok(())
    }
}
