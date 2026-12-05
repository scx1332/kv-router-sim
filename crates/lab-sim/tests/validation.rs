//! Scenario validation produces clear errors.

mod common;

use common::*;
use lab_sim::{build_cluster, parse_scenario_toml, SimError, Simulation};
use lab_types::*;

fn err(sc: &Scenario) -> String {
    match build_cluster(sc) {
        Ok(_) => panic!("scenario should be invalid"),
        Err(SimError::Invalid(m)) => m,
        Err(e) => panic!("unexpected error kind {e:?}"),
    }
}

fn base() -> Scenario {
    tiny(100, 10, 10, 1.0, 10, 10.0)
}

#[test]
fn base_is_valid() {
    let c = build_cluster(&base()).unwrap();
    assert_eq!(c.workers.len(), 1);
    assert_eq!(c.workers[0].name, "a/gpu0");
    // (24 - 5 - 1) GB / (131072 B * 32) = 4291 blocks
    assert_eq!(c.workers[0].kv_capacity_blocks, 4291);
    assert_eq!(c.path_latency_us(NodeId(0), NodeId(2)), 200);
    assert_eq!(c.path_links(NodeId(2), NodeId(3)), &[LinkId(1), LinkId(2)]);
    assert_eq!(c.path_latency_us(NodeId(2), NodeId(2)), 20, "intra-node");
}

/// (expected message fragment, how to break the scenario)
type Case = (&'static str, Box<dyn Fn(&mut Scenario)>);

#[test]
fn clear_error_messages() {
    let cases: Vec<Case> = vec![
        ("unknown GPU 'rtx-9999'", Box::new(|s| s.nodes[2].gpus = vec!["rtx-9999".into()])),
        ("unknown node 'nope'", Box::new(|s| s.links[0].a = "nope".into())),
        ("network is disconnected", Box::new(|s| { s.links.remove(2); })),
        ("leave no room for KV cache", Box::new(|s| s.model.weights_gb = 30.0)),
        ("has no GPU #3", Box::new(|s| s.workers[0].gpu = 3)),
        ("already used by worker", Box::new(|s| {
            let w = s.workers[0].clone();
            s.workers.push(WorkerConfig { name: Some("other".into()), ..w });
        })),
        ("no traffic classes", Box::new(|s| s.workload.classes.clear())),
        ("has no `vision` section", Box::new(|s| {
            s.workload.classes[0].images = Some(ImagesConfig {
                pool: Pool { count: 5, zipf_s: 0.0, tokens: None },
                per_session: Dist::Fixed { value: 1.0 },
            })
        })),
        ("needs a vision model", Box::new(|s| s.workers[0].role = WorkerRole::Encode)),
        ("no worker can decode", Box::new(|s| s.workers[0].role = WorkerRole::Prefill)),
        ("gateway 'zz' is not a defined node", Box::new(|s| s.gateway = "zz".into())),
        ("is a switch", Box::new(|s| s.workers[0].node = "sw".into())),
        ("max_sessions is 0", Box::new(|s| s.workload.max_sessions = Some(0))),
        ("arrival rate is 0 everywhere", Box::new(|s| s.workload.arrival = Arrival::Poisson { rate: 0.0 })),
        ("uniform needs 0 <= min <= max", Box::new(|s| s.workload.classes[0].turns = Dist::Uniform { min: 5.0, max: 1.0 })),
        ("bandwidth_gbps must be > 0", Box::new(|s| s.links[1].bandwidth_gbps = 0.0)),
        ("kv_block_size must be > 0", Box::new(|s| s.engine.kv_block_size = 0)),
        ("used twice", Box::new(|s| s.nodes[3].name = "a".into())),
        ("`tokens` (item length distribution) is required", Box::new(|s| s.workload.classes[0].system_prompts.tokens = None)),
    ];
    for (needle, mutate) in cases {
        let mut sc = base();
        mutate(&mut sc);
        let msg = err(&sc);
        assert!(msg.contains(needle), "expected `{needle}` in:\n{msg}");
        // Simulation::new reports the same error.
        assert!(Simulation::new(sc, Box::new(RoundRobin::default())).is_err());
    }
}

#[test]
fn all_problems_reported_at_once() {
    let mut sc = base();
    sc.model.weights_gb = 30.0;
    sc.workload.classes.clear();
    sc.links[0].bandwidth_gbps = -1.0;
    let msg = err(&sc);
    assert!(msg.contains("no room for KV") && msg.contains("no traffic classes") && msg.contains("bandwidth_gbps"), "{msg}");
    assert_eq!(msg.lines().count(), 3, "{msg}");
}

#[test]
fn parse_errors() {
    assert!(matches!(parse_scenario_toml("this is = = not toml"), Err(SimError::Parse(_))));
    let e = parse_scenario_toml("name = \"x\"").unwrap_err();
    assert!(e.to_string().contains("missing field"), "{e}");
}

#[test]
fn empty_workers_means_one_aggregated_worker_per_gpu() {
    let mut sc = base();
    sc.workers.clear();
    sc.nodes[2].gpus = vec!["rtx-3090".into(), "rtx-4090".into()];
    let c = build_cluster(&sc).unwrap();
    let names: Vec<&str> = c.workers.iter().map(|w| w.name.as_str()).collect();
    assert_eq!(names, ["a/gpu0", "a/gpu1", "b/gpu0"]);
    assert!(c.workers.iter().all(|w| w.role == WorkerRole::Aggregated && w.alive));
    assert_eq!(c.nodes[2].gpus[1].worker, Some(WorkerId(1)));
    assert_eq!(c.workers[0].gpu.name, "rtx-3090");
}

#[test]
fn custom_gpus_override_the_catalog() {
    let mut sc = base();
    let mut g = builtin_gpu_catalog().into_iter().find(|g| g.name == "rtx-4090").unwrap();
    g.vram_gb = 48.0; // a modded card
    sc.gpus.push(g);
    let c = build_cluster(&sc).unwrap();
    assert_eq!(c.workers[0].gpu.vram_gb, 48.0);
    assert!(c.workers[0].kv_capacity_blocks > 4291);
}
