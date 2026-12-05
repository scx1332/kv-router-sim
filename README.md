# routerlab

routerlab is a simulated GPU cluster for developing LLM request routers,
modelled on the router of [NVIDIA Dynamo](https://docs.nvidia.com/dynamo/latest/).
Nothing here runs a model. The PCs, GPU cards, network and inference engines
are artificial and driven by a deterministic discrete-event simulator, so a
ten-minute workload on a 12-GPU rack replays in well under a second. The
routing problem is real, though: where to send each request so that it starts
fast (TTFT), streams smoothly (ITL) and reuses KV cache. You solve it by
implementing the `Router` trait. Then you watch your router on a live
dashboard, or compare it with Dynamo-style policies from the command line.

The design is in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md). Guided
experiments with measured results are in
[`docs/EXPERIMENTS.md`](docs/EXPERIMENTS.md).

## Run it with Docker

No Rust or Node needed: every push to `main` publishes an image with the
binary, the presets and the built dashboard (for x86-64 and arm64).

```sh
# Dashboard on http://127.0.0.1:7900 (Ctrl-C stops it)
docker run --rm -p 127.0.0.1:7900:7900 ghcr.io/scx1332/kv-router-sim

# The command line works too
docker run --rm ghcr.io/scx1332/kv-router-sim compare steady-chat --routers rr,kv,kv-plus

# Your own scenarios: mount a directory of *.toml files over the presets
docker run --rm -p 127.0.0.1:7900:7900 \
  -v "$PWD/scenarios:/opt/routerlab/scenarios:ro" ghcr.io/scx1332/kv-router-sim
```

The API has no login, so publish the port on `127.0.0.1` as above. To build
the image yourself: `docker build -t routerlab .` (see the `Dockerfile`; the
workflow is `.github/workflows/docker.yml`). To try your own router you need
the source build below: routers are compiled in.

## Prerequisites

- Rust with cargo (tested with 1.100).
- Node.js and npm, only if you want to rebuild the dashboard (tested with
  Node 26.14 and npm 11.21).

## Quick start

Run everything from the repository root.

```sh
# 1. Build the backend (one binary: routerlab)
cargo build --release

# 2. Build the dashboard (once, and after changing dashboard/)
cd dashboard && npm ci && npm run build && cd ..

# 3. Serve the API and the dashboard on http://127.0.0.1:7900
./target/release/routerlab serve
```

Open <http://127.0.0.1:7900>, pick a scenario and press start. `serve` reads
its presets from `./scenarios` and serves the dashboard from `./dashboard/dist`.
Use `--scenarios DIR` and `--static DIR` to point elsewhere. If
`dashboard/dist` has not been built, `/` shows a page explaining how to build
it, and the API keeps working. Ctrl-C shuts the server down cleanly.

The server binds 127.0.0.1 on purpose, because the API has no authentication.

### Always-on mode

```sh
./target/release/routerlab serve --autostart steady-chat
```

With `--autostart SCENARIO` (a preset id or a TOML file) nobody has to press
start. The server starts the scenario at once and starts it again whenever
the server has rested for `--autostart-linger` seconds (default 30). Resting
means one of two things:

- the run has finished, and its summary stays on screen meanwhile (this
  includes a run someone started from the dashboard);
- no run is loaded, because someone pressed stop or a crash unloaded it.

A paused run is left alone. Each automatic start re-applies
`--autostart-speed` (default 1, real time) and uses the next seed (42, 43, …
for `steady-chat`), so every hour is different traffic yet reproducible from
its seed. `--autostart-router KIND[:k=v...]` replaces the scenario's router.
A bad flag stops the server at startup.

Runs restart instead of running forever because the engine keeps a run's
whole metrics history: a run that ends has bounded memory. `steady-chat` is
made for this mode: one hour of chat arriving at a constant average rate.

The server itself has no authentication. To put it online, keep it on
127.0.0.1 behind a reverse proxy. The proxy should pass GET requests and the
WebSocket (`/api/ws`) to everyone and ask for a password on the POST
endpoints (`/api/sim/start`, `/api/sim/control`, `/api/sim/command`,
`/api/compare`). If a visitor cancels the browser's sign-in prompt, the
dashboard tells them the controls are locked.

### Dashboard development (Vite)

Run the backend and the Vite dev server side by side. Vite serves the UI with
hot reload on port 5173 and proxies `/api`, including the WebSocket, to the
backend on 7900:

```sh
./target/release/routerlab serve        # terminal 1
cd dashboard && npm run dev             # terminal 2, then open http://127.0.0.1:5173
```

## Command line

```
routerlab serve     [--host 127.0.0.1] [--port 7900] [--scenarios ./scenarios] [--static ./dashboard/dist]
                    [--autostart <scenario.toml|id> [--autostart-router KIND[:k=v...]]
                     [--autostart-speed 1] [--autostart-linger 30]]
routerlab run       <scenario.toml|id> [--router KIND] [--param k=v]... [--duration S] [--seed N] [--json] [--series S]
routerlab compare   <scenario.toml|id> [--routers rr,kv,...] [--duration S] [--seed N] [--json]
routerlab scenarios [--json]
routerlab routers   [--json]
```

