//! Hand-built clusters and requests for testing routers without the engine.
//!
//! A router only ever sees a `ClusterInfo`, `RouteRequest`s, `RouteContext`s
//! and `RouterEvent`s, so it can be driven entirely by hand: build a small
//! cluster, call `init`, `route` and `on_event` in the order the engine would
//! (see ARCHITECTURE §3), and assert on the decisions. This module is public
//! so you can do the same for your own router. Its helpers panic on nonsense
//! input (unknown GPU names, ...) -- they are test tools, not router code.

use lab_types::kv::compute_block_hashes;
use lab_types::*;
use std::sync::Arc;

/// A GPU from the built-in catalog, e.g. `gpu("rtx-4090")`.
pub fn gpu(name: &str) -> GpuSpec {
    builtin_gpu_catalog()
        .into_iter()
        .find(|g| g.name == name)
        .unwrap_or_else(|| panic!("unknown GPU `{name}`"))
}

/// An 8B-class model: 128 KiB of KV per token, reference compute cost.
pub fn model() -> ModelSpec {
    ModelSpec {
        name: "test-8b".into(),
        weights_gb: 5.5,
        kv_bytes_per_token: 131_072,
        compute_scale: 1.0,
        max_context_tokens: 32_768,
        vision: None,
    }
}

/// Builds a `ClusterInfo` the way the engine would resolve a scenario:
/// nodes, links, workers, and all-pairs shortest-latency paths.
pub struct ClusterBuilder {
    model: ModelSpec,
    kv_block_size: u32,
    nodes: Vec<NodeInfo>,
    links: Vec<LinkInfo>,
    workers: Vec<WorkerInfo>,
    intra_node_bandwidth_gbps: f64,
    intra_node_latency_us: u64,
}

impl ClusterBuilder {
    /// Starts with one node, the gateway `gw` (node 0).
    pub fn new(kv_block_size: u32) -> Self {
        let engine = EngineConfig::default();
        let mut b = Self {
            model: model(),
            kv_block_size,
            nodes: Vec::new(),
            links: Vec::new(),
            workers: Vec::new(),
            intra_node_bandwidth_gbps: engine.intra_node_bandwidth_gbps,
            intra_node_latency_us: engine.intra_node_latency_us,
        };
        b.node("gw", NodeKind::Host);
        b
    }

    pub fn model(mut self, model: ModelSpec) -> Self {
        self.model = model;
        self
    }

    pub fn node(&mut self, name: &str, kind: NodeKind) -> NodeId {
        let id = NodeId(self.nodes.len() as u32);
        self.nodes.push(NodeInfo { id, name: name.into(), kind, gpus: Vec::new(), pos: None });
        id
    }

    pub fn link(&mut self, a: NodeId, b: NodeId, bandwidth_gbps: f64, latency_us: u64) -> LinkId {
        let id = LinkId(self.links.len() as u32);
        self.links.push(LinkInfo { id, a, b, bandwidth_gbps, latency_us });
        id
    }

    /// Add a worker on a new GPU slot of `node`.
    pub fn worker(&mut self, node: NodeId, role: WorkerRole, gpu: GpuSpec) -> WorkerId {
        let id = WorkerId(self.workers.len() as u32);
        let n = &mut self.nodes[node.index()];
        let gpu_index = n.gpus.len() as u32;
        n.gpus.push(GpuSlot { index: gpu_index, gpu: gpu.name.clone(), worker: Some(id) });
        let kv_capacity_blocks = if role == WorkerRole::Encode {
            0
        } else {
            let free_gb = (gpu.vram_gb - self.model.weights_gb - 1.0).max(0.1);
            (free_gb * 1e9 / (self.model.kv_bytes_per_token * self.kv_block_size as u64) as f64) as u32
        };
        self.workers.push(WorkerInfo {
            id,
            name: format!("{}/gpu{gpu_index}", n.name),
            role,
            node,
            gpu_index,
            gpu,
            kv_capacity_blocks: kv_capacity_blocks.max(1),
            max_batch_size: 32,
            alive: true,
        });
        id
    }

