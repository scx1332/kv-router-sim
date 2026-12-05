//! The live simulation (ARCHITECTURE §6): at most one [`Simulation`], owned
//! by one dedicated OS thread.
//!
//! Why a thread and not a tokio task: the engine is CPU-bound and runs in
//! slices of up to [`SLICE_BUDGET`]; doing that on the async runtime would
//! stall every HTTP handler sharing its worker thread. So the engine lives
//! on its own thread and the async side only ever *sends it a message*:
//!
//! ```text
//!  HTTP handlers ──Request + oneshot reply──► sim thread ──Frame──► broadcast bus ──► WebSocket tasks
//!  (never block)        (std mpsc)            (owns Simulation)     (bounded ring)    (one per client)
//! ```
//!
//! The thread's loop: (1) wait for commands -- at most until the next thing
//! is due (a pacing tick, a publish), not at all when running flat out;
//! (2) apply every queued command; (3) advance the engine for at most
//! [`SLICE_BUDGET`] of wall time, in chunks sized to take a few ms each;
//! (4) publish to WebSocket clients if due.
//!
//! **Pacing.** `speed` = simulated seconds per wall-clock second. The target
//! simulated time is `anchor_sim + speed * (wall now - anchor_wall)`; the
//! anchor is reset on start/resume/speed change. If the engine cannot keep
//! up, the debt is forgiven beyond [`MAX_LAG`] of wall time (rather than
//! sprinting later to "catch up"), and `achieved_speed` shows the truth.
//! `speed = 0` means flat out, still yielding every slice so commands and
//! snapshots stay responsive.
//!
//! **Publishing.** Every frame is serialised once, here, and shared by all
//! clients through a `tokio::sync::broadcast` ring of [`BUS_CAPACITY`]
//! frames. Sending never blocks the simulation; a client that falls more
//! than the ring behind gets `Lagged` and is resynchronised with a fresh
//! `hello` (see `ws.rs`). Memory is therefore bounded by the ring, whatever
//! the number or speed of clients.
//!
//! **Robustness.** A panic inside the engine or a router (your own router,
//! one day) is caught: the run is unloaded, clients get `idle`, the server
//! keeps serving.
//!
//! **Autostart** (`routerlab serve --autostart`, see [`Autostart`]). For an
//! always-on demo nobody presses "start": the thread starts the configured
//! scenario by itself when it comes up, and again whenever the server has
//! been *resting* for `linger` of wall time -- resting meaning the run has
//! finished (the summary stays on screen meanwhile) or no run is loaded
//! (someone pressed stop, or a crash unloaded it). A running or paused run is
//! never interrupted. The run is restarted rather than made endless because
//! a bounded run is bounded in memory by construction: the engine keeps its
//! whole metrics history, so a run that never ends grows forever. The check
//! lives here, in the loop that owns the run, so it cannot race with user
//! commands; the loop's wait is shortened so the start happens on time.

use crate::events::EventBatcher;
use axum::extract::ws::Utf8Bytes;
use axum::http::StatusCode;
use lab_sim::{Simulation, MAX_ARRIVAL_SCALE};
use lab_types::*;
use serde::Serialize;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot};
use tracing::{error, info, warn};

/// One serialised `WsMessage`, shared by every client (cloning is a
/// reference-count bump).
pub type Frame = Utf8Bytes;

/// Cap on `Snapshot::requests` (oldest in-flight first).
pub const SNAPSHOT_REQUESTS: usize = 300;
/// Snapshot period while running (about 10 per second).
pub const RUNNING_PUBLISH: Duration = Duration::from_millis(100);
/// Snapshot period while paused or finished (plus one right after any change).
pub const PAUSED_PUBLISH: Duration = Duration::from_secs(1);
/// Pacing granularity at finite speed.
const TICK: Duration = Duration::from_millis(10);
/// Longest stretch of engine work between two looks at the command queue.
pub const SLICE_BUDGET: Duration = Duration::from_millis(20);
/// Pacing debt beyond this much wall time is forgiven.
const MAX_LAG: Duration = Duration::from_millis(250);
/// Frames buffered per client before it is considered lagging (~2 s at
/// 10 publishes/s of snapshot + metrics + events). This ring is what bounds
/// memory: frames are tens of KB at normal speeds, but flat out on a big
/// cluster a metrics frame carries hundreds of points (~1 MB), so the worst
/// case is ~64 MB however many clients lag.
pub const BUS_CAPACITY: usize = 64;
/// Upper bound for `speed` (simulated seconds per wall second).
pub const MAX_SPEED: f64 = 100_000.0;
/// Upper bound for one `step` (an hour of simulated time).
pub const MAX_STEP_MS: f64 = 3_600_000.0;
/// Most metrics points sent in a `hello` (the most recent ones). At the
/// default 1 s sample interval that is ~2.8 simulated hours -- every preset
/// fits entirely; only very long runs start their history at `seq > 0`.
pub const MAX_HELLO_HISTORY: usize = 10_000;
/// Upper bound for `GET /api/sim/records?limit=`.
pub const MAX_RECORDS: usize = 2_000;
/// Speed of a new server until someone sets one.
pub const DEFAULT_SPEED: f64 = 1.0;
/// The engine's event-log capacity between drains (lab-sim `LOG_CAPACITY`).
const ENGINE_LOG_CAPACITY: usize = 20_000;
/// After a failed automatic start, wait at least this long before trying
/// again, even with a shorter linger: a start that fails will most likely
/// fail again, and retrying in a tight loop would only burn CPU and log.
const MIN_AUTOSTART_RETRY: Duration = Duration::from_secs(1);

