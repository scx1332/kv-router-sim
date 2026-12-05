//! The HTTP server: REST under `/api`, the WebSocket at `/api/ws`, and the
//! dashboard's static files everywhere else (ARCHITECTURE §6).
//!
//! | Method | Path | Body -> Response |
//! |---|---|---|
//! | GET  | `/api/meta`                 | -> `Meta` |
//! | GET  | `/api/scenarios/{id}`       | -> `Scenario` (404 unknown) |
//! | POST | `/api/sim/start`            | `StartRequest` -> `RunStatus` |
//! | POST | `/api/sim/control`          | `ControlRequest` -> `RunStatus` |
//! | POST | `/api/sim/command`          | `SimCommand` -> `{}` |
//! | GET  | `/api/sim/state`            | -> `Snapshot` (404 if idle) |
//! | GET  | `/api/sim/summary`          | -> `RunSummary` (404 if idle) |
//! | GET  | `/api/sim/records?limit=N`  | -> `RequestRecord[]`, newest first (404 if idle) |
//! | POST | `/api/compare`              | `CompareRequest` -> `CompareResponse` |
//! | GET  | `/api/ws`                   | WebSocket, server -> client `WsMessage` |
//!
//! Every error is a non-2xx status with an `ApiError` JSON body -- including
//! malformed JSON, unknown `/api` paths and wrong methods.

use crate::headless::{self, RunError, RunOptions};
use crate::live::{Autostart, Failure, LiveSim, MAX_RECORDS};
use crate::presets::Presets;
use axum::extract::{FromRequest, Path, RawQuery, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use lab_types::*;
use serde::de::DeserializeOwned;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{watch, Semaphore};
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};
use tracing::{debug, error, info, warn};

/// `POST /api/compare` limits: simulated seconds of arrivals, routers per
/// request, and wall-clock time per run.
pub const MAX_COMPARE_DURATION_S: f64 = 3600.0;
pub const MAX_COMPARE_ROUTERS: usize = 12;
pub const COMPARE_WALL_BUDGET: Duration = Duration::from_secs(120);
/// `GET /api/sim/records` without `limit`.
pub const DEFAULT_RECORDS: usize = 100;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub scenarios_dir: PathBuf,
    /// The built dashboard (`dashboard/dist`). If it has no `index.html`, `/`
    /// serves a page explaining how to build it.
    pub static_dir: PathBuf,
    /// `serve --autostart`: keep a run going by itself (an always-on demo).
    /// `None`: wait for `POST /api/sim/start`.
    pub autostart: Option<Autostart>,
}

/// Shared by every handler (cheap to clone).
#[derive(Clone)]
pub struct AppState {
    pub live: Arc<LiveSim>,
    pub presets: Arc<Presets>,
    meta: Arc<Meta>,
    /// Flips to `true` on shutdown; WebSocket tasks watch it.
    pub stop: watch::Receiver<bool>,
    /// At most one comparison at a time: each one already uses a thread per
    /// router, and the live simulation must keep its CPU.
    compare_slots: Arc<Semaphore>,
    pub next_client: Arc<AtomicU64>,
}

// ------------------------------------------------------------- errors

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            warn!("{} {}", self.status.as_u16(), self.error);
        }
        (self.status, Json(ApiError { error: self.error })).into_response()
    }
}

/// `Json<T>` whose rejections (bad JSON, wrong shape, missing content type)
/// are `ApiError` bodies like every other error.
pub struct ApiJson<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for ApiJson<T> {
    type Rejection = Failure;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(ApiJson(v)),
            Err(rej) => Err(Failure::new(rej.status(), rej.body_text())),
        }
    }
}

// ------------------------------------------------------------- handlers

async fn meta(State(app): State<AppState>) -> Json<Meta> {
    Json((*app.meta).clone())
}

async fn scenario(State(app): State<AppState>, Path(id): Path<String>) -> Result<Json<Scenario>, Failure> {
    app.presets.get(&id).map(|p| Json(p.scenario.clone())).ok_or_else(|| unknown_scenario(&app, &id))
}

fn unknown_scenario(app: &AppState, id: &str) -> Failure {
    Failure::not_found(format!("unknown scenario `{id}` (presets: {})", app.presets.ids().join(", ")))
}

/// The scenario of a start / compare request: inline wins over a preset id.
fn resolve_scenario(app: &AppState, inline: Option<Scenario>, id: Option<&str>) -> Result<Scenario, Failure> {
    match (inline, id) {
        (Some(s), _) => {
            lab_sim::build_cluster(&s).map_err(|e| Failure::bad_request(e.to_string()))?;
            Ok(s)
        }
        (None, Some(id)) => app.presets.get(id).map(|p| p.scenario.clone()).ok_or_else(|| unknown_scenario(app, id)),
        (None, None) => Err(Failure::bad_request(
            "give `scenario_id` (a preset id from GET /api/meta) or an inline `scenario`",
        )),
    }
}

