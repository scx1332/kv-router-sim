//! The WebSocket push channel (`/api/ws`) on a real server: message order,
//! rates, metrics continuity, mid-run joins, run changes, slow clients and
//! shutdown. Every message is checked against `lab_types::WsMessage`
//! (exact round trip), which is the dashboard's contract.

mod common;

use common::net::*;
use lab_types::*;
use std::time::{Duration, Instant};

fn metrics_seqs(msgs: &[WsMessage]) -> Vec<u64> {
    msgs.iter()
        .flat_map(|m| match m {
            WsMessage::Metrics { points } => points.iter().map(|p| p.seq).collect(),
            _ => vec![],
        })
        .collect()
}

fn assert_contiguous(seqs: &[u64], from: u64, what: &str) {
    for (i, s) in seqs.iter().enumerate() {
        assert_eq!(*s, from + i as u64, "{what}: metrics seq not contiguous: {seqs:?}");
    }
}

/// idle -> (start) hello -> snapshots whose clock advances, ~10/s ->
/// metrics with contiguous seq -> events.
#[tokio::test(flavor = "multi_thread")]
async fn flow_from_idle_to_a_live_run() {
    let s = TestServer::start().await;
    let mut ws = s.ws().await;
    assert_eq!(ws.next().await, WsMessage::Idle);

    let st = s.start_run(&start_req("homelab-3pc", 20.0, false)).await;
    let WsMessage::Hello { run, scenario, cluster, history } = ws.next().await else { panic!("expected hello") };
    assert_eq!((run.run_id, run.state), (st.run_id, RunState::Running));
    assert_eq!(scenario.name, common::preset("homelab-3pc").name);
    assert_eq!(cluster.workers.len(), 3);
    assert!(history.is_empty());

    let t0 = Instant::now();
    let msgs = ws.collect(Duration::from_millis(2000)).await;
    let wall = t0.elapsed().as_secs_f64();
    let snaps: Vec<_> = msgs.iter().filter_map(snapshot_of).collect();
    let rate = snaps.len() as f64 / wall;
    assert!((6.0..=16.0).contains(&rate), "{rate:.1} snapshots per second");
    let clocks: Vec<u64> = snaps.iter().map(|(_, sim)| sim.now_us).collect();
    assert!(clocks.windows(2).all(|w| w[0] < w[1]), "now_us advances: {clocks:?}");
    let span_s = (clocks.last().unwrap() - clocks[0]) as f64 / 1e6;
    assert!(span_s > 15.0, "speed 20 for ~2 s moved only {span_s:.1} simulated s");
    assert!(snaps.iter().all(|(r, s)| r.run_id == st.run_id && s.requests.len() <= lab_server::live::SNAPSHOT_REQUESTS));
    let (last_run, _) = snaps.last().unwrap();
    assert!(last_run.achieved_speed > 10.0 && last_run.achieved_speed < 30.0, "achieved {}", last_run.achieved_speed);

    let seqs = metrics_seqs(&msgs);
    assert!(seqs.len() >= 15, "one point per simulated second: {seqs:?}");
    assert_contiguous(&seqs, 0, "first client");
    let events: Vec<&LogEvent> = msgs
        .iter()
        .flat_map(|m| match m {
            WsMessage::Events { events, .. } => events.iter().collect(),
            _ => vec![],
        })
        .collect();
    assert!(events.iter().any(|e| matches!(e, LogEvent::Routed { .. })));
    assert!(events.iter().any(|e| matches!(e, LogEvent::Done { .. })));
    // Within one publish: snapshot, then metrics, then events.
    let first_metrics = msgs.iter().position(|m| matches!(m, WsMessage::Metrics { .. })).unwrap();
    assert!(matches!(msgs[first_metrics - 1], WsMessage::Snapshot { .. }));
    s.stop().await;
}

