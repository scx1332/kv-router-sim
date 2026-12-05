//! Scenario loading: TOML parsing, validation, and resolution of a
//! [`Scenario`] into the static [`ClusterInfo`] (ids, GPU specs, KV capacity,
//! all-pairs network paths).
//!
//! Validation collects *every* problem it finds and reports them together,
//! one per line, so a scenario author can fix a file in one go.

use crate::error::SimError;
use crate::sampling::validate_dist;
use lab_types::*;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

/// Largest accepted link / intra-node latency (10 s): anything bigger is a
/// typo, and keeps every timestamp computation far from overflow.
pub const MAX_LATENCY_US: u64 = 10_000_000;

/// Parse a scenario from TOML text (does not validate it; see
/// [`build_cluster`]).
pub fn parse_scenario_toml(text: &str) -> Result<Scenario, SimError> {
    toml::from_str::<Scenario>(text).map_err(|e| SimError::Parse(e.to_string()))
}

/// Validate a scenario and resolve it into a [`ClusterInfo`] without running
/// it. Worker ids are assigned in `Scenario::workers` order (or, when that
/// list is empty, one `Aggregated` worker per GPU in node order).
pub fn build_cluster(scenario: &Scenario) -> Result<ClusterInfo, SimError> {
    let mut errs = Vec::new();
    let cluster = resolve(scenario, &mut errs);
    validate_workload(scenario, &mut errs);
    if errs.is_empty() {
        Ok(cluster.expect("resolve returns Some when there are no errors"))
    } else {
        Err(SimError::Invalid(errs.iter().map(|e| format!("  - {e}")).collect::<Vec<_>>().join("\n")))
    }
}

/// KV blocks that fit in the VRAM left after weights and runtime overhead
/// (ARCHITECTURE §4.4). Negative space yields 0.
pub fn kv_capacity_blocks(gpu: &GpuSpec, model: &ModelSpec, engine: &EngineConfig) -> u32 {
    let free_bytes = (gpu.vram_gb - model.weights_gb - engine.gpu_memory_overhead_gb) * 1e9;
    let block_bytes = model.kv_bytes_per_token as f64 * engine.kv_block_size as f64;
    if !pos_finite(free_bytes) || !pos_finite(block_bytes) {
        return 0;
    }
    (free_bytes / block_bytes).floor().min(u32::MAX as f64) as u32
}

fn pos_finite(x: f64) -> bool {
    x.is_finite() && x > 0.0
}

