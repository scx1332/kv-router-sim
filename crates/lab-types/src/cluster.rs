//! The resolved, static view of a running cluster. Built by the engine from
//! a `Scenario`; handed to routers and sent to the dashboard.

use crate::ids::*;
use crate::scenario::{GpuSpec, ModelSpec, NodeKind, WorkerRole};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuSlot {
    pub index: u32,
    /// Catalog name of the card.
    pub gpu: String,
    /// Worker bound to this card, if any.
    pub worker: Option<WorkerId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeInfo {
    pub id: NodeId,
    pub name: String,
    pub kind: NodeKind,
    pub gpus: Vec<GpuSlot>,
    pub pos: Option<[f64; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkInfo {
    pub id: LinkId,
    pub a: NodeId,
    pub b: NodeId,
    pub bandwidth_gbps: f64,
    pub latency_us: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub id: WorkerId,
    pub name: String,
    pub role: WorkerRole,
    pub node: NodeId,
    pub gpu_index: u32,
    pub gpu: GpuSpec,
    /// KV blocks that fit in the VRAM left after weights + overhead.
    /// 0 for encode workers.
    pub kv_capacity_blocks: u32,
    pub max_batch_size: u32,
    pub alive: bool,
}

/// All-pairs network paths (shortest by latency), row-major `n x n` where
/// `n = nodes.len()`. Entry `[a][a]` holds the intra-node values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PathMatrix {
    pub n: u32,
    /// Sum of link latencies along the path.
    pub latency_us: Vec<u64>,
    /// Bottleneck (minimum) link bandwidth along the path.
    pub bandwidth_gbps: Vec<f64>,
    /// The links the path crosses, in order from `a` to `b`.
    pub links: Vec<Vec<LinkId>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterInfo {
    pub model: ModelSpec,
    pub kv_block_size: u32,
    pub nodes: Vec<NodeInfo>,
    pub links: Vec<LinkInfo>,
    pub gateway: NodeId,
    /// Indexed by `WorkerId`.
    pub workers: Vec<WorkerInfo>,
    pub paths: PathMatrix,
}

impl ClusterInfo {
    fn path_index(&self, a: NodeId, b: NodeId) -> usize {
        a.index() * self.paths.n as usize + b.index()
    }

    pub fn worker(&self, id: WorkerId) -> &WorkerInfo {
        &self.workers[id.index()]
    }

    pub fn path_latency_us(&self, a: NodeId, b: NodeId) -> u64 {
        self.paths.latency_us[self.path_index(a, b)]
    }

    pub fn path_bandwidth_gbps(&self, a: NodeId, b: NodeId) -> f64 {
        self.paths.bandwidth_gbps[self.path_index(a, b)]
    }

    pub fn path_links(&self, a: NodeId, b: NodeId) -> &[LinkId] {
        &self.paths.links[self.path_index(a, b)]
    }

    /// Uncontended time to move `bytes` from node `a` to node `b`:
    /// path latency + bytes / bottleneck bandwidth.
    pub fn est_transfer_us(&self, a: NodeId, b: NodeId, bytes: u64) -> u64 {
        let bps = self.path_bandwidth_gbps(a, b) * 1e9;
        let xfer = if bps > 0.0 { (bytes as f64 * 8.0 / bps * 1e6).ceil() as u64 } else { 0 };
        self.path_latency_us(a, b) + xfer
    }

    /// Bytes of KV cache held by one block.
    pub fn block_bytes(&self) -> u64 {
        self.model.kv_bytes_per_token * self.kv_block_size as u64
    }

    pub fn workers_where<'a>(
        &'a self,
        pred: impl Fn(&WorkerInfo) -> bool + 'a,
    ) -> impl Iterator<Item = &'a WorkerInfo> + 'a {
        self.workers.iter().filter(move |w| w.alive && pred(w))
    }
}
