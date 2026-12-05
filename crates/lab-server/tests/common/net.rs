//! A real server on an ephemeral port, an HTTP client and a WebSocket
//! client -- with every body checked against the `lab_types::wire` contract.

use futures_util::StreamExt;
use lab_server::presets::default_dir;
use lab_server::server::{serve, ServerConfig};
use lab_types::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Parse `text` as `T` and require that `T` serialises back to the very
/// same JSON: no unknown fields, nothing missing, same names and shapes.
/// This is what guarantees the dashboard's hand-written TypeScript mirror.
pub fn decode<T: DeserializeOwned + Serialize>(text: &str) -> T {
    let raw: Value = serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON ({e}): {}", &text[..text.len().min(300)]));
    let typed: T = serde_json::from_value(raw.clone()).unwrap_or_else(|e| {
        panic!("does not match {} ({e}): {}", std::any::type_name::<T>(), &text[..text.len().min(300)])
    });
    let back = serde_json::to_value(&typed).unwrap();
    assert_eq!(back, raw, "{} does not round-trip exactly", std::any::type_name::<T>());
    typed
}

/// A static directory with a recognisable dashboard build.
pub fn fake_dashboard() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("routerlab-dist-{}-{}", std::process::id(), rand_suffix()));
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("index.html"), "<!doctype html><title>dash</title>FAKE-DASHBOARD").unwrap();
    std::fs::write(dir.join("assets/app.js"), "console.log('FAKE-JS')").unwrap();
    dir
}

fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

pub struct TestServer {
    pub addr: SocketAddr,
    pub http: reqwest::Client,
    stop: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<std::io::Result<()>>>,
}

impl TestServer {
    pub async fn start() -> Self {
        Self::start_with(fake_dashboard()).await
    }

    pub async fn start_with(static_dir: PathBuf) -> Self {
        Self::start_config(ServerConfig { scenarios_dir: default_dir("scenarios"), static_dir, autostart: None }).await
    }

    /// `routerlab serve --autostart ...`
    pub async fn start_autostart(autostart: lab_server::live::Autostart) -> Self {
        Self::start_config(ServerConfig { scenarios_dir: default_dir("scenarios"), static_dir: fake_dashboard(), autostart: Some(autostart) })
            .await
    }

    pub async fn start_config(config: ServerConfig) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(serve(listener, config, async {
            let _ = rx.await;
        }));
        Self { addr, http: reqwest::Client::new(), stop: Some(tx), handle: Some(handle) }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    /// Raw request: status and body text.
    pub async fn raw(&self, method: &str, path: &str, body: Option<(&str, &str)>) -> (u16, String) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut rb = self.http.request(m, self.url(path));
        if let Some((ctype, text)) = body {
            rb = rb.header("content-type", ctype).body(text.to_string());
        }
        let res = rb.send().await.unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    }

    pub async fn get<T: DeserializeOwned + Serialize>(&self, path: &str) -> T {
        let (status, text) = self.raw("GET", path, None).await;
        assert_eq!(status, 200, "GET {path}: {text}");
        decode(&text)
    }

    pub async fn post<T: DeserializeOwned + Serialize>(&self, path: &str, body: &impl Serialize) -> T {
        let json = serde_json::to_string(body).unwrap();
        let (status, text) = self.raw("POST", path, Some(("application/json", &json))).await;
        assert_eq!(status, 200, "POST {path} {json}: {text}");
        decode(&text)
    }

    /// Expect a non-2xx with an `ApiError` body; returns its message.
    pub async fn err(&self, method: &str, path: &str, body: Option<&str>, status: u16) -> String {
        let (got, text) = self.raw(method, path, body.map(|b| ("application/json", b))).await;
        assert_eq!(got, status, "{method} {path} {body:?}: {text}");
        let e: ApiError = decode(&text);
        assert!(!e.error.is_empty());
        e.error
    }

    pub async fn control(&self, req: ControlRequest) -> RunStatus {
        self.post("/api/sim/control", &req).await
    }

    pub async fn command(&self, cmd: SimCommand) {
        let v: Value = self.post("/api/sim/command", &cmd).await;
        assert_eq!(v, serde_json::json!({}));
    }

    pub async fn state(&self) -> Snapshot {
        self.get("/api/sim/state").await
    }

    pub async fn start_run(&self, req: &StartRequest) -> RunStatus {
        self.post("/api/sim/start", req).await
    }

    pub async fn ws(&self) -> Ws {
        let (stream, _) = tokio_tungstenite::connect_async(format!("ws://{}/api/ws", self.addr)).await.unwrap();
        Ws { stream }
    }

    /// Graceful shutdown; the server must exit cleanly and promptly.
    pub async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        let h = self.handle.take().unwrap();
        let res = tokio::time::timeout(Duration::from_secs(10), h).await.expect("server did not shut down in 10 s");
        res.unwrap().unwrap();
    }
}

pub fn start_req(id: &str, speed: f64, paused: bool) -> StartRequest {
    StartRequest { scenario_id: Some(id.into()), speed: Some(speed), paused, ..Default::default() }
}

pub struct Ws {
    pub stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl Ws {
    /// The next `WsMessage` (contract-checked), within 5 s.
    pub async fn next(&mut self) -> WsMessage {
        self.try_next(Duration::from_secs(5)).await.expect("no WebSocket message within 5 s")
    }

    pub async fn try_next(&mut self, within: Duration) -> Option<WsMessage> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let msg = tokio::time::timeout_at(deadline, self.stream.next()).await.ok()?;
            match msg {
                Some(Ok(Message::Text(t))) => return Some(decode::<WsMessage>(t.as_str())),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                other => panic!("unexpected WebSocket frame: {other:?}"),
            }
        }
    }

    /// Skip messages until `pred` matches (within 10 s); returns it and the
    /// messages skipped.
    pub async fn until(&mut self, pred: impl Fn(&WsMessage) -> bool) -> (WsMessage, Vec<WsMessage>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut skipped = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Some(m) = self.try_next(left).await else {
                let brief: Vec<String> = skipped.iter().map(brief).collect();
                panic!("no matching message within 10 s; skipped: {brief:?}");
            };
            if pred(&m) {
                return (m, skipped);
            }
            skipped.push(m);
        }
    }

    /// Everything that arrives during `d`.
    pub async fn collect(&mut self, d: Duration) -> Vec<WsMessage> {
        let deadline = tokio::time::Instant::now() + d;
        let mut out = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return out;
            }
            match self.try_next(left).await {
                Some(m) => out.push(m),
                None => return out,
            }
        }
    }
}

/// One-line description of a message, for failure output.
pub fn brief(m: &WsMessage) -> String {
    match m {
        WsMessage::Hello { run, history, .. } => format!("hello(run {}, {:?}, {} pts)", run.run_id, run.state, history.len()),
        WsMessage::Idle => "idle".into(),
        WsMessage::Snapshot { run, sim } => format!("snapshot(run {}, {:?}, t={})", run.run_id, run.state, sim.now_us),
        WsMessage::Metrics { points } => format!("metrics({:?})", points.iter().map(|p| p.seq).collect::<Vec<_>>()),
        WsMessage::Events { events, dropped } => format!("events({}, dropped {dropped})", events.len()),
    }
}

pub fn is_hello(m: &WsMessage) -> bool {
    matches!(m, WsMessage::Hello { .. })
}

pub fn snapshot_of(m: &WsMessage) -> Option<(&RunStatus, &Snapshot)> {
    match m {
        WsMessage::Snapshot { run, sim } => Some((run, sim)),
        _ => None,
    }
}
