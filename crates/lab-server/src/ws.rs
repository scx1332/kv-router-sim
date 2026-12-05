//! `GET /api/ws`: the server -> dashboard push channel.
//!
//! One task per client. It subscribes through the simulation thread, which
//! hands back the frames that bring the client up to date (`hello` +
//! `snapshot`, or `idle`) together with a receiver positioned right after
//! them on the broadcast bus; from then on the task just forwards frames.
//!
//! * **Slow client**: frames pile up in the bus ring, not in the simulation.
//!   When the client falls more than `BUS_CAPACITY` frames behind it gets
//!   `Lagged`, and the task resubscribes: the client receives a fresh `hello`
//!   (full metrics history) and continues from there -- exactly what a
//!   reconnect would give it, without the reconnect.
//! * **Dead client**: a send that does not complete within [`SEND_TIMEOUT`]
//!   (the TCP window is full and nothing is reading) closes the connection.
//! * **Messages from the client** are ignored (the protocol is one-way);
//!   pings are answered by the WebSocket layer.

use crate::server::AppState;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tracing::{info, warn};

/// A client that cannot take one frame in this long is considered dead.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn handler(ws: WebSocketUpgrade, State(app): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| client(socket, app))
}

async fn client(socket: WebSocket, app: AppState) {
    let id = app.next_client.fetch_add(1, Ordering::Relaxed);
    info!("ws client {id} connected");
    let (mut sink, mut stream) = socket.split();
    let mut stop = app.stop.clone();
    let why = 'session: loop {
        let Some(mut sub) = app.live.subscribe().await else { break 'session "server shutting down" };
        for f in sub.initial.drain(..) {
            if !send(&mut sink, Message::Text(f)).await {
                break 'session "send failed";
            }
        }
        loop {
            tokio::select! {
                msg = sub.rx.recv() => match msg {
                    Ok(f) => {
                        if !send(&mut sink, Message::Text(f)).await {
                            break 'session "send failed or timed out";
                        }
                    }
                    Err(RecvError::Lagged(n)) => {
                        warn!("ws client {id} fell {n} frames behind; resynchronising it with a fresh hello");
                        continue 'session;
                    }
                    Err(RecvError::Closed) => break 'session "simulation thread stopped",
                },
                incoming = stream.next() => match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break 'session "closed by client",
                    Some(Ok(_)) => {}
                },
                _ = stop.changed() => {
                    let close = CloseFrame { code: axum::extract::ws::close_code::AWAY, reason: "server shutting down".into() };
                    let _ = tokio::time::timeout(Duration::from_secs(1), sink.send(Message::Close(Some(close)))).await;
                    break 'session "server shutting down";
                }
            }
        }
    };
    info!("ws client {id} disconnected ({why})");
}

/// Send one message; false if the client is gone or too slow.
async fn send<S>(sink: &mut S, msg: Message) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
{
    matches!(tokio::time::timeout(SEND_TIMEOUT, sink.send(msg)).await, Ok(Ok(())))
}