/// Why a request to the simulation failed: an HTTP status and a message.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub status: StatusCode,
    pub error: String,
}

impl Failure {
    pub fn new(status: StatusCode, error: impl Into<String>) -> Self {
        Self { status, error: error.into() }
    }
    pub fn bad_request(error: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, error)
    }
    pub fn not_found(error: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, error)
    }
    fn idle() -> Self {
        Self::not_found("no simulation is loaded (POST /api/sim/start first)")
    }
    fn gone() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the simulation thread dropped the request (the run crashed or the server is shutting down; see the server log)",
        )
    }
}

type Reply<T> = oneshot::Sender<Result<T, Failure>>;

/// What a WebSocket client gets when it subscribes: the frames that bring it
/// up to date (`hello` + `snapshot`, or `idle`) and the live feed after them.
pub struct Subscription {
    pub initial: Vec<Frame>,
    pub rx: broadcast::Receiver<Frame>,
}

/// Messages to the simulation thread.
enum Request {
    Start { scenario: Box<Scenario>, router: Option<RouterConfig>, speed: Option<f64>, paused: bool, reply: Reply<RunStatus> },
    Control { req: ControlRequest, reply: Reply<RunStatus> },
    Command { cmd: SimCommand, reply: Reply<()> },
    State { reply: Reply<Snapshot> },
    Summary { reply: Reply<RunSummary> },
    Records { limit: usize, reply: Reply<Vec<RequestRecord>> },
    Subscribe { reply: oneshot::Sender<Subscription> },
    Shutdown,
}

/// Handle to the simulation thread. Every method is a message plus an
/// awaited reply: nothing here blocks the async runtime.
pub struct LiveSim {
    tx: mpsc::Sender<Request>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl LiveSim {
    /// A simulation thread that waits for someone to start a run.
    pub fn spawn() -> std::io::Result<Self> {
        Self::spawn_with(None)
    }

    /// With `Some(autostart)`, the thread also keeps a run going by itself
    /// (see [`Autostart`]); the first one starts before any request is served.
    pub fn spawn_with(autostart: Option<Autostart>) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (bus, _) = broadcast::channel(BUS_CAPACITY);
        let thread = std::thread::Builder::new().name("simulation".into()).spawn(move || {
            let autostart = autostart.map(|cfg| AutoState {
                cfg,
                starts: 0,
                // Resting on "no run" since forever: the first start is due now.
                resting: Some((None, Instant::now())),
            });
            SimThread { rx, bus, run: None, speed: DEFAULT_SPEED, last_run_id: 0, autostart }.main_loop()
        })?;
        Ok(Self { tx, thread: Mutex::new(Some(thread)) })
    }

