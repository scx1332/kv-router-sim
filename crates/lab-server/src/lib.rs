//! `lab-server` -- the `routerlab` binary's library: the HTTP/WebSocket
//! backend of the dashboard and the headless CLI (ARCHITECTURE §6).
//!
//! Module map:
//!
//! * [`presets`]  -- scenario presets from a directory; `<id|file.toml>` lookup.
//! * [`headless`] -- run a scenario to completion as fast as possible; compare
//!   routers in parallel threads. Used by the CLI and `POST /api/compare`.
//! * [`report`]   -- plain-text tables for the CLI.
//! * [`live`]     -- the live simulation: one OS thread that owns the
//!   `Simulation`, applies commands, paces it against the wall clock and
//!   publishes WebSocket frames; with `serve --autostart`, it also keeps a
//!   run going by itself.
//! * [`events`]   -- the policy that bounds the event log sent to browsers.
//! * [`ws`]       -- one task per WebSocket client.
//! * [`server`]   -- axum routes, REST handlers, static files, startup and
//!   graceful shutdown.
//!
//! ```text
//!  REST handler ──► LiveSim (mpsc) ──► sim thread ──► broadcast bus ──► ws tasks ──► browsers
//!       ▲                                   │
//!       └──────────── oneshot reply ◄───────┘
//! ```

pub mod events;
pub mod headless;
pub mod live;
pub mod presets;
pub mod report;
pub mod server;
pub mod ws;