    pub fn build(self) -> ClusterInfo {
        let paths = all_pairs_paths(
            self.nodes.len(),
            &self.links,
            self.intra_node_bandwidth_gbps,
            self.intra_node_latency_us,
        );
        ClusterInfo {
            model: self.model,
            kv_block_size: self.kv_block_size,
            nodes: self.nodes,
            links: self.links,
            gateway: NodeId(0),
            workers: self.workers,
            paths,
        }
    }
}

/// Floyd-Warshall on latency, then walk next-hops to record each path's
/// links and bottleneck bandwidth.
fn all_pairs_paths(n: usize, links: &[LinkInfo], intra_bw: f64, intra_lat: u64) -> PathMatrix {
    const INF: u64 = u64::MAX / 4;
    let mut dist = vec![INF; n * n];
    let mut next: Vec<Option<(usize, LinkId)>> = vec![None; n * n];
    for i in 0..n {
        dist[i * n + i] = 0;
    }
    for l in links {
        let (a, b) = (l.a.index(), l.b.index());
        if l.latency_us < dist[a * n + b] {
            dist[a * n + b] = l.latency_us;
            dist[b * n + a] = l.latency_us;
            next[a * n + b] = Some((b, l.id));
            next[b * n + a] = Some((a, l.id));
        }
    }
    for k in 0..n {
        for i in 0..n {
            for j in 0..n {
                let via = dist[i * n + k].saturating_add(dist[k * n + j]);
                if via < dist[i * n + j] {
                    dist[i * n + j] = via;
                    next[i * n + j] = next[i * n + k];
                }
            }
        }
    }
    let mut latency_us = vec![0; n * n];
    let mut bandwidth_gbps = vec![0.0; n * n];
    let mut path_links = vec![Vec::new(); n * n];
    for a in 0..n {
        for b in 0..n {
            let idx = a * n + b;
            if a == b {
                latency_us[idx] = intra_lat;
                bandwidth_gbps[idx] = intra_bw;
                continue;
            }
            let mut at = a;
            let mut bw = f64::INFINITY;
            while at != b {
                let Some((hop, link)) = next[at * n + b] else { break };
                bw = bw.min(links[link.index()].bandwidth_gbps);
                path_links[idx].push(link);
                at = hop;
            }
            latency_us[idx] = if dist[idx] >= INF { 0 } else { dist[idx] };
            bandwidth_gbps[idx] = if bw.is_finite() { bw } else { 0.0 };
        }
    }
    PathMatrix { n: n as u32, latency_us, bandwidth_gbps, links: path_links }
}

/// One switch, `roles.len()` hosts with one `gpu_name` card each, every host
/// one 10 Gbit/s, 100 us hop from the switch. The gateway hangs off the
/// switch too.
pub fn star(kv_block_size: u32, roles: &[WorkerRole], gpu_name: &str) -> ClusterInfo {
    let mut b = ClusterBuilder::new(kv_block_size);
    let sw = b.node("sw", NodeKind::Switch);
    b.link(NodeId(0), sw, 10.0, 100);
    for (i, &role) in roles.iter().enumerate() {
        let host = b.node(&format!("pc-{i}"), NodeKind::Host);
        b.link(host, sw, 10.0, 100);
        b.worker(host, role, gpu(gpu_name));
    }
    b.build()
}

/// `n` aggregated RTX 4090 workers, block size 16.
pub fn aggregated(n: usize) -> ClusterInfo {
    star(16, &vec![WorkerRole::Aggregated; n], "rtx-4090")
}

/// `p` prefill workers followed by `d` decode workers, block size 16.
pub fn disaggregated(p: usize, d: usize) -> ClusterInfo {
    let mut roles = vec![WorkerRole::Prefill; p];
    roles.extend(std::iter::repeat_n(WorkerRole::Decode, d));
    star(16, &roles, "rtx-4090")
}

/// Deterministic pseudo-random tokens: the same `(seed, n)` always gives
/// the same tokens, different seeds give unrelated ones.
pub fn tokens(seed: u64, n: usize) -> Vec<u32> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    (0..n)
        .map(|_| {
            // splitmix64
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            (z ^ (z >> 31)) as u32
        })
        .collect()
}

/// Concatenate token segments, e.g. `concat(&[tokens(1, 512), tokens(9, 40)])`
/// = a shared 512-token system prompt followed by a private message.
pub fn concat(parts: &[Vec<u32>]) -> Vec<u32> {
    parts.iter().flatten().copied().collect()
}