/// Resolve names into ids. Returns None if anything is unresolvable (the
/// reasons are pushed to `errs`).
fn resolve(s: &Scenario, errs: &mut Vec<String>) -> Option<ClusterInfo> {
    let start_errs = errs.len();
    let e = &s.engine;
    let m = &s.model;

    // ---- model + engine knobs
    if !(m.weights_gb.is_finite() && m.weights_gb >= 0.0) {
        errs.push(format!("model.weights_gb must be >= 0 (got {})", m.weights_gb));
    }
    if m.kv_bytes_per_token == 0 {
        errs.push("model.kv_bytes_per_token must be > 0".into());
    }
    if !pos_finite(m.compute_scale) {
        errs.push(format!("model.compute_scale must be > 0 (got {})", m.compute_scale));
    }
    if m.max_context_tokens == 0 {
        errs.push("model.max_context_tokens must be > 0".into());
    }
    if let Some(v) = &m.vision {
        if v.tokens_per_image == 0 {
            errs.push("model.vision.tokens_per_image must be > 0".into());
        }
    }
    if e.kv_block_size == 0 {
        errs.push("engine.kv_block_size must be > 0".into());
    }
    if e.max_batch_size == 0 {
        errs.push("engine.max_batch_size must be > 0".into());
    }
    if e.max_prefill_tokens_per_step == 0 {
        errs.push("engine.max_prefill_tokens_per_step must be > 0".into());
    }
    if e.load_report_interval_us == 0 {
        errs.push("engine.load_report_interval_us must be > 0".into());
    }
    if e.sample_interval_us == 0 {
        errs.push("engine.sample_interval_us must be > 0".into());
    }
    if e.intra_node_latency_us > MAX_LATENCY_US || e.kv_event_delay_us > MAX_LATENCY_US {
        errs.push(format!("engine.intra_node_latency_us and kv_event_delay_us must be <= {MAX_LATENCY_US}"));
    }
    if !pos_finite(e.intra_node_bandwidth_gbps) {
        errs.push(format!("engine.intra_node_bandwidth_gbps must be > 0 (got {})", e.intra_node_bandwidth_gbps));
    }
    if !(e.gpu_memory_overhead_gb.is_finite() && e.gpu_memory_overhead_gb >= 0.0) {
        errs.push(format!("engine.gpu_memory_overhead_gb must be >= 0 (got {})", e.gpu_memory_overhead_gb));
    }
    if !pos_finite(s.sla.ttft_ms) || !pos_finite(s.sla.itl_ms) {
        errs.push(format!("sla.ttft_ms and sla.itl_ms must be > 0 (got {} / {})", s.sla.ttft_ms, s.sla.itl_ms));
    }
    if let Some(d) = s.duration_s {
        if !pos_finite(d) {
            errs.push(format!("duration_s must be > 0 (got {d})"));
        }
    }
    if s.router.kind.trim().is_empty() {
        errs.push("router.kind must not be empty".into());
    }

    // ---- GPU catalog (scenario entries override built-ins by name)
    let mut catalog: BTreeMap<String, GpuSpec> =
        builtin_gpu_catalog().into_iter().map(|g| (g.name.clone(), g)).collect();
    for g in &s.gpus {
        let ok = pos_finite(g.vram_gb)
            && pos_finite(g.prefill_tps)
            && pos_finite(g.decode_tps)
            && pos_finite(g.encode_ips)
            && g.decode_batch_slope.is_finite()
            && g.decode_batch_slope >= 0.0;
        if !ok {
            errs.push(format!(
                "gpu '{}': vram_gb, prefill_tps, decode_tps and encode_ips must be > 0 and decode_batch_slope >= 0",
                g.name
            ));
        }
        catalog.insert(g.name.clone(), g.clone());
    }

    // ---- nodes
    if s.nodes.is_empty() {
        errs.push("no nodes defined".into());
    }
    let mut node_ids: BTreeMap<&str, NodeId> = BTreeMap::new();
    for (i, n) in s.nodes.iter().enumerate() {
        if n.name.trim().is_empty() {
            errs.push(format!("node #{i} has an empty name"));
        }
        if node_ids.insert(n.name.as_str(), NodeId(i as u32)).is_some() {
            errs.push(format!("node name '{}' is used twice", n.name));
        }
        if n.kind == NodeKind::Switch && !n.gpus.is_empty() {
            errs.push(format!("node '{}' is a switch but lists GPUs (only hosts hold GPU cards)", n.name));
        }
        for g in &n.gpus {
            if !catalog.contains_key(g) {
                errs.push(format!(
                    "node '{}': unknown GPU '{g}' (known: {})",
                    n.name,
                    catalog.keys().cloned().collect::<Vec<_>>().join(", ")
                ));
            }
        }
    }
    let gateway = match node_ids.get(s.gateway.as_str()) {
        Some(&id) => {
            if s.nodes[id.index()].kind != NodeKind::Host {
                errs.push(format!("gateway '{}' must be a host, not a switch", s.gateway));
            }
            Some(id)
        }
        None => {
            errs.push(format!("gateway '{}' is not a defined node", s.gateway));
            None
        }
    };

    // ---- links
    let mut links = Vec::with_capacity(s.links.len());
    for (i, l) in s.links.iter().enumerate() {
        let a = node_ids.get(l.a.as_str()).copied();
        let b = node_ids.get(l.b.as_str()).copied();
        if a.is_none() {
            errs.push(format!("link #{i}: unknown node '{}'", l.a));
        }
        if b.is_none() {
            errs.push(format!("link #{i}: unknown node '{}'", l.b));
        }
        if !pos_finite(l.bandwidth_gbps) {
            errs.push(format!("link #{i} ({} - {}): bandwidth_gbps must be > 0 (got {})", l.a, l.b, l.bandwidth_gbps));
        }
        if l.latency_us > MAX_LATENCY_US {
            errs.push(format!("link #{i} ({} - {}): latency_us must be <= {MAX_LATENCY_US}", l.a, l.b));
        }
        if let (Some(a), Some(b)) = (a, b) {
            if a == b {
                errs.push(format!("link #{i} connects node '{}' to itself", l.a));
            }
            links.push(LinkInfo {
                id: LinkId(i as u32),
                a,
                b,
                bandwidth_gbps: l.bandwidth_gbps,
                latency_us: l.latency_us,
            });
        }
    }

    // ---- connectivity (every node must be reachable from the gateway)
    if let Some(gw) = gateway {
        if links.len() == s.links.len() {
            let n = s.nodes.len();
            let mut seen = vec![false; n];
            let mut stack = vec![gw.index()];
            seen[gw.index()] = true;
            while let Some(x) = stack.pop() {
                for l in &links {
                    let other = if l.a.index() == x {
                        l.b.index()
                    } else if l.b.index() == x {
                        l.a.index()
                    } else {
                        continue;
                    };
                    if !seen[other] {
                        seen[other] = true;
                        stack.push(other);
                    }
                }
            }
            let unreachable: Vec<&str> =
                (0..n).filter(|&i| !seen[i]).map(|i| s.nodes[i].name.as_str()).collect();
            if !unreachable.is_empty() {
                errs.push(format!(
                    "network is disconnected: no path from gateway '{}' to {}",
                    s.gateway,
                    unreachable.join(", ")
                ));
            }
        }
    }

    // ---- workers
    let configs: Vec<WorkerConfig> = if s.workers.is_empty() {
        // Default deployment: one aggregated engine per GPU card.
        s.nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Host)
            .flat_map(|n| {
                (0..n.gpus.len() as u32).map(move |g| WorkerConfig {
                    name: None,
                    node: n.name.clone(),
                    gpu: g,
                    role: WorkerRole::Aggregated,
                })
            })
            .collect()
    } else {
        s.workers.clone()
    };
    if configs.is_empty() {
        errs.push("no workers: no worker is configured and no host has a GPU".into());
    }
    let mut nodes: Vec<NodeInfo> = s
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| NodeInfo {
            id: NodeId(i as u32),
            name: n.name.clone(),
            kind: n.kind,
            gpus: n
                .gpus
                .iter()
                .enumerate()
                .map(|(gi, g)| GpuSlot { index: gi as u32, gpu: g.clone(), worker: None })
                .collect(),
            pos: n.pos,
        })
        .collect();
    let mut workers = Vec::with_capacity(configs.len());
    let mut names: BTreeMap<String, usize> = BTreeMap::new();
    for (i, wc) in configs.iter().enumerate() {
        let name = wc.name.clone().unwrap_or_else(|| format!("{}/gpu{}", wc.node, wc.gpu));
        if names.insert(name.clone(), i).is_some() {
            errs.push(format!("worker name '{name}' is used twice"));
        }
        let Some(&node) = node_ids.get(wc.node.as_str()) else {
            errs.push(format!("worker '{name}': unknown node '{}'", wc.node));
            continue;
        };
        let ncfg = &s.nodes[node.index()];
        if ncfg.kind != NodeKind::Host {
            errs.push(format!("worker '{name}': node '{}' is a switch", wc.node));
            continue;
        }
        let Some(gpu_name) = ncfg.gpus.get(wc.gpu as usize) else {
            errs.push(format!(
                "worker '{name}': node '{}' has no GPU #{} (it has {} GPU(s); indices start at 0)",
                wc.node,
                wc.gpu,
                ncfg.gpus.len()
            ));
            continue;
        };
        let slot = &mut nodes[node.index()].gpus[wc.gpu as usize];
        if let Some(other) = slot.worker {
            errs.push(format!(
                "worker '{name}': GPU #{} of node '{}' is already used by worker '{}' (one worker per card)",
                wc.gpu, wc.node, workers.get(other.index()).map(|w: &WorkerInfo| w.name.as_str()).unwrap_or("?")
            ));
            continue;
        }
        let Some(gpu) = catalog.get(gpu_name) else { continue }; // already reported
        let id = WorkerId(workers.len() as u32);
        slot.worker = Some(id);
        let kv_capacity_blocks = if wc.role == WorkerRole::Encode {
            if m.vision.is_none() {
                errs.push(format!("worker '{name}': role 'encode' needs a vision model (model.vision is not set)"));
            }
            0
        } else {
            let cap = kv_capacity_blocks(gpu, m, e);
            if cap == 0 && e.kv_block_size > 0 && m.kv_bytes_per_token > 0 {
                errs.push(format!(
                    "worker '{name}': model weights ({:.1} GB) + engine overhead ({:.1} GB) leave no room for KV cache in the {:.0} GB of a {}",
                    m.weights_gb, e.gpu_memory_overhead_gb, gpu.vram_gb, gpu.name
                ));
            }
            cap
        };
        workers.push(WorkerInfo {
            id,
            name,
            role: wc.role,
            node,
            gpu_index: wc.gpu,
            gpu: gpu.clone(),
            kv_capacity_blocks,
            max_batch_size: e.max_batch_size,
            alive: true,
        });
    }
    if !configs.is_empty() && workers.len() == configs.len() {
        if !workers.iter().any(|w| w.role.can_prefill()) {
            errs.push("no worker can prefill (need a prefill, decode or aggregated worker)".into());
        }
        if !workers.iter().any(|w| w.role.can_decode()) {
            errs.push("no worker can decode (need a decode or aggregated worker)".into());
        }
    }

    if errs.len() > start_errs {
        return None;
    }
    let paths = compute_paths(nodes.len(), &links, e);
    Some(ClusterInfo {
        model: m.clone(),
        kv_block_size: e.kv_block_size,
        nodes,
        links,
        gateway: gateway?,
        workers,
        paths,
    })
}

