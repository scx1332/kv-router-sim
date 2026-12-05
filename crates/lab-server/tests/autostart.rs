//! `routerlab serve --autostart`: the always-on mode. A run exists without
//! anyone POSTing, and the server comes back to the configured scenario by
//! itself -- `linger` after a run finishes or after it goes idle -- with the
//! next seed each time. Lingers here are a few hundred ms and runs a few
//! simulated seconds, so every cycle takes well under a second.

mod common;

use common::net::*;
use lab_server::live::Autostart;
use lab_types::*;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const LINGER: Duration = Duration::from_millis(300);
/// The linger, minus slack for the two messages' delivery jitter: a restart
/// observed sooner than this after the server started resting is a bug.
const AT_LEAST: Duration = Duration::from_millis(240);

/// `steady-chat` with a short arrival window.
fn auto(duration_s: f64, speed: f64, router: Option<&str>) -> Autostart {
    let mut sc = common::preset("steady-chat");
    sc.duration_s = Some(duration_s);
    let router = router.map(|r| lab_server::headless::parse_router(r).unwrap());
    Autostart::new(sc, router, speed, LINGER).unwrap()
}

fn hello_parts(m: WsMessage) -> (RunStatus, Scenario) {
    match m {
        WsMessage::Hello { run, scenario, .. } => (run, scenario),
        other => panic!("expected hello, got {}", brief(&other)),
    }
}

fn finished(run_id: u64) -> impl Fn(&WsMessage) -> bool {
    move |m| snapshot_of(m).is_some_and(|(r, s)| r.run_id == run_id && r.state == RunState::Finished && s.finished)
}

/// No POST: the run is there before the first request is answered, with the
/// configured router, speed and the scenario's own seed.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_exists_right_after_startup() {
    let a = auto(600.0, 2.0, Some("rr"));
    let seed = a.scenario.seed;
    let s = TestServer::start_autostart(a).await;
    let snap = s.state().await; // 200, not "no simulation is loaded"
    assert!(!snap.finished);
    let mut ws = s.ws().await;
    let (run, scenario) = hello_parts(ws.next().await);
    assert_eq!((run.run_id, run.state, run.speed), (1, RunState::Running, 2.0));
    assert_eq!(scenario.name, common::preset("steady-chat").name);
    assert_eq!(scenario.seed, seed);
    assert_eq!(scenario.router.kind, "round-robin", "--autostart-router replaces the scenario's [router]");
    s.stop().await;
}

/// Finished -> linger -> the scenario again, with a new run_id, the next seed
/// and the configured speed (not the "max" someone left behind).
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_run_is_restarted_with_the_next_seed() {
    let s = TestServer::start_autostart(auto(5.0, 1.0, None)).await;
    let mut ws = s.ws().await;
    let (run, first) = hello_parts(ws.next().await);
    assert_eq!(run.run_id, 1);
    let mut seed = first.seed;
    for want_id in [2, 3] {
        // Flat out: the 5 simulated seconds are over at once.
        s.control(ControlRequest::SetSpeed { speed: 0.0 }).await;
        ws.until(finished(want_id - 1)).await;
        let rested = Instant::now();
        // The finished run stays inspectable during the linger.
        let summary: RunSummary = s.get("/api/sim/summary").await;
        assert_eq!(summary.scenario, first.name);
        let (m, skipped) = ws.until(is_hello).await;
        let waited = rested.elapsed();
        let (run, scenario) = hello_parts(m);
        assert_eq!((run.run_id, run.state), (want_id, RunState::Running));
        assert_eq!(run.speed, 1.0, "the configured speed is re-applied");
        assert_eq!(scenario.seed, seed + 1, "each automatic start uses the next seed");
        assert_eq!(scenario.name, first.name);
        assert!(waited >= AT_LEAST, "restarted {waited:?} after finishing (linger {LINGER:?})");
        assert!(waited < Duration::from_secs(3), "restarted only {waited:?} after finishing");
        assert!(!skipped.iter().any(|m| matches!(m, WsMessage::Idle)), "finished -> new run directly, never idle");
        seed = scenario.seed;
    }
    s.stop().await;
}

