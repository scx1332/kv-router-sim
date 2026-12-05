//! Network model (ARCHITECTURE §4.5).
//!
//! Two kinds of traffic:
//!
//! * **Control / token messages** (requests, streamed tokens, "prefill done"
//!   notifications) are tiny: they cost the path latency only and are not
//!   modelled here -- the engine just delays them by
//!   `ClusterInfo::path_latency_us`.
//! * **Bulk transfers** (raw images, vision embeddings, KV cache) are big
//!   enough that bandwidth matters:
//!   `duration = path latency + bytes * 8 / effective_bandwidth`, where every
//!   link on the path is shared equally with the transfers already crossing
//!   it *when this one starts* (a deliberately simple fair-share model: a
//!   transfer's rate is fixed for its whole life).

use crate::sampling::FastMap;
use lab_types::*;

/// Why a bulk transfer is happening -- decides what the engine does when it
/// lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// Raw images gateway -> `to` (an encode worker, or a prefill worker that
    /// will encode inline).
    ImageUpload { to: WorkerId },
    /// Vision embeddings encode worker `from` -> prefill worker `to`.
    Embedding { from: WorkerId, to: WorkerId },
    /// Prompt KV cache prefill worker `from` -> decode worker `to`
    /// (Dynamo does this with NIXL, GPU memory to GPU memory).
    Kv { from: WorkerId, to: WorkerId },
}

impl Purpose {
    pub fn kind(self) -> TransferKind {
        match self {
            Purpose::ImageUpload { .. } => TransferKind::Image,
            Purpose::Embedding { .. } => TransferKind::Embedding,
            Purpose::Kv { .. } => TransferKind::Kv,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Transfer {
    pub req: RequestId,
    pub purpose: Purpose,
    pub links: Vec<LinkId>,
    /// Average bit rate over the transfer's life (for link utilisation).
    rate_bps: f64,
}

/// Live state of one link.
#[derive(Debug, Clone)]
pub(crate) struct LinkRt {
    pub bandwidth_gbps: f64,
    pub latency_us: u64,
    /// Bulk transfers currently crossing the link.
    pub active: u32,
    pub bytes_total: u64,
    /// Utilisation over the last metrics interval.
    pub util: f64,
    rate_bps: f64,
    bits_integral: f64,
    bits_at_sample: f64,
    last_t: SimTime,
}

impl LinkRt {
    fn integrate(&mut self, now: SimTime) {
        if now > self.last_t {
            self.bits_integral += self.rate_bps * (now - self.last_t) as f64 / 1e6;
            self.last_t = now;
        }
    }
}

/// A started transfer: when it lands and what to log.
pub(crate) struct Started {
    pub id: u64,
    pub end: SimTime,
    pub links: Vec<LinkId>,
}

pub(crate) struct Network {
    pub links: Vec<LinkRt>,
    transfers: FastMap<u64, Transfer>,
    next_id: u64,
    intra_bandwidth_gbps: f64,
    intra_latency_us: u64,
}

impl Network {
    pub fn new(cluster: &ClusterInfo, engine: &EngineConfig) -> Self {
        Self {
            links: cluster
                .links
                .iter()
                .map(|l| LinkRt {
                    bandwidth_gbps: l.bandwidth_gbps,
                    latency_us: l.latency_us,
                    active: 0,
                    bytes_total: 0,
                    util: 0.0,
                    rate_bps: 0.0,
                    bits_integral: 0.0,
                    bits_at_sample: 0.0,
                    last_t: 0,
                })
                .collect(),
            transfers: FastMap::default(),
            next_id: 0,
            intra_bandwidth_gbps: engine.intra_node_bandwidth_gbps,
            intra_latency_us: engine.intra_node_latency_us,
        }
    }

    pub fn active_transfers(&self) -> usize {
        self.transfers.len()
    }

    /// Start moving `bytes` from node `from` to node `to`.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        now: SimTime,
        cluster: &ClusterInfo,
        from: NodeId,
        to: NodeId,
        bytes: u64,
        req: RequestId,
        purpose: Purpose,
    ) -> Started {
        let bits = bytes as f64 * 8.0;
        let (latency, bw_gbps, links) = if from == to {
            // Inside one host: GPU-to-GPU over PCIe / NVLink, no shared links.
            (self.intra_latency_us, self.intra_bandwidth_gbps, Vec::new())
        } else {
            let links = cluster.path_links(from, to).to_vec();
            let bw = links
                .iter()
                .map(|l| {
                    let lr = &self.links[l.index()];
                    lr.bandwidth_gbps / (1.0 + lr.active as f64)
                })
                .fold(f64::INFINITY, f64::min);
            (cluster.path_latency_us(from, to), bw, links)
        };
        let serialise_us = if bits > 0.0 && bw_gbps.is_finite() && bw_gbps > 0.0 {
            (bits / (bw_gbps * 1e9) * 1e6).ceil() as u64
        } else {
            0
        };
        let duration = latency.saturating_add(serialise_us);
        let rate_bps = if duration > 0 { bits / (duration as f64 / 1e6) } else { 0.0 };
        for l in &links {
            let lr = &mut self.links[l.index()];
            lr.integrate(now);
            lr.active += 1;
            lr.rate_bps += rate_bps;
            lr.bytes_total += bytes;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.transfers.insert(id, Transfer { req, purpose, links: links.clone(), rate_bps });
        Started { id, end: now.saturating_add(duration), links }
    }

    /// The transfer landed (or was cancelled): free its share of the links.
    /// None if it was already cancelled.
    pub fn finish(&mut self, id: u64, now: SimTime) -> Option<Transfer> {
        let t = self.transfers.remove(&id)?;
        for l in &t.links {
            let lr = &mut self.links[l.index()];
            lr.integrate(now);
            lr.active -= 1;
            lr.rate_bps = if lr.active == 0 { 0.0 } else { (lr.rate_bps - t.rate_bps).max(0.0) };
        }
        Some(t)
    }

    /// Close a metrics interval of `interval_us` ending at `now`.
    pub fn sample(&mut self, now: SimTime, interval_us: u64) {
        for lr in &mut self.links {
            lr.integrate(now);
            let cap_bits = lr.bandwidth_gbps * 1e9 * interval_us as f64 / 1e6;
            lr.util = if cap_bits > 0.0 { ((lr.bits_integral - lr.bits_at_sample) / cap_bits).clamp(0.0, 1.0) } else { 0.0 };
            lr.bits_at_sample = lr.bits_integral;
        }
    }

    /// Change a link live; affects transfers that start later.
    pub fn set_link(&mut self, link: LinkId, bandwidth_gbps: Option<f64>, latency_us: Option<u64>) {
        let lr = &mut self.links[link.index()];
        if let Some(b) = bandwidth_gbps {
            lr.bandwidth_gbps = b;
        }
        if let Some(l) = latency_us {
            lr.latency_us = l;
        }
    }
}