- **`serve`** runs the API and the dashboard; `--autostart` is the always-on
  mode described above.
- **`scenarios`** lists the presets in `./scenarios` and what to look for in
  each.
- **`routers`** lists every routing policy with its knobs, defaults and ranges.
- **`run`** replays one scenario as fast as possible and prints a summary:
  latency percentiles, throughput, goodput, cache hit and a per-GPU table.
  `--series 60` adds a time series in 60-second buckets.
- **`compare`** runs the same scenario under several routers, one thread each,
  and prints them side by side.
  - Every router sees exactly the same workload, because the seed is the same.
  - `--routers` takes kinds or the short aliases (`rr`, `rand`, `ll`, `sa`,
    `kvp`), with optional knobs: `kv:overlap_score_credit=0`.
  - The default, `all`, means every policy except `template`.

A scenario argument is either a preset id or a path to a TOML file. Here is
the 12-GPU rack, where every conversation re-sends a long history that only
one GPU has cached:

```
$ ./target/release/routerlab compare rack-prefix-heavy --routers rr,random,ll,sa,kv,kv-plus
Rack: 12 GPUs, prefix-heavy agents + RAG  --  arrivals for 600 s, seed 2024, then drained
                          TTFT ms                 ITL ms              out  req/s goodput    SLA  cache   done   fail
router                p50     p95     p99     p50    p95    p99     tok/s          req/s     ok    hit              
round-robin           301    2638    4948      22     49    725      3029  10.16    6.53    64%    53%   6462      0
random                412    3981    9634      22     51    807      3026  10.17    5.97    59%    53%   6446      0
least-loaded          285    1630    2867      22     34    510      3157  10.62    8.40    79%    55%   6618      0
session-affinity       63     840    1417      21     32     54      3221  10.84   10.51    97%    87%   6752      0
kv                    163     889    1516      22     35    222      3195  10.74   10.17    95%    74%   6691      0
kv-plus                58     659    1253      22     30     50      3269  11.00   10.79    98%    89%   6777      0
```

- **goodput** counts requests per second that met the scenario's SLA (TTFT and
  ITL targets); **SLA ok** is the same thing as a share of all requests.
- **cache hit** is the share of prompt tokens served from KV cache.
- **fail** counts requests that failed, were rejected, or never finished.

Runs are deterministic: the same command prints the same table.

### HTTP API

`serve` implements the API in `docs/ARCHITECTURE.md` §6:

| Method | Path | Body → Response |
|---|---|---|
| GET | `/api/meta` | → `Meta` |
| GET | `/api/scenarios/{id}` | → `Scenario` |
| POST | `/api/sim/start` | `StartRequest` → `RunStatus` |
| POST | `/api/sim/control` | `ControlRequest` → `RunStatus` |
| POST | `/api/sim/command` | `SimCommand` → `{}` |
| GET | `/api/sim/state` | → `Snapshot` |
| GET | `/api/sim/summary` | → `RunSummary` |
| GET | `/api/sim/records?limit=N` | → `RequestRecord[]` |
| POST | `/api/compare` | `CompareRequest` → `CompareResponse` |
| GET | `/api/ws` | WebSocket of `WsMessage` |

The JSON bodies are the types in `crates/lab-types/src/wire.rs`. Every error is
a non-2xx response with an `{"error": "..."}` body. The module docs in
`crates/lab-server/src/` cover the semantics:

- run control and pacing: `live.rs`;
- what a WebSocket client receives and when: `ws.rs`;
- how events are sampled at high speed: `events.rs`.

## Repository map

| Path | What |
|---|---|
| `crates/lab-types` | The contract: scenario format, `Router` trait, wire JSON. |
| `crates/lab-sim` | The discrete-event engine: workload, network, workers, KV pools, mock inference, metrics. |
| `crates/lab-router` | The routing policies: round-robin, random, least-loaded, p2c, session-affinity, kv (Dynamo), kv-plus, and a template to copy. |
| `crates/lab-server` | The `routerlab` binary: CLI (`main.rs`, `headless.rs`, `report.rs`), HTTP API (`server.rs`), live simulation thread (`live.rs`), WebSocket (`ws.rs`, `events.rs`), presets (`presets.rs`). |
| `crates/lab-server/tests` | Integration tests: engine × routers, HTTP API, WebSocket, autostart, KV-routing claims. |
| `dashboard/` | React + Vite + TypeScript UI. |
| `scenarios/` | Preset scenarios (TOML). Each one's `description` says what to look for. |
| `docs/` | Architecture and experiments. |

## Write your own router

[`crates/lab-router/README.md`](crates/lab-router/README.md#write-your-own-router)
walks through it. In short:

1. Copy `crates/lab-router/src/policies/template.rs`.
2. Register the new kind in `descriptors()` and `build_router()` in
   `crates/lab-router/src/lib.rs`.
3. Test it with the router crate's `testkit`.

Once registered, it is available everywhere:

- `routerlab routers` lists it with its knobs.
- `routerlab compare <scenario> --routers rr,kv,my-router` benchmarks it.
- The dashboard can hot-swap to it during a live run.
- `cargo test -p lab-server` runs it through every preset, hot swaps and
  faults, with the engine's invariants checked.

## Tests

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
```