    async fn ask<T>(&self, make: impl FnOnce(Reply<T>) -> Request) -> Result<T, Failure> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(make(tx)).map_err(|_| Failure::gone())?;
        rx.await.map_err(|_| Failure::gone())?
    }

    /// Load a new run (replacing any current one). `scenario` must already
    /// carry the seed to use.
    pub async fn start(&self, scenario: Scenario, router: Option<RouterConfig>, speed: Option<f64>, paused: bool) -> Result<RunStatus, Failure> {
        self.ask(|reply| Request::Start { scenario: Box::new(scenario), router, speed, paused, reply }).await
    }

    /// `Step` replies once the step is complete (or cancelled by another
    /// control, a stop or the run finishing).
    pub async fn control(&self, req: ControlRequest) -> Result<RunStatus, Failure> {
        self.ask(|reply| Request::Control { req, reply }).await
    }

    pub async fn command(&self, cmd: SimCommand) -> Result<(), Failure> {
        self.ask(|reply| Request::Command { cmd, reply }).await
    }

    pub async fn state(&self) -> Result<Snapshot, Failure> {
        self.ask(|reply| Request::State { reply }).await
    }

    pub async fn summary(&self) -> Result<RunSummary, Failure> {
        self.ask(|reply| Request::Summary { reply }).await
    }

    pub async fn records(&self, limit: usize) -> Result<Vec<RequestRecord>, Failure> {
        self.ask(|reply| Request::Records { limit, reply }).await
    }

    /// None once the simulation thread is gone (shutdown).
    pub async fn subscribe(&self) -> Option<Subscription> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Request::Subscribe { reply: tx }).ok()?;
        rx.await.ok()
    }

    /// Stop the thread and wait for it (call from a blocking context).
    pub fn shutdown(&self) {
        let _ = self.tx.send(Request::Shutdown);
        let handle = self.thread.lock().ok().and_then(|mut h| h.take());
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

// ------------------------------------------------------------------ pacing

/// Maps wall-clock time to target simulated time at a given speed.
struct Pacer {
    wall: Instant,
    sim: SimTime,
}

impl Pacer {
    fn new(sim_now: SimTime) -> Self {
        Self { wall: Instant::now(), sim: sim_now }
    }

    fn target(&self, speed: f64) -> SimTime {
        let dt_us = self.wall.elapsed().as_secs_f64() * speed * 1e6;
        self.sim.saturating_add(dt_us as SimTime)
    }

    /// If the engine is further behind than `MAX_LAG` worth of simulated
    /// time, move the anchor so the debt is at most that.
    fn forgive(&mut self, sim_now: SimTime, speed: f64) {
        let max_lag_us = (MAX_LAG.as_secs_f64() * speed * 1e6) as SimTime;
        if self.target(speed) > sim_now.saturating_add(max_lag_us) {
            *self = Pacer::new(sim_now);
        }
    }
}

/// Measured simulated seconds per wall second while running.
struct SpeedMeter {
    wall: Instant,
    sim: SimTime,
    value: f64,
}

impl SpeedMeter {
    fn new(sim_now: SimTime) -> Self {
        Self { wall: Instant::now(), sim: sim_now, value: 0.0 }
    }

    fn sample(&mut self, sim_now: SimTime, running: bool) {
        let dt = self.wall.elapsed().as_secs_f64();
        if running && dt < 0.05 {
            return; // too short to measure meaningfully
        }
        let inst = sim_now.saturating_sub(self.sim) as f64 / 1e6 / dt.max(1e-9);
        self.value = if !running {
            0.0
        } else if self.value == 0.0 {
            inst
        } else {
            0.5 * self.value + 0.5 * inst
        };
        self.wall = Instant::now();
        self.sim = sim_now;
    }
}

// ---------------------------------------------------------------- the run

/// The loaded simulation and everything the thread tracks about it.
struct Run {
    sim: Simulation,
    id: u64,
    state: RunState,
    /// Pending `Step`: target time and the HTTP request waiting for it.
    step: Option<(SimTime, Reply<RunStatus>)>,
    pacer: Pacer,
    meter: SpeedMeter,
    batcher: EventBatcher,
    /// Metrics points already published.
    metrics_sent: usize,
    last_publish: Instant,
    /// Something changed: publish at the next opportunity.
    dirty: bool,
    /// The last slice ended short of the pacing target (engine too slow).
    behind: bool,
    /// Simulated microseconds per `run_until` call, adapted to take ~2 ms.
    chunk_us: SimTime,
    log_on: bool,
}

impl Run {
    fn status(&self, speed: f64) -> RunStatus {
        RunStatus {
            state: self.state,
            speed,
            achieved_speed: if self.state == RunState::Running { self.meter.value } else { 0.0 },
            run_id: self.id,
        }
    }

    fn restart_clocks(&mut self) {
        self.pacer = Pacer::new(self.sim.now());
        self.meter = SpeedMeter::new(self.sim.now());
    }

    /// Answer a pending step with the current status (it was cut short).
    fn cancel_step(&mut self, speed: f64) {
        if let Some((_, reply)) = self.step.take() {
            let _ = reply.send(Ok(self.status(speed)));
        }
    }

    fn collect_events(&mut self) {
        if !self.log_on {
            return;
        }
        let events = self.sim.drain_events();
        if events.len() >= ENGINE_LOG_CAPACITY {
            // The engine's own buffer may have overflowed: we cannot know by
            // how much. Slices are sized so that this should never happen.
            warn!("engine event log was full at drain; older events may have been lost");
        }
        for e in events {
            self.batcher.push(e);
        }
    }
}

/// `hello` serialised from borrowed data (the history can be long; no need
/// to clone it). Produces exactly the JSON of `WsMessage::Hello`.
#[derive(Serialize)]
#[serde(tag = "type", rename = "hello")]
struct HelloRef<'a> {
    run: &'a RunStatus,
    scenario: &'a Scenario,
    cluster: &'a ClusterInfo,
    history: &'a [MetricsPoint],
}

