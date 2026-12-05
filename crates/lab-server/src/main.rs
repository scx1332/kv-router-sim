//! `routerlab` -- the command-line entry point (ARCHITECTURE §6).
//!
//! ```text
//! routerlab serve   [--host 127.0.0.1] [--port 7900] [--scenarios ./scenarios] [--static ./dashboard/dist]
//!                   [--autostart <scenario.toml|id> [--autostart-router KIND[:k=v...]]
//!                    [--autostart-speed 1] [--autostart-linger 30]]
//! routerlab run     <scenario.toml|id> [--router KIND] [--param k=v]... [--duration S] [--seed N] [--json]
//! routerlab compare <scenario.toml|id> [--routers rr,kv,...] [--duration S] [--seed N] [--json]
//! routerlab scenarios | routers
//! ```
//!
//! Everything here is argument plumbing; the work is done by the library
//! (`headless`, `report`, `server`).

use clap::{Parser, Subcommand};
use lab_server::live::{Autostart, DEFAULT_SPEED};
use lab_server::{headless, presets, report, server};
use lab_types::{CompareResponse, RouterConfig};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "routerlab",
    version,
    about = "A simulated GPU cluster for developing LLM request routers",
    after_help = "Scenarios are preset ids (see `routerlab scenarios`) or paths to TOML files.\n\
                  Router kinds: see `routerlab routers`. Short aliases: rr, rand, ll, sa, kvp."
)]
struct Cli {
    /// Directory of preset scenarios (`*.toml`, id = file stem). Default:
    /// ./scenarios, or the repository's copy if that does not exist.
    #[arg(long, global = true, value_name = "DIR")]
    scenarios: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve the HTTP/WebSocket API and the dashboard.
    Serve {
        /// Address to bind. Keep it local: the API has no authentication.
        #[arg(long, default_value = "127.0.0.1")]
        host: IpAddr,
        /// Port to listen on.
        #[arg(long, default_value_t = 7900)]
        port: u16,
        /// Built dashboard to serve at `/` (default: ./dashboard/dist, or the
        /// repository's copy).
        #[arg(long = "static", value_name = "DIR")]
        static_dir: Option<PathBuf>,
        /// Always-on mode: start this scenario (preset id or TOML file) at
        /// startup, and again whenever a run has finished, or no run has been
        /// loaded, for --autostart-linger seconds. A paused run is left alone.
        /// Each automatic start uses the scenario's seed + 1, so successive
        /// runs are different traffic.
        #[arg(long, value_name = "SCENARIO")]
        autostart: Option<String>,
        /// Router for the automatic runs, `kind[:name=value...]` (default:
        /// the scenario's own `[router]`).
        #[arg(long, value_name = "KIND[:k=v...]", requires = "autostart")]
        autostart_router: Option<String>,
        /// Speed of the automatic runs: simulated seconds per wall second (0 =
        /// as fast as possible). Re-applied at every automatic start.
        #[arg(long, value_name = "X", default_value_t = DEFAULT_SPEED, requires = "autostart")]
        autostart_speed: f64,
        /// Wall seconds a finished run stays on screen (or the server stays
        /// idle) before the next automatic start.
        #[arg(long, value_name = "S", default_value_t = 30.0, requires = "autostart")]
        autostart_linger: f64,
    },
    /// Run one scenario headless (as fast as possible) and print its summary.
    Run {
        /// Preset id or path to a scenario TOML file.
        scenario: String,
        /// Router kind (default: the scenario's own `[router]`).
        #[arg(long)]
        router: Option<String>,
        /// Router parameter `name=value` (repeatable).
        #[arg(long = "param", value_name = "NAME=VALUE")]
        params: Vec<String>,
        /// Seconds of arrivals (overrides the scenario's `duration_s`); the
        /// run then drains the requests in flight.
        #[arg(long, value_name = "S")]
        duration: Option<f64>,
        /// Seed (overrides the scenario's `seed`).
        #[arg(long)]
        seed: Option<u64>,
        /// Print the `RunSummary` as JSON.
        #[arg(long)]
        json: bool,
        /// Also print the metrics time series in buckets of S seconds.
        #[arg(long, value_name = "S")]
        series: Option<f64>,
    },
    /// Run one scenario under several routers (in parallel) and compare them.
    Compare {
        /// Preset id or path to a scenario TOML file.
        scenario: String,
        /// Comma-separated routers, each `kind[:name=value...]`, e.g.
        /// `rr,kv,kv:overlap_score_credit=0`. `all` = every policy but `template`.
        #[arg(long, default_value = "all")]
        routers: String,
        /// Seconds of arrivals (overrides the scenario's `duration_s`); each
        /// run then drains the requests in flight.
        #[arg(long, value_name = "S")]
        duration: Option<f64>,
        /// Seed (overrides the scenario's `seed`); every router sees the same
        /// workload.
        #[arg(long)]
        seed: Option<u64>,
        /// Print a `CompareResponse` as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the preset scenarios.
    Scenarios {
        /// Print the `ScenarioMeta` list (as `GET /api/meta` has it) as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the routing policies with their knobs and defaults.
    Routers {
        /// Print the `RouterDescriptor` list as JSON.
        #[arg(long)]
        json: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = real_main(cli) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn real_main(cli: Cli) -> Result<(), String> {
    let scenarios_dir = cli.scenarios.unwrap_or_else(|| presets::default_dir("scenarios"));
    match cli.cmd {
        Cmd::Serve { host, port, static_dir, autostart, autostart_router, autostart_speed, autostart_linger } => {
            // Checked before anything else, so a bad flag stops the server
            // at startup with a clear message.
            let autostart = autostart
                .map(|sc| autostart_config(&sc, autostart_router.as_deref(), autostart_speed, autostart_linger, &scenarios_dir))
                .transpose()?;
            init_logging();
            let static_dir = static_dir.unwrap_or_else(|| presets::default_dir("dashboard/dist"));
            let config = server::ServerConfig { scenarios_dir, static_dir, autostart };
            server::serve_blocking((host, port).into(), config).map_err(|e| e.to_string())
        }
        Cmd::Run { scenario, router, params, duration, seed, json, series } => {
            let base = presets::resolve(&scenario, &scenarios_dir)?;
            let mut cfg = match router {
                Some(kind) => RouterConfig { kind: headless::expand_alias(&kind), seed: 0, params: Default::default() },
                None => base.router.clone(),
            };
            for p in &params {
                let (k, v) = headless::parse_param(p)?;
                cfg.params.insert(k, v);
            }
            let opts = headless::RunOptions { duration_s: duration, seed, wall_budget: None };
            let sc = headless::prepare(&base, &opts)?;
            let arrivals = sc.duration_s.unwrap_or_default();
            let sample_us = sc.engine.sample_interval_us;
            let sim = headless::run_sim(sc, &cfg, None)?;
            let summary = sim.summary();
            if let Some(bucket) = series.filter(|b| *b > 0.0) {
                print!("{}", report::series_text(sim.metrics(), sample_us, bucket));
                println!();
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?);
            } else {
                print!("{}", report::summary_text(&summary, arrivals));
            }
            Ok(())
        }
        Cmd::Compare { scenario, routers, duration, seed, json } => {
            let base = presets::resolve(&scenario, &scenarios_dir)?;
            let routers = headless::parse_router_list(&routers)?;
            let opts = headless::RunOptions { duration_s: duration, seed, wall_budget: None };
            let sc = headless::prepare(&base, &opts)?;
            let runs = headless::compare(&base, &routers, &opts)?;
            if json {
                let body = CompareResponse { runs };
                println!("{}", serde_json::to_string_pretty(&body).map_err(|e| e.to_string())?);
            } else {
                print!("{}", report::compare_table(&runs, sc.duration_s.unwrap_or_default(), sc.seed));
            }
            Ok(())
        }
        Cmd::Scenarios { json } => {
            let p = presets::Presets::load(&scenarios_dir);
            if json {
                println!("{}", serde_json::to_string_pretty(&p.metas()).map_err(|e| e.to_string())?);
            } else {
                print!("{}", report::scenarios_text(&p));
            }
            Ok(())
        }
        Cmd::Routers { json } => {
            let d = lab_router::descriptors();
            if json {
                println!("{}", serde_json::to_string_pretty(&d).map_err(|e| e.to_string())?);
            } else {
                print!("{}", report::routers_text(&d));
            }
            Ok(())
        }
    }
}

/// `serve --autostart ...` -> a validated [`Autostart`]: the scenario resolves
/// like `run`'s argument, the router parses like one item of `--routers`.
fn autostart_config(scenario: &str, router: Option<&str>, speed: f64, linger_s: f64, dir: &Path) -> Result<Autostart, String> {
    let sc = presets::resolve(scenario, dir).map_err(|e| format!("--autostart: {e}"))?;
    let router = router.map(headless::parse_router).transpose().map_err(|e| format!("--autostart-router: {e}"))?;
    let linger = Duration::try_from_secs_f64(linger_s)
        .map_err(|_| format!("--autostart-linger must be a number of seconds >= 0 (got {linger_s})"))?;
    Autostart::new(sc, router, speed, linger).map_err(|e| format!("cannot autostart `{scenario}`: {e}"))
}

/// Terse logs to stderr; `RUST_LOG` overrides the default level.
fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,tower_http=warn"));
    use std::io::IsTerminal;
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .compact()
        .init();
}