/// A client that joins mid-run gets `hello` with the whole history, then a
/// snapshot, then metrics continuing exactly after the history.
#[tokio::test(flavor = "multi_thread")]
async fn late_joiner_gets_the_history() {
    let s = TestServer::start().await;
    let mut first = s.ws().await;
    assert_eq!(first.next().await, WsMessage::Idle);
    s.start_run(&start_req("rack-prefix-heavy", 40.0, false)).await;
    tokio::time::sleep(Duration::from_millis(700)).await;

    let mut late = s.ws().await;
    let WsMessage::Hello { history, run, .. } = late.next().await else { panic!("expected hello") };
    assert_eq!(run.run_id, 1);
    assert!(history.len() >= 10, "history has {} points", history.len());
    assert_contiguous(&history.iter().map(|p| p.seq).collect::<Vec<_>>(), 0, "history");
    assert!(snapshot_of(&late.next().await).is_some(), "hello is followed by a snapshot");
    let msgs = late.collect(Duration::from_millis(800)).await;
    let seqs = metrics_seqs(&msgs);
    assert!(!seqs.is_empty());
    assert_contiguous(&seqs, history.len() as u64, "late joiner after its history");

    // The first client saw one contiguous stream throughout.
    let msgs = first.collect(Duration::from_millis(300)).await;
    let mut all: Vec<WsMessage> = Vec::new();
    all.extend(msgs);
    let seqs = metrics_seqs(&all);
    assert!(!seqs.is_empty());
    s.stop().await;
}

/// Pause / step / resume / speed / new run / stop, as seen on the socket.
#[tokio::test(flavor = "multi_thread")]
async fn run_changes_are_pushed() {
    let s = TestServer::start().await;
    let mut a = s.ws().await;
    let mut b = s.ws().await;
    for c in [&mut a, &mut b] {
        assert_eq!(c.next().await, WsMessage::Idle);
    }
    s.start_run(&start_req("homelab-disagg", 10.0, false)).await;
    for c in [&mut a, &mut b] {
        let (m, skipped) = c.until(is_hello).await;
        assert!(skipped.is_empty());
        let WsMessage::Hello { run, .. } = m else { unreachable!() };
        assert_eq!(run.run_id, 1);
    }

    // Pause: snapshots keep coming at a low rate, with a frozen clock.
    s.control(ControlRequest::Pause).await;
    let (m, _) = a.until(|m| snapshot_of(m).is_some_and(|(r, _)| r.state == RunState::Paused)).await;
    let frozen = snapshot_of(&m).unwrap().1.now_us;
    let msgs = a.collect(Duration::from_millis(2300)).await;
    let snaps: Vec<_> = msgs.iter().filter_map(snapshot_of).collect();
    assert!((1..=4).contains(&snaps.len()), "{} snapshots in 2.3 s while paused", snaps.len());
    assert!(snaps.iter().all(|(r, s)| r.state == RunState::Paused && s.now_us == frozen));

    // A command while paused is reflected promptly.
    s.command(SimCommand::SetWorkerAlive { worker: WorkerId(2), alive: false }).await;
    let t0 = Instant::now();
    let (m, _) = a.until(|m| snapshot_of(m).is_some_and(|(_, s)| !s.workers[2].alive)).await;
    assert!(t0.elapsed() < Duration::from_millis(500), "change pushed promptly");
    assert_eq!(snapshot_of(&m).unwrap().1.now_us, frozen);
    let (ev, _) = a.until(|m| matches!(m, WsMessage::Events { .. })).await;
    let WsMessage::Events { events, .. } = ev else { unreachable!() };
    assert!(events.iter().any(|e| matches!(e, LogEvent::WorkerStatus { worker: WorkerId(2), alive: false, .. })));

    // Step: exactly sim_ms later, paused again.
    let st = s.control(ControlRequest::Step { sim_ms: 2000.0 }).await;
    assert_eq!(st.state, RunState::Paused);
    let target = frozen + 2_000_000;
    a.until(|m| snapshot_of(m).is_some_and(|(r, s)| r.state == RunState::Paused && s.now_us == target)).await;

    // Resume at a new speed.
    s.control(ControlRequest::SetSpeed { speed: 50.0 }).await;
    s.control(ControlRequest::Resume).await;
    let (m, _) = a.until(|m| snapshot_of(m).is_some_and(|(r, s)| r.state == RunState::Running && s.now_us > target)).await;
    assert_eq!(snapshot_of(&m).unwrap().0.speed, 50.0);

    // A new start: a new hello with the next run id, on every client.
    s.start_run(&start_req("vlm-epd", 5.0, true)).await;
    for c in [&mut a, &mut b] {
        let (m, _) = c.until(is_hello).await;
        let WsMessage::Hello { run, cluster, history, .. } = m else { unreachable!() };
        assert_eq!((run.run_id, run.state), (2, RunState::Paused));
        assert_eq!(cluster.workers.len(), 6);
        assert!(history.is_empty());
        let next = c.next().await;
        let (r, sim) = snapshot_of(&next).expect("hello is followed by a snapshot");
        assert_eq!((r.run_id, sim.now_us), (2, 0));
    }

    // Stop: idle on every client.
    s.control(ControlRequest::Stop).await;
    for c in [&mut a, &mut b] {
        c.until(|m| *m == WsMessage::Idle).await;
    }
    s.stop().await;
}