fn validate_pool(p: &Pool, what: &str, needs_tokens: bool, errs: &mut Vec<String>) {
    if !(p.zipf_s.is_finite() && p.zipf_s >= 0.0) {
        errs.push(format!("{what}: zipf_s must be >= 0 (got {})", p.zipf_s));
    }
    if needs_tokens && p.count > 0 {
        match &p.tokens {
            Some(d) => validate_dist(d, &format!("{what}.tokens"), errs),
            None => errs.push(format!("{what}: `tokens` (item length distribution) is required")),
        }
    }
}

fn validate_workload(s: &Scenario, errs: &mut Vec<String>) {
    let w = &s.workload;
    if w.classes.is_empty() {
        errs.push("workload has no traffic classes ([[workload.classes]] is empty)".into());
    }
    if w.max_sessions == Some(0) {
        errs.push("workload.max_sessions is 0: the workload would be empty".into());
    }
    let mut total_weight = 0.0;
    for c in &w.classes {
        let what = format!("class '{}'", c.name);
        if !(c.weight.is_finite() && c.weight >= 0.0) {
            errs.push(format!("{what}: weight must be >= 0 (got {})", c.weight));
        } else {
            total_weight += c.weight;
        }
        validate_pool(&c.system_prompts, &format!("{what}.system_prompts"), true, errs);
        validate_dist(&c.turns, &format!("{what}.turns"), errs);
        validate_dist(&c.user_tokens, &format!("{what}.user_tokens"), errs);
        validate_dist(&c.output_tokens, &format!("{what}.output_tokens"), errs);
        validate_dist(&c.think_time_s, &format!("{what}.think_time_s"), errs);
        if let Some(d) = &c.docs {
            if d.pool.count == 0 {
                errs.push(format!("{what}.docs.pool.count must be > 0"));
            }
            validate_pool(&d.pool, &format!("{what}.docs.pool"), true, errs);
            validate_dist(&d.per_turn, &format!("{what}.docs.per_turn"), errs);
        }
        if let Some(im) = &c.images {
            if s.model.vision.is_none() {
                errs.push(format!(
                    "{what} attaches images but model '{}' has no `vision` section (it is not a VLM)",
                    s.model.name
                ));
            }
            if im.pool.count == 0 {
                errs.push(format!("{what}.images.pool.count must be > 0"));
            }
            validate_pool(&im.pool, &format!("{what}.images.pool"), false, errs);
            validate_dist(&im.per_session, &format!("{what}.images.per_session"), errs);
        }
    }
    if !w.classes.is_empty() && total_weight <= 0.0 {
        errs.push("workload class weights sum to 0".into());
    }
    let rate_ok = |r: f64| r.is_finite() && r >= 0.0;
    let max_rate = match &w.arrival {
        Arrival::Poisson { rate } | Arrival::Constant { rate } => {
            if !rate_ok(*rate) {
                errs.push(format!("arrival rate must be >= 0 (got {rate})"));
            }
            *rate
        }
        Arrival::Ramp { from, to, over_s } => {
            if !rate_ok(*from) || !rate_ok(*to) || !(over_s.is_finite() && *over_s >= 0.0) {
                errs.push(format!("ramp arrival needs from, to, over_s >= 0 (got {from}, {to}, {over_s})"));
            }
            from.max(*to)
        }
        Arrival::Bursty { base, burst, period_s, duty } => {
            if !rate_ok(*base) || !rate_ok(*burst) {
                errs.push(format!("bursty arrival rates must be >= 0 (got base={base}, burst={burst})"));
            }
            if !pos_finite(*period_s) || !(0.0..=1.0).contains(duty) {
                errs.push(format!("bursty arrival needs period_s > 0 and 0 <= duty <= 1 (got {period_s}, {duty})"));
            }
            base.max(*burst)
        }
        Arrival::Steps { steps } => {
            if steps.is_empty() {
                errs.push("steps arrival needs at least one step".into());
            }
            let mut prev = f64::NEG_INFINITY;
            for st in steps {
                if !rate_ok(st.rate) || !(st.at_s.is_finite() && st.at_s >= 0.0) {
                    errs.push(format!("arrival step at {}s: rate and at_s must be >= 0", st.at_s));
                }
                if st.at_s < prev {
                    errs.push("arrival steps must be sorted by at_s".into());
                }
                prev = st.at_s;
            }
            steps.iter().map(|s| s.rate).fold(0.0, f64::max)
        }
    };
    if max_rate.is_finite() && max_rate <= 0.0 {
        errs.push("arrival rate is 0 everywhere: the workload would be empty".into());
    }
}

