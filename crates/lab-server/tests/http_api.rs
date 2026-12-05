//! The REST API on a real server (ephemeral port): every endpoint of
//! ARCHITECTURE §6, its error paths, and the run-control semantics.

mod common;

use common::net::*;
use common::preset;
use lab_types::*;
use serde_json::Value;

#[tokio::test(flavor = "multi_thread")]
async fn meta_and_scenarios() {
    let s = TestServer::start().await;
    let meta: Meta = s.get("/api/meta").await;
    let ids: Vec<&str> = meta.scenarios.iter().map(|m| m.id.as_str()).collect();
    for want in ["burst-overload", "homelab-3pc", "homelab-disagg", "rack-prefix-heavy", "steady-chat", "vlm-epd"] {
        assert!(ids.contains(&want), "{ids:?}");
    }
    assert_eq!(meta.routers, lab_router::descriptors());
    assert_eq!(meta.gpu_catalog, builtin_gpu_catalog());
    let sc: Scenario = s.get("/api/scenarios/homelab-3pc").await;
    assert_eq!(sc, preset("homelab-3pc"));
    let e = s.err("GET", "/api/scenarios/nope", None, 404).await;
    assert!(e.contains("homelab-3pc"), "lists the known ids: {e}");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_error_is_an_api_error() {
    let s = TestServer::start().await;
    // Idle: nothing to inspect or control.
    for path in ["/api/sim/state", "/api/sim/summary", "/api/sim/records?limit=3"] {
        s.err("GET", path, None, 404).await;
    }
    s.err("POST", "/api/sim/control", Some(r#"{"action":"pause"}"#), 404).await;
    s.err("POST", "/api/sim/control", Some(r#"{"action":"step","sim_ms":10}"#), 404).await;
    s.err("POST", "/api/sim/command", Some(r#"{"type":"set_arrival_scale","scale":2}"#), 404).await;
    // ... but stopping is idempotent.
    let st: RunStatus = s.post("/api/sim/control", &ControlRequest::Stop).await;
    assert_eq!(st.run_id, 0);
    // Transport-level problems.
    s.err("GET", "/api/nope", None, 404).await;
    s.err("GET", "/api", None, 404).await;
    s.err("DELETE", "/api/meta", None, 405).await;
    s.err("GET", "/api/sim/start", None, 405).await;
    s.err("POST", "/api/sim/start", Some("{not json"), 400).await;
    s.err("POST", "/api/sim/control", Some(r#"{"action":"bogus"}"#), 422).await;
    let (status, text) = s.raw("POST", "/api/sim/start", Some(("text/plain", "{}"))).await;
    assert_eq!(status, 415);
    let _: ApiError = decode(&text);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn start_validates_its_input() {
    let s = TestServer::start().await;
    let e = s.err("POST", "/api/sim/start", Some("{}"), 400).await;
    assert!(e.contains("scenario_id"), "{e}");
    s.err("POST", "/api/sim/start", Some(r#"{"scenario_id":"nope"}"#), 404).await;
    let bad_router = r#"{"scenario_id":"homelab-3pc","router":{"kind":"nope"}}"#;
    assert!(s.err("POST", "/api/sim/start", Some(bad_router), 400).await.contains("unknown router kind"));
    let bad_param = r#"{"scenario_id":"homelab-3pc","router":{"kind":"kv","params":{"overlap_score_credit":99}}}"#;
    assert!(s.err("POST", "/api/sim/start", Some(bad_param), 400).await.contains("out of range"));
    for speed in ["-1", "1e9"] {
        s.err("POST", "/api/sim/start", Some(&format!(r#"{{"scenario_id":"homelab-3pc","speed":{speed}}}"#)), 400).await;
    }
    // An inline scenario that parses but is invalid: the engine's message.
    let mut bad = preset("homelab-3pc");
    bad.links.clear();
    let body = serde_json::to_string(&StartRequest { scenario: Some(bad), ..Default::default() }).unwrap();
    let e = s.err("POST", "/api/sim/start", Some(&body), 400).await;
    assert!(e.contains("invalid scenario"), "{e}");
    // Nothing was started by any of that.
    s.err("GET", "/api/sim/state", None, 404).await;

    // A valid inline scenario with overrides: they are what runs.
    let mut sc = preset("homelab-3pc");
    sc.name = "inline".into();
    let req = StartRequest {
        scenario: Some(sc),
        scenario_id: Some("rack-prefix-heavy".into()), // inline wins
        router: Some(RouterConfig { kind: "p2c".into(), seed: 3, params: Default::default() }),
        seed: Some(1234),
        speed: Some(0.0),
        paused: true,
    };
    let st = s.start_run(&req).await;
    assert_eq!((st.state, st.speed, st.run_id), (RunState::Paused, 0.0, 1));
    let snap = s.state().await;
    assert_eq!((snap.now_us, snap.router.kind.as_str(), snap.workers.len()), (0, "p2c", 3));
    let summary: RunSummary = s.get("/api/sim/summary").await;
    assert_eq!(summary.scenario, "inline");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn run_control_semantics() {
    let s = TestServer::start().await;
    let st = s.start_run(&start_req("homelab-3pc", 1.0, true)).await;
    assert_eq!(st.state, RunState::Paused);

    // Paused: time does not move.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(s.state().await.now_us, 0);

    // Step: exactly that much simulated time, then paused; replies when done.
    let st = s.control(ControlRequest::Step { sim_ms: 1500.0 }).await;
    assert_eq!(st.state, RunState::Paused);
    assert_eq!(s.state().await.now_us, 1_500_000);
    let st = s.control(ControlRequest::Step { sim_ms: 0.25 }).await;
    assert_eq!(st.state, RunState::Paused);
    assert_eq!(s.state().await.now_us, 1_500_250);
    // A long step at speed 1 still runs flat out.
    let t0 = std::time::Instant::now();
    s.control(ControlRequest::Step { sim_ms: 120_000.0 }).await;
    assert!(t0.elapsed().as_secs_f64() < 5.0);
    assert_eq!(s.state().await.now_us, 121_500_250);
    for bad in [r#"{"action":"step","sim_ms":0}"#, r#"{"action":"step","sim_ms":-5}"#, r#"{"action":"step","sim_ms":1e12}"#] {
        s.err("POST", "/api/sim/control", Some(bad), 400).await;
    }

    // Resume runs at `speed` simulated s per wall s.
    s.control(ControlRequest::SetSpeed { speed: 10.0 }).await;
    let st = s.control(ControlRequest::Resume).await;
    assert_eq!((st.state, st.speed), (RunState::Running, 10.0));
    let a = s.state().await.now_us;
    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
    let b = s.state().await.now_us;
    let rate = (b - a) as f64 / 1e6;
    assert!((5.0..15.0).contains(&rate), "speed 10 advanced {rate} simulated s in 1 wall s");
    let st = s.control(ControlRequest::Resume).await; // idempotent
    assert_eq!(st.state, RunState::Running);
    assert!(st.achieved_speed > 3.0 && st.achieved_speed < 20.0, "achieved {}", st.achieved_speed);

    // Pause freezes the clock.
    let st = s.control(ControlRequest::Pause).await;
    assert_eq!((st.state, st.achieved_speed), (RunState::Paused, 0.0));
    let a = s.state().await.now_us;
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert_eq!(s.state().await.now_us, a);

    for bad in [r#"{"action":"set_speed","speed":-1}"#, r#"{"action":"set_speed","speed":1e9}"#] {
        s.err("POST", "/api/sim/control", Some(bad), 400).await;
    }
    // Speed 0 = as fast as possible.
    let st = s.control(ControlRequest::SetSpeed { speed: 0.0 }).await;
    assert_eq!(st.speed, 0.0);
    s.control(ControlRequest::Resume).await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let st = s.control(ControlRequest::Pause).await;
    let snap = s.state().await;
    assert!(snap.now_us > 300 * US_PER_S || snap.finished, "flat out reached only {} s", snap.now_us / US_PER_S);
    assert_eq!(st.state, if snap.finished { RunState::Finished } else { RunState::Paused });

    // Stop unloads.
    let st = s.control(ControlRequest::Stop).await;
    assert_eq!(st.run_id, 1);
    s.err("GET", "/api/sim/state", None, 404).await;
    s.stop().await;
}

/// A run whose workload ends reports `Finished` and stays inspectable.
#[tokio::test(flavor = "multi_thread")]
async fn finished_run_stays_inspectable() {
    let s = TestServer::start().await;
    let mut sc = preset("homelab-3pc");
    sc.duration_s = Some(20.0);
    let req = StartRequest { scenario: Some(sc), speed: Some(0.0), ..Default::default() };
    s.start_run(&req).await;
    let mut snap = s.state().await;
    for _ in 0..100 {
        if snap.finished {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        snap = s.state().await;
    }
    assert!(snap.finished && snap.totals.in_flight == 0 && snap.totals.completed > 0, "{:?}", snap.totals);
    let st = s.control(ControlRequest::Resume).await;
    assert_eq!(st.state, RunState::Finished);
    let e = s.err("POST", "/api/sim/control", Some(r#"{"action":"step","sim_ms":100}"#), 409).await;
    assert!(e.contains("finished"), "{e}");
    // Time no longer moves, and everything can still be read.
    let t = snap.now_us;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(s.state().await.now_us, t);
    let summary: RunSummary = s.get("/api/sim/summary").await;
    assert_eq!(summary.totals.completed, snap.totals.completed);
    let recs: Vec<RequestRecord> = s.get("/api/sim/records?limit=5").await;
    assert_eq!(recs.len(), 5);
    // Commands are still accepted (they change nothing that runs).
    s.command(SimCommand::SetRouter { config: RouterConfig { kind: "round-robin".into(), seed: 0, params: Default::default() } }).await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_validate_and_apply() {
    let s = TestServer::start().await;
    s.start_run(&start_req("homelab-disagg", 1.0, true)).await;
    let cmd = "/api/sim/command";
    for bad in [
        r#"{"type":"set_arrival_scale","scale":-1}"#,
        r#"{"type":"set_arrival_scale","scale":1e9}"#,
        r#"{"type":"set_router","config":{"kind":"nope"}}"#,
        r#"{"type":"set_router","config":{"kind":"kv","params":{"bogus":1}}}"#,
        r#"{"type":"set_router_param","name":"bogus","value":1}"#,
        r#"{"type":"set_router_param","name":"overlap_score_credit","value":-3}"#,
        r#"{"type":"set_worker_alive","worker":99,"alive":false}"#,
        r#"{"type":"set_link","link":99,"bandwidth_gbps":1}"#,
        r#"{"type":"set_link","link":0}"#,
        r#"{"type":"set_link","link":0,"bandwidth_gbps":0}"#,
        r#"{"type":"set_link","link":0,"latency_us":999999999}"#,
    ] {
        s.err("POST", cmd, Some(bad), 400).await;
    }
    s.err("POST", cmd, Some(r#"{"type":"nope"}"#), 422).await;

    s.command(SimCommand::SetArrivalScale { scale: 2.5 }).await;
    s.command(SimCommand::SetRouter { config: RouterConfig { kind: "kv-plus".into(), seed: 1, params: Default::default() } }).await;
    s.command(SimCommand::SetRouterParam { name: "overlap_score_credit".into(), value: 0.5 }).await;
    s.command(SimCommand::SetWorkerAlive { worker: WorkerId(2), alive: false }).await;
    s.command(SimCommand::SetLink { link: LinkId(1), bandwidth_gbps: Some(0.25), latency_us: None }).await;
    // The dashboard sends explicit nulls for "unchanged".
    let (status, _) = s.raw("POST", cmd, Some(("application/json", r#"{"type":"set_link","link":2,"bandwidth_gbps":null,"latency_us":900}"#))).await;
    assert_eq!(status, 200);

    let snap = s.state().await;
    assert_eq!(snap.arrival_scale, 2.5);
    assert_eq!(snap.router.kind, "kv-plus");
    assert_eq!(snap.router.params["overlap_score_credit"], 0.5);
    assert!(!snap.workers[2].alive && snap.workers[3].alive);
    assert_eq!(snap.links[1].bandwidth_gbps, 0.25);
    assert_eq!((snap.links[2].bandwidth_gbps, snap.links[2].latency_us), (2.5, 900));
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn summary_records_and_compare() {
    let s = TestServer::start().await;
    s.start_run(&start_req("homelab-3pc", 1.0, true)).await;
    s.control(ControlRequest::Step { sim_ms: 90_000.0 }).await;

    let recs: Vec<RequestRecord> = s.get("/api/sim/records?limit=7").await;
    assert_eq!(recs.len(), 7);
    let fin: Vec<u64> = recs.iter().map(|r| r.timeline.finish_us.unwrap()).collect();
    assert!(fin.windows(2).all(|w| w[0] >= w[1]), "newest first: {fin:?}");
    let all: Vec<RequestRecord> = s.get("/api/sim/records").await;
    assert!(all.len() > 7 && all.len() <= lab_server::server::DEFAULT_RECORDS);
    let none: Vec<RequestRecord> = s.get("/api/sim/records?limit=0").await;
    assert!(none.is_empty());
    s.err("GET", "/api/sim/records?limit=abc", None, 400).await;
    s.err("GET", "/api/sim/records?lmit=3", None, 400).await;
    let summary: RunSummary = s.get("/api/sim/summary").await;
    assert!(summary.totals.completed >= all.len() as u64 && summary.sim_duration_s == 90.0);

    // Compare runs headless and leaves the live run alone.
    let before = s.state().await;
    let req = CompareRequest {
        scenario_id: Some("homelab-3pc".into()),
        scenario: None,
        routers: ["round-robin", "kv"].iter().map(|k| RouterConfig { kind: k.to_string(), seed: 0, params: Default::default() }).collect(),
        duration_s: Some(60.0),
        seed: Some(5),
    };
    let resp: CompareResponse = s.post("/api/compare", &req).await;
    assert_eq!(resp.runs.len(), 2);
    assert_eq!((resp.runs[0].router.kind.as_str(), resp.runs[1].router.kind.as_str()), ("round-robin", "kv"));
    assert!(resp.runs.iter().all(|r| r.totals.completed > 20 && r.totals.in_flight == 0));
    // Same request, same answer (deterministic).
    let again: CompareResponse = s.post("/api/compare", &req).await;
    assert_eq!(again, resp);
    assert_eq!(s.state().await, before, "compare must not touch the live simulation");

    for bad in [
        r#"{"scenario_id":"homelab-3pc","routers":[]}"#,
        r#"{"scenario_id":"homelab-3pc","routers":[{"kind":"nope"}]}"#,
        r#"{"scenario_id":"homelab-3pc","routers":[{"kind":"kv"}],"duration_s":1e9}"#,
        r#"{"scenario_id":"homelab-3pc","routers":[{"kind":"kv"}],"duration_s":-1}"#,
        r#"{"routers":[{"kind":"kv"}]}"#,
    ] {
        s.err("POST", "/api/compare", Some(bad), 400).await;
    }
    let many: Vec<Value> = (0..13).map(|_| serde_json::json!({"kind": "kv"})).collect();
    let body = serde_json::json!({"scenario_id": "homelab-3pc", "routers": many}).to_string();
    s.err("POST", "/api/compare", Some(&body), 400).await;
    s.err("POST", "/api/compare", Some(r#"{"scenario_id":"nope","routers":[{"kind":"kv"}]}"#), 404).await;
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn static_files_with_spa_fallback() {
    let s = TestServer::start().await;
    let (status, body) = s.raw("GET", "/", None).await;
    assert_eq!(status, 200);
    assert!(body.contains("FAKE-DASHBOARD"));
    let (status, body) = s.raw("GET", "/assets/app.js", None).await;
    assert!(status == 200 && body.contains("FAKE-JS"));
    // Client-side routes get the app.
    let (status, body) = s.raw("GET", "/runs/42/details", None).await;
    assert!(status == 200 && body.contains("FAKE-DASHBOARD"));
    // CORS is permissive (a local dev tool).
    let res = s.http.get(s.url("/api/meta")).header("origin", "http://localhost:5173").send().await.unwrap();
    assert_eq!(res.headers().get("access-control-allow-origin").unwrap(), "*");
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn helpful_page_without_a_dashboard_build() {
    let s = TestServer::start_with(std::env::temp_dir().join("routerlab-no-such-dir")).await;
    let (status, body) = s.raw("GET", "/", None).await;
    assert_eq!(status, 200);
    assert!(body.contains("npm run build") && body.contains("5173"), "{body}");
    let (status, _) = s.raw("GET", "/somewhere", None).await;
    assert_eq!(status, 404);
    // The API works regardless.
    let _: Meta = s.get("/api/meta").await;
    s.stop().await;
}