/// A text request for `prompt`, its own session (`session = id`).
pub fn request(id: u64, prompt: &[u32], kv_block_size: u32) -> RouteRequest {
    RouteRequest {
        id: RequestId(id),
        session: SessionId(id),
        arrival_us: 0,
        prompt_tokens: prompt.len() as u32,
        block_hashes: Arc::from(compute_block_hashes(prompt, kv_block_size.max(1) as usize)),
        image_ids: Arc::from(Vec::new()),
        expected_output_tokens: None,
        encode_worker: None,
        prefill_worker: None,
    }
}

/// An idle, alive load report for every worker.
pub fn idle_loads(cluster: &ClusterInfo) -> Vec<WorkerLoad> {
    cluster
        .workers
        .iter()
        .map(|w| WorkerLoad {
            worker: w.id,
            at_us: 0,
            alive: w.alive,
            queued_requests: 0,
            pending_prefill_tokens: 0,
            running: 0,
            decoding: 0,
            kv_active_blocks: 0,
            kv_cached_blocks: 0,
            kv_capacity_blocks: w.kv_capacity_blocks,
            last_step_us: 0,
        })
        .collect()
}

/// Owns what a `RouteContext` borrows, plus a clock, so a test reads like
/// the engine's call sequence.
pub struct Harness {
    pub cluster: ClusterInfo,
    pub loads: Vec<WorkerLoad>,
    pub now: SimTime,
}

impl Harness {
    pub fn new(cluster: ClusterInfo) -> Self {
        let loads = idle_loads(&cluster);
        Self { cluster, loads, now: 0 }
    }

    pub fn block_size(&self) -> u32 {
        self.cluster.kv_block_size
    }

    pub fn init(&self, router: &mut dyn Router) {
        router.init(&self.cluster);
    }

    pub fn route(&self, router: &mut dyn Router, stage: Stage, req: &RouteRequest) -> RouteDecision {
        let ctx = RouteContext { now: self.now, cluster: &self.cluster, loads: &self.loads };
        router.route(stage, req, &ctx)
    }

    pub fn event(&self, router: &mut dyn Router, event: RouterEvent) {
        router.on_event(self.now, &event);
    }

    pub fn advance_us(&mut self, us: u64) {
        self.now += us;
    }

    /// Kill or revive a worker the way the engine does: flip the cluster
    /// view, tell the router, and (on death) announce the lost cache.
    pub fn set_alive(&mut self, router: &mut dyn Router, worker: WorkerId, alive: bool) {
        self.cluster.workers[worker.index()].alive = alive;
        self.loads[worker.index()].alive = alive;
        if !alive {
            self.event(router, RouterEvent::Kv(KvEvent::Cleared { worker }));
        }
        self.event(router, RouterEvent::WorkerStatus { worker, alive });
    }

    /// Announce that `worker` caches the whole block chain of `req`.
    pub fn store(&self, router: &mut dyn Router, worker: WorkerId, req: &RouteRequest) {
        self.event(
            router,
            RouterEvent::Kv(KvEvent::Stored { worker, parent: None, blocks: req.block_hashes.to_vec() }),
        );
    }
}

/// The worker a decision assigned, or `None` for a rejection.
pub fn assigned(decision: &RouteDecision) -> Option<WorkerId> {
    match decision.outcome {
        RouteOutcome::Assign(w) => Some(w),
        RouteOutcome::Reject(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_paths_cross_the_switch() {
        let c = aggregated(3);
        // gw(0) - sw(1) - pc-0(2), pc-1(3), pc-2(4)
        assert_eq!(c.path_latency_us(NodeId(2), NodeId(3)), 200);
        assert_eq!(c.path_links(NodeId(2), NodeId(3)).len(), 2);
        assert_eq!(c.path_bandwidth_gbps(NodeId(2), NodeId(3)), 10.0);
        assert_eq!(c.path_latency_us(NodeId(2), NodeId(2)), 20);
        assert_eq!(c.workers.len(), 3);
        assert!(c.workers.iter().all(|w| w.kv_capacity_blocks > 0));
    }
}