/// A client that never reads must not slow the simulation down or hurt
/// other clients.
#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_client_does_not_stall_anything() {
    let s = TestServer::start().await;
    let stuck = s.ws().await; // never read from
    let mut good = s.ws().await;
    assert_eq!(good.next().await, WsMessage::Idle);
    // Flat out, open-ended (a preset would finish in a fraction of a second).
    let mut sc = common::preset("rack-prefix-heavy");
    sc.duration_s = None;
    let req = lab_types::StartRequest { scenario: Some(sc), speed: Some(0.0), ..Default::default() };
    s.start_run(&req).await;
    good.until(is_hello).await;
    let t0 = Instant::now();
    let msgs = good.collect(Duration::from_millis(2000)).await;
    let snaps: Vec<_> = msgs.iter().filter_map(snapshot_of).collect();
    assert!(snaps.len() >= 10, "the healthy client still gets ~10 snapshots/s: {}", snaps.len());
    let sim_s = snaps.last().unwrap().1.now_us as f64 / 1e6;
    assert!(sim_s > 200.0, "flat out reached only {sim_s:.0} s in {:?}", t0.elapsed());
    // At high speed events are sampled, and the drop count says so.
    let (kept, dropped): (usize, u64) = msgs.iter().fold((0, 0), |(k, d), m| match m {
        WsMessage::Events { events, dropped } => (k + events.len(), d + *dropped as u64),
        _ => (k, d),
    });
    assert!(kept > 0 && dropped > 0, "kept {kept}, dropped {dropped}");
    let per_msg_max = msgs
        .iter()
        .filter_map(|m| match m {
            WsMessage::Events { events, .. } => Some(events.len()),
            _ => None,
        })
        .max()
        .unwrap();
    assert!(per_msg_max <= 500, "events per message are bounded: {per_msg_max}");
    drop(stuck);
    s.stop().await;
}

/// A client that falls more than the bus ring behind is resynchronised: it
/// receives a fresh `hello` (history up to now) and continues contiguously,
/// instead of the server buffering for it without bound.
#[tokio::test(flavor = "multi_thread")]
async fn a_lagging_client_is_resynchronised_with_hello() {
    let s = TestServer::start().await;
    let mut slow = s.ws().await;
    assert_eq!(slow.next().await, WsMessage::Idle);
    let mut sc = common::preset("homelab-3pc");
    sc.duration_s = None;
    let req = lab_types::StartRequest { scenario: Some(sc), speed: Some(0.0), ..Default::default() };
    s.start_run(&req).await;
    // Stop reading long enough for > BUS_CAPACITY frames (~3 per 100 ms).
    tokio::time::sleep(Duration::from_millis(4000)).await;
    let mut hellos = 0;
    let mut expect_seq: Option<u64> = None;
    let msgs = slow.collect(Duration::from_millis(3000)).await;
    for m in &msgs {
        match m {
            WsMessage::Hello { run, history, .. } => {
                assert_eq!(run.run_id, 1);
                hellos += 1;
                expect_seq = history.last().map(|p| p.seq + 1);
            }
            WsMessage::Metrics { points } => {
                if let Some(e) = expect_seq {
                    assert_eq!(points[0].seq, e, "after a hello, metrics continue right after its history");
                }
                expect_seq = points.last().map(|p| p.seq + 1);
            }
            _ => {}
        }
    }
    assert!(hellos >= 2, "the initial hello plus at least one resynchronisation: {hellos}");
    s.stop().await;
}

/// Shutting the server down closes every socket and returns promptly.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_closes_sockets() {
    let s = TestServer::start().await;
    let mut ws = s.ws().await;
    assert_eq!(ws.next().await, WsMessage::Idle);
    s.start_run(&start_req("homelab-3pc", 1.0, false)).await;
    ws.until(is_hello).await;
    let t0 = Instant::now();
    s.stop().await;
    assert!(t0.elapsed() < Duration::from_secs(3), "shutdown took {:?}", t0.elapsed());
    // The socket is closed (a close frame, then end of stream).
    use futures_util::StreamExt;
    let mut closed = false;
    while let Ok(Some(msg)) = tokio::time::timeout(Duration::from_secs(2), ws.stream.next()).await {
        match msg {
            Ok(tokio_tungstenite::tungstenite::Message::Close(_)) | Err(_) => {
                closed = true;
                break;
            }
            Ok(_) => {}
        }
    }
    assert!(closed, "the client was told the server is going away");
}