async fn start(State(app): State<AppState>, ApiJson(req): ApiJson<StartRequest>) -> Result<Json<RunStatus>, Failure> {
    let mut scenario = resolve_scenario(&app, req.scenario, req.scenario_id.as_deref())?;
    if let Some(seed) = req.seed {
        scenario.seed = seed;
    }
    app.live.start(scenario, req.router, req.speed, req.paused).await.map(Json)
}

async fn control(State(app): State<AppState>, ApiJson(req): ApiJson<ControlRequest>) -> Result<Json<RunStatus>, Failure> {
    app.live.control(req).await.map(Json)
}

async fn command(State(app): State<AppState>, ApiJson(cmd): ApiJson<SimCommand>) -> Result<Json<serde_json::Value>, Failure> {
    app.live.command(cmd).await?;
    Ok(Json(serde_json::json!({})))
}

async fn sim_state(State(app): State<AppState>) -> Result<Json<Snapshot>, Failure> {
    app.live.state().await.map(Json)
}

async fn summary(State(app): State<AppState>) -> Result<Json<RunSummary>, Failure> {
    app.live.summary().await.map(Json)
}

/// `?limit=N` (default [`DEFAULT_RECORDS`], capped at [`MAX_RECORDS`]).
async fn records(State(app): State<AppState>, RawQuery(q): RawQuery) -> Result<Json<Vec<RequestRecord>>, Failure> {
    let mut limit = DEFAULT_RECORDS;
    for pair in q.as_deref().unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "limit" => {
                limit = v
                    .parse()
                    .map_err(|_| Failure::bad_request(format!("limit must be a non-negative integer (got `{v}`)")))?
            }
            other => return Err(Failure::bad_request(format!("unknown query parameter `{other}` (only `limit`)"))),
        }
    }
    app.live.records(limit.min(MAX_RECORDS)).await.map(Json)
}

async fn compare(State(app): State<AppState>, ApiJson(req): ApiJson<CompareRequest>) -> Result<Json<CompareResponse>, Failure> {
    let scenario = resolve_scenario(&app, req.scenario, req.scenario_id.as_deref())?;
    if req.routers.is_empty() {
        return Err(Failure::bad_request("`routers` is empty: give at least one RouterConfig"));
    }
    if req.routers.len() > MAX_COMPARE_ROUTERS {
        return Err(Failure::bad_request(format!("at most {MAX_COMPARE_ROUTERS} routers per comparison (got {})", req.routers.len())));
    }
    let duration = req.duration_s.or(scenario.duration_s).unwrap_or(headless::DEFAULT_DURATION_S);
    if !(duration.is_finite() && duration > 0.0 && duration <= MAX_COMPARE_DURATION_S) {
        return Err(Failure::bad_request(format!(
            "duration_s must be > 0 and <= {MAX_COMPARE_DURATION_S} simulated seconds (got {duration})"
        )));
    }
    let opts = RunOptions { duration_s: Some(duration), seed: req.seed, wall_budget: Some(COMPARE_WALL_BUDGET) };
    let _slot = app.compare_slots.clone().acquire_owned().await.map_err(|_| Failure::new(StatusCode::SERVICE_UNAVAILABLE, "shutting down"))?;
    let t0 = Instant::now();
    let routers = req.routers;
    let n = routers.len();
    let res = tokio::task::spawn_blocking(move || headless::compare(&scenario, &routers, &opts)).await;
    match res {
        Ok(Ok(runs)) => {
            info!("compare: {n} routers x {duration:.0} s simulated in {:.2} s", t0.elapsed().as_secs_f64());
            Ok(Json(CompareResponse { runs }))
        }
        Ok(Err(RunError::Invalid(e))) => Err(Failure::bad_request(e)),
        Ok(Err(RunError::TooSlow(e))) => Err(Failure::new(StatusCode::SERVICE_UNAVAILABLE, e)),
        Ok(Err(RunError::Panicked(e))) => Err(Failure::new(StatusCode::INTERNAL_SERVER_ERROR, e)),
        Err(join) => Err(Failure::new(StatusCode::INTERNAL_SERVER_ERROR, format!("comparison task failed: {join}"))),
    }
}

async fn api_not_found(req: Request) -> Failure {
    Failure::not_found(format!("no such endpoint: {} {}", req.method(), req.uri().path()))
}

async fn method_not_allowed(req: Request) -> Failure {
    Failure::new(StatusCode::METHOD_NOT_ALLOWED, format!("method {} not allowed on {}", req.method(), req.uri().path()))
}

/// One terse line per API request.
async fn log_requests(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let t0 = Instant::now();
    let res = next.run(req).await;
    let ms = t0.elapsed().as_secs_f64() * 1e3;
    if path.starts_with("/api") {
        info!("{method} {path} -> {} ({ms:.1} ms)", res.status().as_u16());
    } else {
        debug!("{method} {path} -> {} ({ms:.1} ms)", res.status().as_u16());
    }
    res
}