fn frame<T: Serialize>(msg: &T) -> Frame {
    // Serialising our own plain data types cannot fail.
    Frame::from(serde_json::to_string(msg).unwrap_or_else(|e| {
        error!("cannot serialise a WebSocket message: {e}");
        String::from(r#"{"type":"idle"}"#)
    }))
}

/// The rule `POST /api/sim/start` and `set_speed` apply to `speed`.
pub fn validate_speed(speed: f64) -> Result<(), Failure> {
    if speed.is_finite() && (0.0..=MAX_SPEED).contains(&speed) {
        Ok(())
    } else {
        Err(Failure::bad_request(format!(
            "speed must be between 0 (as fast as possible) and {MAX_SPEED} simulated seconds per second (got {speed})"
        )))
    }
}

// ------------------------------------------------------------- autostart

/// What `routerlab serve --autostart` keeps running (see the module docs).
///
/// The n-th automatic start (n = 0, 1, 2, ...) runs `scenario` with seed
/// `scenario.seed + n`: each hour of an always-on demo is different traffic,
/// yet any one of them can be replayed exactly from the scenario its `hello`
/// carries (which includes the seed).
#[derive(Debug, Clone)]
pub struct Autostart {
    /// What to start, `[router]` included. Has a `duration_s` (checked by
    /// [`Autostart::new`]): a run that never finishes would never restart.
    pub scenario: Scenario,
    /// Simulated seconds per wall second, sent with every automatic start, so
    /// a speed someone left at "max" does not carry over.
    pub speed: f64,
    /// Wall time a finished run stays on screen -- or the server stays idle --
    /// before the scenario is started again.
    pub linger: Duration,
}

impl Autostart {
    /// Check now everything an automatic start will need (speed, router,
    /// scenario), so a bad configuration stops the server at startup instead
    /// of failing in the log once an hour. `router` replaces the scenario's
    /// own `[router]`.
    pub fn new(mut scenario: Scenario, router: Option<RouterConfig>, speed: f64, linger: Duration) -> Result<Self, String> {
        validate_speed(speed).map_err(|f| f.error)?;
        if let Some(r) = router {
            scenario.router = r;
        }
        match scenario.duration_s {
            Some(d) if d.is_finite() && d > 0.0 => {}
            _ => {
                return Err(format!(
                    "scenario `{}` has no positive duration_s: an automatic run would never finish (so never restart) \
                     and its metrics history would grow without bound; give it a duration_s",
                    scenario.name
                ))
            }
        }
        let router = lab_router::build_router(&scenario.router)?;
        Simulation::new(scenario.clone(), router).map_err(|e| e.to_string())?;
        Ok(Self { scenario, speed, linger })
    }
}

/// The simulation thread's bookkeeping for [`Autostart`].
struct AutoState {
    cfg: Autostart,
    /// Successful automatic starts so far: the next one uses `seed + starts`.
    starts: u64,
    /// `(what we rest on, when the next automatic start is due)` while
    /// resting; `None` while a run is running or paused. "What we rest on" is
    /// the finished run's id, or `None` when no run is loaded: when it
    /// changes (a finished run is stopped, a user's run finishes...) the
    /// linger starts over.
    resting: Option<(Option<u64>, Instant)>,
}

// ---------------------------------------------------------- the thread

struct SimThread {
    rx: mpsc::Receiver<Request>,
    bus: broadcast::Sender<Frame>,
    run: Option<Run>,
    /// Persists across runs, like a media player's speed.
    speed: f64,
    last_run_id: u64,
    /// `serve --autostart`: keep a run going without anyone at the controls.
    autostart: Option<AutoState>,
}

impl SimThread {
    fn main_loop(mut self) {
        info!("simulation thread started");
        // Before the first request is read: a server with autostart is never
        // seen idle at startup.
        self.guarded(|t| t.autostart_if_due());
        'outer: loop {
            let wait = self.wait_time();
            let first = if wait.is_zero() {
                self.rx.try_recv().map_err(|e| matches!(e, mpsc::TryRecvError::Disconnected))
            } else {
                self.rx.recv_timeout(wait).map_err(|e| matches!(e, mpsc::RecvTimeoutError::Disconnected))
            };
            let mut next = match first {
                Ok(r) => Some(r),
                Err(true) => break,
                Err(false) => None,
            };
            while let Some(req) = next.take() {
                if matches!(req, Request::Shutdown) {
                    break 'outer;
                }
                self.guarded(|t| t.handle(req));
                next = match self.rx.try_recv() {
                    Ok(r) => Some(r),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => break 'outer,
                };
            }
            self.guarded(|t| t.advance());
            // After the commands (a stop) and the engine (a run finishing),
            // so the linger starts counting the moment the server rests.
            self.guarded(|t| t.autostart_if_due());
            self.guarded(|t| t.publish_if_due());
        }
        if let Some(mut run) = self.run.take() {
            run.cancel_step(self.speed);
        }
        info!("simulation thread stopped");
    }

    /// Run `f`; if the engine or a router panics, unload the run instead of
    /// taking the server down.
    fn guarded(&mut self, f: impl FnOnce(&mut Self)) {
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| f(self))) {
            let msg = crate::headless::panic_message(&*panic);
            error!("simulation panicked, unloading the run: {msg}");
            if let Some(run) = self.run.take() {
                // Dropping a half-updated Simulation must not panic again.
                let _ = catch_unwind(AssertUnwindSafe(move || drop(run)));
            }
            let _ = self.bus.send(frame(&WsMessage::Idle));
        }
    }

    /// How long the loop may sleep waiting for commands: until the run next
    /// needs attention, or an automatic start is due, whichever is first.
    fn wait_time(&self) -> Duration {
        let wait = self.run_wait_time();
        match self.autostart.as_ref().and_then(|a| a.resting) {
            Some((_, due)) => wait.min(due.saturating_duration_since(Instant::now())),
            None => wait,
        }
    }

    fn run_wait_time(&self) -> Duration {
        let Some(run) = &self.run else { return Duration::from_secs(1) };
        if run.dirty {
            return Duration::ZERO;
        }
        let running = run.state == RunState::Running;
        let period = if running { RUNNING_PUBLISH } else { PAUSED_PUBLISH };
        let until_publish = (run.last_publish + period).saturating_duration_since(Instant::now());
        if !running {
            return until_publish;
        }
        if run.step.is_some() || self.speed == 0.0 || run.behind {
            return Duration::ZERO;
        }
        until_publish.min(TICK)
    }

    fn handle(&mut self, req: Request) {
        match req {
            Request::Start { scenario, router, speed, paused, reply } => {
                let _ = reply.send(self.start(*scenario, router, speed, paused));
            }
            Request::Control { req: ControlRequest::Step { sim_ms }, reply } => self.step(sim_ms, reply),
            Request::Control { req, reply } => {
                let _ = reply.send(self.control(req));
            }
            Request::Command { cmd, reply } => {
                let _ = reply.send(self.command(cmd));
            }
            Request::State { reply } => {
                let _ = reply.send(self.run.as_ref().map(|r| r.sim.snapshot(SNAPSHOT_REQUESTS)).ok_or_else(Failure::idle));
            }
            Request::Summary { reply } => {
                let _ = reply.send(self.run.as_ref().map(|r| r.sim.summary()).ok_or_else(Failure::idle));
            }
            Request::Records { limit, reply } => {
                let recs = self.run.as_ref().map(|r| r.sim.recent_records().take(limit).cloned().collect());
                let _ = reply.send(recs.ok_or_else(Failure::idle));
            }
            Request::Subscribe { reply } => {
                let sub = self.subscribe();
                let _ = reply.send(sub);
            }
            Request::Shutdown => {} // handled by the loop
        }
    }

    // ------------------------------------------------------------ control

    fn start(&mut self, mut scenario: Scenario, router: Option<RouterConfig>, speed: Option<f64>, paused: bool) -> Result<RunStatus, Failure> {
        if let Some(s) = speed {
            validate_speed(s)?;
        }
        // The scenario sent in `hello` names the router actually started, so
        // scenario + seed reproduce the run.
        if let Some(r) = router {
            scenario.router = r;
        }
        let router = lab_router::build_router(&scenario.router).map_err(Failure::bad_request)?;
        let name = scenario.name.clone();
        // Built before touching the current run: a bad scenario leaves it alone.
        let sim = Simulation::new(scenario, router).map_err(|e| Failure::bad_request(e.to_string()))?;
        if let Some(s) = speed {
            self.speed = s;
        }
        if let Some(mut old) = self.run.take() {
            old.cancel_step(self.speed);
        }
        self.last_run_id += 1;
        let now = sim.now();
        let mut run = Run {
            sim,
            id: self.last_run_id,
            state: if paused { RunState::Paused } else { RunState::Running },
            step: None,
            pacer: Pacer::new(now),
            meter: SpeedMeter::new(now),
            batcher: EventBatcher::default(),
            metrics_sent: 0,
            last_publish: Instant::now(),
            dirty: false,
            behind: false,
            chunk_us: 10_000,
            log_on: true,
        };
        run.log_on = self.bus.receiver_count() > 0;
        run.sim.set_event_log(run.log_on);
        info!(
            "run {} started: `{}`, router {}, seed {}, speed {}{}",
            run.id,
            name,
            run.sim.scenario().router.kind,
            run.sim.scenario().seed,
            self.speed,
            if paused { ", paused" } else { "" }
        );
        let status = run.status(self.speed);
        let hello = Self::hello_frame(&run, self.speed);
        let snap = Self::snapshot_frame(&run, self.speed);
        self.run = Some(run);
        let _ = self.bus.send(hello);
        let _ = self.bus.send(snap);
        Ok(status)
    }

    fn step(&mut self, sim_ms: f64, reply: Reply<RunStatus>) {
        let speed = self.speed;
        let Some(run) = self.run.as_mut() else {
            let _ = reply.send(Err(Failure::idle()));
            return;
        };
        if !(sim_ms.is_finite() && sim_ms > 0.0 && sim_ms <= MAX_STEP_MS) {
            let _ = reply.send(Err(Failure::bad_request(format!("sim_ms must be > 0 and <= {MAX_STEP_MS} (got {sim_ms})"))));
            return;
        }
        if run.state == RunState::Finished {
            let _ = reply.send(Err(Failure::new(StatusCode::CONFLICT, "the run has finished; start a new one")));
            return;
        }
        run.cancel_step(speed); // a newer step supersedes an older one
        let target = run.sim.now().saturating_add((sim_ms * 1000.0).round() as SimTime);
        run.step = Some((target, reply));
        if run.state != RunState::Running {
            run.state = RunState::Running;
            run.restart_clocks();
        }
        run.dirty = true;
    }

    fn control(&mut self, req: ControlRequest) -> Result<RunStatus, Failure> {
        let speed = self.speed;
        if let ControlRequest::SetSpeed { speed: s } = req {
            validate_speed(s)?;
            let run = self.run.as_mut().ok_or_else(Failure::idle)?;
            self.speed = s;
            run.restart_clocks();
            run.dirty = true;
            return Ok(run.status(s));
        }
        if let ControlRequest::Stop = req {
            let Some(mut run) = self.run.take() else {
                return Ok(RunStatus { state: RunState::Paused, speed, achieved_speed: 0.0, run_id: self.last_run_id });
            };
            run.cancel_step(speed);
            info!("run {} stopped at {:.1} simulated s", run.id, run.sim.now() as f64 / 1e6);
            let _ = self.bus.send(frame(&WsMessage::Idle));
            let state = if run.state == RunState::Finished { RunState::Finished } else { RunState::Paused };
            return Ok(RunStatus { state, speed, achieved_speed: 0.0, run_id: run.id });
        }
        let run = self.run.as_mut().ok_or_else(Failure::idle)?;
        match req {
            ControlRequest::Pause => {
                if run.state == RunState::Running {
                    run.state = RunState::Paused;
                    run.meter.sample(run.sim.now(), false);
                    run.cancel_step(speed);
                    run.dirty = true;
                }
            }
            ControlRequest::Resume => {
                // A pending step turns into a normal run.
                run.cancel_step(speed);
                if run.state == RunState::Paused {
                    run.state = RunState::Running;
                    run.restart_clocks();
                    run.dirty = true;
                }
            }
            ControlRequest::Step { .. } | ControlRequest::SetSpeed { .. } | ControlRequest::Stop => {} // handled above
        }
        Ok(run.status(speed))
    }

    fn command(&mut self, cmd: SimCommand) -> Result<(), Failure> {
        let run = self.run.as_mut().ok_or_else(Failure::idle)?;
        let sim = &mut run.sim;
        match cmd {
            SimCommand::SetArrivalScale { scale } => {
                if !(scale.is_finite() && (0.0..=MAX_ARRIVAL_SCALE).contains(&scale)) {
                    return Err(Failure::bad_request(format!("scale must be between 0 and {MAX_ARRIVAL_SCALE} (got {scale})")));
                }
                sim.set_arrival_scale(scale);
            }
            SimCommand::SetRouter { config } => {
                let router = lab_router::build_router(&config).map_err(Failure::bad_request)?;
                sim.set_router(router);
                info!("run {}: router switched to {}", run.id, config.kind);
            }
            SimCommand::SetRouterParam { name, value } => {
                sim.set_router_param(&name, value).map_err(Failure::bad_request)?;
            }
            SimCommand::SetWorkerAlive { worker, alive } => {
                let n = sim.cluster().workers.len();
                sim.set_worker_alive(worker, alive).map_err(|e| {
                    Failure::bad_request(format!("{e} (the cluster has {n} workers, ids 0..{})", n.saturating_sub(1)))
                })?;
                info!("run {}: worker {worker} {}", run.id, if alive { "revived" } else { "killed" });
            }
            SimCommand::SetLink { link, bandwidth_gbps, latency_us } => {
                if bandwidth_gbps.is_none() && latency_us.is_none() {
                    return Err(Failure::bad_request("set_link needs `bandwidth_gbps` and/or `latency_us`"));
                }
                let n = sim.cluster().links.len();
                sim.set_link(link, bandwidth_gbps, latency_us).map_err(|e| match e {
                    lab_sim::SimError::UnknownLink(_) => {
                        Failure::bad_request(format!("{e} (the cluster has {n} links, ids 0..{})", n.saturating_sub(1)))
                    }
                    other => Failure::bad_request(other.to_string()),
                })?;
            }
        }
        run.dirty = true;
        Ok(())
    }

    /// `serve --autostart`: start the configured scenario once the server has
    /// rested (run finished, or no run loaded) for the linger. Called on every
    /// pass of the loop; cheap when nothing is due.
    fn autostart_if_due(&mut self) {
        let Some(auto) = self.autostart.as_mut() else { return };
        // What we rest on: Some(None) = no run, Some(Some(id)) = run `id` has
        // finished; None = a run is running or paused, which is left alone.
        let resting_on = match &self.run {
            None => Some(None),
            Some(r) if r.state == RunState::Finished => Some(Some(r.id)),
            Some(_) => None,
        };
        let Some(on) = resting_on else {
            auto.resting = None;
            return;
        };
        let now = Instant::now();
        let due = match auto.resting {
            Some((was, due)) if was == on => due,
            // Just started resting (or on something else): the linger starts now.
            _ => {
                let due = now + auto.cfg.linger;
                auto.resting = Some((on, due));
                due
            }
        };
        if now < due {
            return;
        }
        // Whatever happens below, the next attempt is a linger away: if this
        // one fails (or panics) we retry later instead of on every pass.
        auto.resting = Some((on, now + auto.cfg.linger.max(MIN_AUTOSTART_RETRY)));
        let n = auto.starts;
        let mut scenario = auto.cfg.scenario.clone();
        scenario.seed = scenario.seed.wrapping_add(n);
        let (seed, speed, linger) = (scenario.seed, auto.cfg.speed, auto.cfg.linger);
        let why = match on {
            None if n == 0 && self.last_run_id == 0 => "the server started".to_string(),
            None => format!("no run loaded for {:.1} s", linger.as_secs_f64()),
            Some(id) => format!("run {id} finished {:.1} s ago", linger.as_secs_f64()),
        };
        match self.start(scenario, None, Some(speed), false) {
            Ok(status) => {
                if let Some(auto) = self.autostart.as_mut() {
                    auto.starts += 1;
                }
                info!("autostart #{}: run {} (seed {seed}, speed {speed}) because {why}", n + 1, status.run_id);
            }
            Err(e) => error!("autostart failed ({why}): {}; retrying in {:.1} s", e.error, linger.max(MIN_AUTOSTART_RETRY).as_secs_f64()),
        }
    }

    // ------------------------------------------------------------ running

    fn advance(&mut self) {
        let speed = self.speed;
        let receivers = self.bus.receiver_count() > 0;
        let Some(run) = self.run.as_mut() else { return };
        // The event log costs time (cloning explanations and records); keep
        // it on only while someone is watching.
        if run.log_on != receivers {
            run.log_on = receivers;
            run.sim.set_event_log(receivers);
            if !receivers {
                run.batcher.clear();
            }
        }
        if run.state != RunState::Running {
            return;
        }
        let started = Instant::now();
        let flat_out = run.step.is_some() || speed == 0.0;
        let target = match &run.step {
            Some((t, _)) => *t,
            None if speed == 0.0 => SimTime::MAX,
            None => run.pacer.target(speed),
        };
        while run.sim.now() < target && started.elapsed() < SLICE_BUDGET {
            let end = target.min(run.sim.now().saturating_add(run.chunk_us));
            let t0 = Instant::now();
            run.sim.run_until(end);
            // Keep each engine call around 1-4 ms so commands never wait long.
            let took = t0.elapsed();
            if took < Duration::from_millis(1) {
                run.chunk_us = (run.chunk_us * 2).min(60 * US_PER_S);
            } else if took > Duration::from_millis(4) {
                run.chunk_us = (run.chunk_us / 2).max(1_000);
            }
            run.collect_events();
            if run.sim.is_finished() {
                run.state = RunState::Finished;
                run.meter.sample(run.sim.now(), false);
                run.cancel_step(speed);
                run.dirty = true;
                info!("run {} finished at {:.1} simulated s", run.id, run.sim.now() as f64 / 1e6);
                return;
            }
        }
        if let Some((t, _)) = &run.step {
            if run.sim.now() >= *t {
                run.state = RunState::Paused;
                run.meter.sample(run.sim.now(), false);
                run.cancel_step(speed); // = "done", with the paused status
                run.dirty = true;
            }
            return;
        }
        if !flat_out {
            run.behind = run.sim.now() < target;
            run.pacer.forgive(run.sim.now(), speed);
        }
    }

    // --------------------------------------------------------- publishing

    fn hello_frame(run: &Run, speed: f64) -> Frame {
        let points = run.sim.metrics();
        frame(&HelloRef {
            run: &run.status(speed),
            scenario: run.sim.scenario(),
            cluster: run.sim.cluster(),
            history: &points[points.len().saturating_sub(MAX_HELLO_HISTORY)..],
        })
    }

    fn snapshot_frame(run: &Run, speed: f64) -> Frame {
        frame(&WsMessage::Snapshot { run: run.status(speed), sim: run.sim.snapshot(SNAPSHOT_REQUESTS) })
    }

    /// Send new metrics points and the pending events batch.
    fn flush_streams(run: &mut Run, bus: &broadcast::Sender<Frame>) {
        // Commands (kill a worker, swap the router, ...) log events too,
        // also while paused: drain here, not only while advancing.
        run.collect_events();
        let points = run.sim.metrics();
        if points.len() > run.metrics_sent {
            if bus.receiver_count() > 0 {
                let _ = bus.send(frame(&WsMessage::Metrics { points: points[run.metrics_sent..].to_vec() }));
            }
            run.metrics_sent = points.len();
        }
        if !run.batcher.is_empty() {
            let (events, dropped) = run.batcher.take();
            if bus.receiver_count() > 0 {
                let _ = bus.send(frame(&WsMessage::Events { events, dropped }));
            }
        }
    }

    fn publish_if_due(&mut self) {
        let speed = self.speed;
        let Some(run) = self.run.as_mut() else { return };
        let period = if run.state == RunState::Running { RUNNING_PUBLISH } else { PAUSED_PUBLISH };
        if !run.dirty && run.last_publish.elapsed() < period {
            return;
        }
        run.dirty = false;
        run.last_publish = Instant::now();
        let running = run.state == RunState::Running;
        run.meter.sample(run.sim.now(), running);
        // Order within one publish: snapshot, then metrics, then events.
        if self.bus.receiver_count() > 0 {
            let _ = self.bus.send(Self::snapshot_frame(run, speed));
        }
        Self::flush_streams(run, &self.bus);
    }

    /// A new client: flush what existing clients are owed, then build its
    /// `hello` and subscribe it *at the same point of the stream*, so it
    /// sees neither duplicates nor gaps (metrics `seq` stays contiguous).
    fn subscribe(&mut self) -> Subscription {
        let speed = self.speed;
        match self.run.as_mut() {
            None => Subscription { initial: vec![frame(&WsMessage::Idle)], rx: self.bus.subscribe() },
            Some(run) => {
                Self::flush_streams(run, &self.bus);
                let initial = vec![Self::hello_frame(run, speed), Self::snapshot_frame(run, speed)];
                Subscription { initial, rx: self.bus.subscribe() }
            }
        }
    }
}