/// All-pairs shortest paths by latency (ties: fewer hops, then lower link
/// id). Entry `[a][a]` holds the intra-node values.
pub(crate) fn compute_paths(n: usize, links: &[LinkInfo], e: &EngineConfig) -> PathMatrix {
    let mut adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n]; // node -> (neighbour, link index)
    for (li, l) in links.iter().enumerate() {
        adj[l.a.index()].push((l.b.index(), li));
        adj[l.b.index()].push((l.a.index(), li));
    }
    let mut latency_us = vec![u64::MAX; n * n];
    let mut bandwidth = vec![0.0; n * n];
    let mut path_links = vec![Vec::new(); n * n];
    for src in 0..n {
        // Dijkstra on (latency, hops).
        let mut dist = vec![(u64::MAX, u32::MAX); n];
        let mut pred: Vec<Option<usize>> = vec![None; n]; // link index into `links`
        dist[src] = (0, 0);
        let mut heap = BinaryHeap::new();
        heap.push(Reverse((0u64, 0u32, src)));
        while let Some(Reverse((d, h, x))) = heap.pop() {
            if (d, h) > dist[x] {
                continue;
            }
            for &(y, li) in &adj[x] {
                let nd = (d.saturating_add(links[li].latency_us), h + 1);
                let better = nd < dist[y] || (nd == dist[y] && pred[y].is_some_and(|p| li < p));
                if better {
                    let improved = nd < dist[y];
                    dist[y] = nd;
                    pred[y] = Some(li);
                    if improved {
                        heap.push(Reverse((nd.0, nd.1, y)));
                    }
                }
            }
        }
        for (dst, &(dst_latency, _)) in dist.iter().enumerate() {
            let idx = src * n + dst;
            if dst == src {
                latency_us[idx] = e.intra_node_latency_us;
                bandwidth[idx] = e.intra_node_bandwidth_gbps;
                continue;
            }
            if dst_latency == u64::MAX {
                continue; // unreachable (rejected by validation; kept total for safety)
            }
            let mut seq = Vec::new();
            let mut cur = dst;
            let mut bw = f64::INFINITY;
            while cur != src {
                let li = pred[cur].expect("reachable node has a predecessor");
                seq.push(LinkId(li as u32));
                bw = bw.min(links[li].bandwidth_gbps);
                let l = &links[li];
                cur = if l.a.index() == cur { l.b.index() } else { l.a.index() };
            }
            seq.reverse();
            latency_us[idx] = dst_latency;
            bandwidth[idx] = bw;
            path_links[idx] = seq;
        }
    }
    PathMatrix { n: n as u32, latency_us, bandwidth_gbps: bandwidth, links: path_links }
}