/// Stop -> idle -> linger -> the scenario again.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_stop_it_comes_back() {
    let s = TestServer::start_autostart(auto(600.0, 1.0, None)).await;
    let mut ws = s.ws().await;
    let (_, first) = hello_parts(ws.next().await);
    s.control(ControlRequest::Stop).await;
    ws.until(|m| matches!(m, WsMessage::Idle)).await;
    let rested = Instant::now();
    s.err("GET", "/api/sim/state", None, 404).await;
    let (m, _) = ws.until(is_hello).await;
    let waited = rested.elapsed();
    let (run, scenario) = hello_parts(m);
    assert_eq!((run.run_id, run.state), (2, RunState::Running));
    assert_eq!(scenario.seed, first.seed + 1);
    assert!(waited >= AT_LEAST, "restarted {waited:?} after the stop (linger {LINGER:?})");
    assert!(!s.state().await.finished);
    s.stop().await;
}

/// A paused run is somebody looking at something: it is never replaced.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_run_is_left_alone() {
    let s = TestServer::start_autostart(auto(600.0, 1.0, None)).await;
    let mut ws = s.ws().await;
    hello_parts(ws.next().await);
    s.control(ControlRequest::Pause).await;
    let msgs = ws.collect(LINGER * 4).await;
    assert!(!msgs.iter().any(|m| matches!(m, WsMessage::Hello { .. } | WsMessage::Idle)), "{:?}", msgs.iter().map(brief).collect::<Vec<_>>());
    let last = msgs.iter().rev().find_map(snapshot_of).expect("paused runs still publish");
    assert_eq!((last.0.run_id, last.0.state), (1, RunState::Paused));
    s.stop().await;
}

/// A run someone started from the dashboard also gives way to the default
/// traffic once it has finished and lingered.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_run_gives_way_after_it_finishes() {
    let s = TestServer::start_autostart(auto(600.0, 1.0, None)).await;
    let mut ws = s.ws().await;
    let (_, first) = hello_parts(ws.next().await);
    let mut mine = common::preset("homelab-3pc");
    mine.duration_s = Some(2.0);
    let st = s.start_run(&StartRequest { scenario: Some(mine.clone()), speed: Some(0.0), ..Default::default() }).await;
    assert_eq!(st.run_id, 2);
    let (_, sc) = hello_parts(ws.until(is_hello).await.0);
    assert_eq!(sc.name, mine.name);
    ws.until(finished(2)).await;
    let (run, scenario) = hello_parts(ws.until(is_hello).await.0);
    assert_eq!((run.run_id, run.speed), (3, 1.0));
    assert_eq!(scenario.name, first.name);
    assert_eq!(scenario.seed, first.seed + 1, "the second automatic start");
    s.stop().await;
}

#[test]
fn a_scenario_that_never_ends_is_refused() {
    let mut sc = common::preset("steady-chat");
    sc.duration_s = None;
    let e = Autostart::new(sc, None, 1.0, LINGER).unwrap_err();
    assert!(e.contains("duration_s"), "{e}");
}

/// `routerlab serve` with a bad autostart flag must exit at startup with a
/// clear message (and never start serving).
#[test]
fn bad_autostart_flags_fail_at_startup() {
    let cases: [(&[&str], &str); 6] = [
        (&["--autostart", "no-such-preset"], "unknown scenario `no-such-preset`"),
        (&["--autostart", "steady-chat", "--autostart-router", "nope"], "nope"),
        (&["--autostart", "steady-chat", "--autostart-router", "rr,kv"], "expected one router"),
        (&["--autostart", "steady-chat", "--autostart-speed=-1"], "speed must be between"),
        (&["--autostart", "steady-chat", "--autostart-linger=-5"], "--autostart-linger"),
        (&["--autostart-speed", "2"], "--autostart"), // needs --autostart
    ];
    let dir = lab_server::presets::default_dir("scenarios");
    for (args, want) in cases {
        let mut child = Command::new(env!("CARGO_BIN_EXE_routerlab"))
            .arg("--scenarios")
            .arg(&dir)
            .args(["serve", "--host", "127.0.0.1", "--port", "0"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A valid configuration would serve forever: give up after 10 s.
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("serve {args:?} did not fail at startup");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut err = String::new();
        child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
        assert!(!status.success(), "{args:?}");
        assert!(err.contains(want), "{args:?}: expected `{want}` in: {err}");
        assert!(!err.contains("listening"), "{args:?} started serving: {err}");
    }
}
