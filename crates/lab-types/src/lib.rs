//! `lab-types` -- the shared contract of routerlab.
//!
//! Every other crate (engine, routers, server) and the dashboard build
//! against these types, so this crate holds no logic beyond small helpers:
//!
//! * [`ids`]      -- identifiers and the simulated clock
//! * [`scenario`] -- what you write in a scenario file (hardware, network,
//!                   workers, workload, router, engine knobs)
//! * [`cluster`]  -- the resolved static view of a cluster
//! * [`kv`]       -- KV block hashing (shared by workers and routers)
//! * [`router`]   -- the `Router` trait and everything a router sees
//! * [`wire`]     -- JSON exchanged with the dashboard

pub mod cluster;
pub mod ids;
pub mod kv;
pub mod router;
pub mod scenario;
pub mod wire;

pub use cluster::*;
pub use ids::*;
pub use router::*;
pub use scenario::*;
pub use wire::*;

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
name = "sample"
gateway = "gw"
seed = 7

[model]
name = "llama-8b-q4"
weights_gb = 5.5
kv_bytes_per_token = 131072
max_context_tokens = 8192

[[nodes]]
name = "gw"

[[nodes]]
name = "sw"
kind = "switch"

[[nodes]]
name = "pc-1"
gpus = ["rtx-4090"]

[[links]]
a = "gw"
b = "sw"
bandwidth_gbps = 1.0
latency_us = 200

[[links]]
a = "sw"
b = "pc-1"
bandwidth_gbps = 1.0
latency_us = 200

[[workers]]
node = "pc-1"
role = "aggregated"

[workload]
arrival = { kind = "poisson", rate = 2.0 }

[[workload.classes]]
name = "chat"
system_prompts = { count = 4, zipf_s = 1.0, tokens = { dist = "uniform", min = 200, max = 800 } }
turns = { dist = "uniform", min = 1, max = 6 }
user_tokens = { dist = "log_normal", median = 60, sigma = 0.6, max = 400 }
output_tokens = { dist = "log_normal", median = 150, sigma = 0.5, max = 600 }
think_time_s = { dist = "exponential", mean = 5.0 }

[router]
kind = "kv"
params = { overlap_score_credit = 1.0 }
"#;

    #[test]
    fn scenario_toml_and_json_roundtrip() {
        let s: Scenario = toml::from_str(SAMPLE).expect("toml parses");
        assert_eq!(s.engine, EngineConfig::default());
        assert_eq!(s.nodes[1].kind, NodeKind::Switch);
        assert_eq!(s.workers[0].role, WorkerRole::Aggregated);
        let json = serde_json::to_string(&s).unwrap();
        let back: Scenario = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn wire_enums_are_tagged() {
        let c = SimCommand::SetArrivalScale { scale: 2.0 };
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"type":"set_arrival_scale","scale":2.0}"#);
        let c = ControlRequest::Step { sim_ms: 100.0 };
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"action":"step","sim_ms":100.0}"#);
        assert_eq!(serde_json::to_string(&WsMessage::Idle).unwrap(), r#"{"type":"idle"}"#);
        assert_eq!(serde_json::to_string(&BlockHash(255)).unwrap(), r#""00000000000000ff""#);
        assert_eq!(serde_json::to_string(&WorkerId(3)).unwrap(), "3");
    }
}