/// Shown at `/` when the dashboard has not been built.
fn placeholder_page(dir: &std::path::Path) -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>routerlab</title>
<style>body{{font:15px/1.5 system-ui,sans-serif;max-width:46em;margin:3em auto;padding:0 1em}}code,pre{{background:#f3f3f3;padding:.1em .3em}}</style></head>
<body><h1>routerlab backend is running</h1>
<p>The dashboard is not built: there is no <code>index.html</code> in <code>{}</code>.</p>
<p>Build it once (then reload this page):</p>
<pre>cd dashboard &amp;&amp; npm install &amp;&amp; npm run build</pre>
<p>or run it in dev mode, which proxies <code>/api</code> to this server:</p>
<pre>cd dashboard &amp;&amp; npm install &amp;&amp; npm run dev    # then open http://127.0.0.1:5173</pre>
<p>Or point <code>routerlab serve --static DIR</code> at a build elsewhere.</p>
<h2>API</h2>
<ul><li><a href="/api/meta">GET /api/meta</a> - scenarios, routers, GPU catalog</li>
<li>GET /api/scenarios/{{id}}, GET /api/sim/state, /api/sim/summary, /api/sim/records?limit=N</li>
<li>POST /api/sim/start, /api/sim/control, /api/sim/command, /api/compare</li>
<li>WebSocket /api/ws</li></ul>
<p>See docs/ARCHITECTURE.md &sect;6.</p></body></html>"#,
        dir.display()
    )
}

// ------------------------------------------------------------- assembly

/// The whole application: API routes, static files, CORS, request logs.
pub fn app(state: AppState, static_dir: &std::path::Path) -> Router {
    let api = Router::new()
        .route("/api/meta", get(meta))
        .route("/api/scenarios/{id}", get(scenario))
        .route("/api/sim/start", post(start))
        .route("/api/sim/control", post(control))
        .route("/api/sim/command", post(command))
        .route("/api/sim/state", get(sim_state))
        .route("/api/sim/summary", get(summary))
        .route("/api/sim/records", get(records))
        .route("/api/compare", post(compare))
        .route("/api/ws", get(crate::ws::handler))
        .route("/api", any(api_not_found))
        .route("/api/{*rest}", any(api_not_found))
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(state);

    let index = static_dir.join("index.html");
    let site = if index.is_file() {
        info!("serving the dashboard from {}", static_dir.display());
        // SPA: any path that is not a file gets index.html (client-side routing).
        Router::new().fallback_service(ServeDir::new(static_dir).fallback(ServeFile::new(index)))
    } else {
        warn!("no dashboard build at {} -- `/` will explain how to build it", static_dir.display());
        let page = placeholder_page(static_dir);
        Router::new().route("/", get(move || async move { Html(page) })).fallback(|| async {
            (StatusCode::NOT_FOUND, "not found (the dashboard is not built; see /)")
        })
    };

    api.merge(site).layer(middleware::from_fn(log_requests)).layer(CorsLayer::permissive())
}

/// Load presets, start the simulation thread and serve until `shutdown`
/// resolves. Then close WebSockets, finish in-flight requests and stop the
/// simulation thread.
pub async fn serve(
    listener: TcpListener,
    config: ServerConfig,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let presets = Presets::load(&config.scenarios_dir);
    for (path, e) in &presets.errors {
        error!("scenario {} not loaded: {}", path.display(), e.replace('\n', " "));
    }
    info!("{} scenario presets from {}: {}", presets.list.len(), config.scenarios_dir.display(), presets.ids().join(", "));
    let meta = Meta { scenarios: presets.metas(), routers: lab_router::descriptors(), gpu_catalog: builtin_gpu_catalog() };
    if let Some(a) = &config.autostart {
        info!(
            "autostart: `{}` under router {} at speed {}, {:.0} simulated s per run; restarted {:.1} s after a run finishes or the server goes idle",
            a.scenario.name,
            a.scenario.router.kind,
            a.speed,
            a.scenario.duration_s.unwrap_or_default(),
            a.linger.as_secs_f64()
        );
    }
    let live = Arc::new(LiveSim::spawn_with(config.autostart.clone())?);
    let (stop_tx, stop_rx) = watch::channel(false);
    let state = AppState {
        live: live.clone(),
        presets: Arc::new(presets),
        meta: Arc::new(meta),
        stop: stop_rx,
        compare_slots: Arc::new(Semaphore::new(1)),
        next_client: Arc::new(AtomicU64::new(1)),
    };
    let app = app(state, &config.static_dir);
    if let Ok(addr) = listener.local_addr() {
        info!("routerlab listening on http://{addr}");
    }
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            info!("shutting down");
            let _ = stop_tx.send(true);
        })
        .await;
    let _ = tokio::task::spawn_blocking(move || live.shutdown()).await;
    info!("bye");
    result
}

/// `routerlab serve`: bind, serve, stop on Ctrl-C.
pub fn serve_blocking(addr: SocketAddr, config: ServerConfig) -> std::io::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async move {
        let listener = TcpListener::bind(addr).await.map_err(|e| {
            std::io::Error::new(e.kind(), format!("cannot listen on {addr}: {e} (is another routerlab running? try --port)"))
        })?;
        serve(listener, config, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
    })
}
