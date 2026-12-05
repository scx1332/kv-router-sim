# lab-router

Routing policies for routerlab, modelled on NVIDIA Dynamo's router. A router
is a pure decision core: the engine tells it what happens (`on_event`) and
asks where each stage of a request should go (`route`). It never touches the
clock or the network, so the same code could sit in a real frontend.

```rust
pub fn descriptors() -> Vec<RouterDescriptor>;                         // what the dashboard lists
pub fn build_router(config: &RouterConfig) -> Result<Box<dyn Router>, String>;
```

## How the pieces fit

```
route(stage, req, ctx)
  │
  ├─ eligibility::pool   who may serve this stage (alive + right role + disagg rules)
  ├─ the policy           picks one candidate
  │    └─ kv / kv-plus:   indexer (cached prefix per worker)
  │                       + ledger (what we already sent where)
  │                       → cost per candidate → selector (argmin / softmax)
  ├─ record the decision  (there is no separate "dispatched" event)
  └─ explain             one row per candidate: cost + named terms → dashboard
```

| module | what it is |
|---|---|
| `eligibility` | Candidate pools per stage; liveness; conditional-disaggregation knobs. |
| `ledger` | `ActiveSequences`: per worker, requests in flight, prompt tokens still owed, pinned blocks (shared prefixes counted once), images to encode. 300 s safety expiry. |
| `indexer` | `RadixIndexer` (prefix tree from `KvEvent`s) and `ApproxIndexer` (predictions from our own decisions, TTL). `find_matches(hashes)` → overlap per worker. |
| `kv::cost` | Dynamo's cost formula and kv-plus's seconds model, as pure functions. |
| `selector` | Lowest cost with random ties, or softmax over normalised costs. |
| `policies` | The non-KV policies and `template`. |
| `params`, `explain`, `rng` | Knob validation, explain builders, seeded ChaCha8 RNG. |
| `testkit` | Hand-built clusters, requests and a `Harness` to drive any router without the engine. |

## The policies and what each teaches

| kind | rule | lesson |
|---|---|---|
| `round-robin` | take turns, per stage | equal *counts* are not equal *work*; ignores cache |
| `random` | uniform | balances on average, unlucky in the worst case |
| `least-loaded` | fewest requests *we* have in flight there | why routers keep their own books (load reports are stale) |
| `p2c` | sample two, keep the less loaded | one comparison fixes most of random's imbalance |
| `session-affinity` | a session sticks to its first worker | within-session reuse for free; blind to shared prompts and load |
| `kv` | Dynamo's KV-aware cost | trading cache hits against load |
| `kv-plus` | kv + card speed + network | what a block count cannot see |
| `template` | first eligible worker | the contract, nothing else — copy this |

### `kv` (Dynamo)

```
raw_prefill_blocks      = active_prefill_blocks + incoming_prompt_blocks
adjusted_prefill_blocks = max(0, raw_prefill_blocks - overlap_score_credit * overlap_blocks)
potential_decode_blocks = active_decode_blocks + incoming_active_blocks
active_request_blocks   = decode_active_request_weight * active_requests
cost = prefill_load_scale * adjusted_prefill_blocks + potential_decode_blocks + active_request_blocks
```

Lower wins. A cached block is worth exactly the prefill it saves (credit 1),
so with equal load the longest overlap wins, and extra load on that worker
beats it once the load exceeds `overlap_score_credit * overlap_blocks`
(tested in `src/tests/kv.rs`). Disaggregated: prefill-only workers
get the prefill term only; the decode stage gets the decode term only (no
credit). Without KV events (`use_kv_events = 0`) the indexer predicts caches
from routing decisions and forgets them `ttl_secs` later.

**Cache hits against decode memory.** The two halves of the cost pull in
different directions. The prefill half rewards the worker that caches the
prompt. The decode half charges every block a worker holds for its running
sequences, and on long-context traffic it swings from worker to worker by as
much as a cached history saves, so at Dynamo's defaults it often outvotes the
cache: kv trades cache hits for balanced KV memory. Measured on every preset,
kv at its defaults reuses less cache than plain session-affinity (rack: 74%
against 87%). `prefill_load_scale` sets the exchange rate: at 8 kv matches
session-affinity's hit ratio there and beats its TTFT p95; at 0 only the
memory term is left and kv reuses barely more than round-robin (58% against
53%). This is Dynamo's formula working as designed, not a bug; see
experiment 2 in `docs/EXPERIMENTS.md`.

**A credit above 1 does not chase hits harder.** Because of the
`max(0, ...)`, every worker whose `credit * overlap` exceeds its prefill work
is clamped to the same 0. A full hit and a partial hit (only the system
prompt) then look alike, and the credit also cancels prefill already queued
on that worker, so the decode term decides. On the rack, credit 1, 2 and 4
gave 74%, 73% and 71% cache hit. Use `prefill_load_scale` to weight the
cache more.

Where Dynamo's docs are silent we chose, and say so in the code:
prompt "blocks" are `tokens / block_size` (fractional, as in Dynamo's source);
`incoming_active_blocks` = the request's blocks not already pinned on the
worker + 1 for a partial last block; prefill tokens owed are released at
`FirstToken` *or* `PrefillDone`; ties at temperature 0 are broken at random
(as in Dynamo's source); softmax normalises costs to `[0, 1]` first.

The `Encode` stage scores encoders by images still to encode + this
request's images - those the router predicts the encoder still caches. The
router cannot see the engine's cache size, so `embedding_cache_images`
(default 256, the engine default) tells it.

### `kv-plus`

`kv` with costs in estimated **seconds of waiting** on each worker's own card
(`card_speed_normalisation`) and a network-aware decode stage
(`network_aware_decode`); with both off it is exactly `kv` (tested). In
seconds mode, per candidate:

| term | what it is | switch |
|---|---|---|
| `*_prefill_s`, `overlap_credit_s` | kv's prefill term, at the card's `prefill_tps` | always |
| `queue_wait_s` | once the router has `max_batch_size` requests in flight there: requests ahead x how often a full batch frees a slot | `queue_wait` |
| `prefill_stall_s` | aggregated workers: sequences in the batch x this prompt's uncached prefill seconds (they share engine steps) | `interference` |
| `batch_slowdown_s` | decode stage: sequences in the batch x how much each slows this answer's decode steps (`decode_batch_slope`) | `interference` |
| `decode_s` | the answer's decode time in the batch it joins | `decode_time_weight` (default 0) |
| `kv_transfer_s` | decode stage: time to copy the KV the candidate lacks | `network_aware_decode` |

Why waiting and not end-to-end time: decode time is seconds per answer, far
more than the waiting terms, so counting it makes a fast card worth queueing
for. Counted in full with neither waiting term (`decode_time_weight=1`,
`queue_wait=0`, `interference=0`, close to how kv-plus was first written),
it meets the SLA on `burst-overload` for 69% of requests against kv's 94%.
The default meets it for 96%, and beats kv on every preset over ten seeds
(EXPERIMENTS, experiment 5 and "Effects that did not show up"). Only the
load-dependent part of decode time enters by default, as `batch_slowdown_s`
at the decode stage. It spreads decodes by card speed: on `homelab-disagg`
the RTX 5090 takes most of them and ITL halves, while an idle decode card
still gets work. Without it, below the batch cap only the KV copy tells
decode cards apart, so each session sticks to whichever card first held its
history (EXPERIMENTS, experiment 4). Each switch is there to be turned off
and watched.
The estimate is rough (see `src/kv/cost.rs`): it ignores slots held during
prefill or KV transfer, link contention and output-length spread.

## Write your own router

1. **Copy** `src/policies/template.rs` to `src/policies/my_router.rs`; rename
   the struct and the kind string (`"my-router"`) in `kind()`, `descriptor()`
   and the explain calls.
2. **Register** it: `pub mod my_router;` in `src/policies/mod.rs`, its
   `descriptor()` in `descriptors()` and a `"my-router" => ...` arm in
   `build_router()` (both in `src/lib.rs`). The registry tests then check its
   descriptor and params automatically.
3. **Know what you are called with, and when** (`docs/ARCHITECTURE.md` §3):

   | call | when | do |
   |---|---|---|
   | `init(cluster)` | first, and again if the cluster changes or the router is hot-swapped | size per-worker state; keep what still holds |
   | `route(Encode)` | request has images and the cluster has encode workers | |
   | `route(Prefill)` | at arrival, or when encoding ends | release the encode stage's charge |
   | `Kv(Stored/Removed/Cleared)` | a worker's cache changed (a few ms late) | update your cache view |
   | `PrefillDone` | a prefill-only worker finished the prompt | release that worker |
   | `route(Decode)` | right after `PrefillDone` | |
   | `FirstToken` | first token reached the gateway | prefill is over everywhere |
   | `Finished` / `Failed` | the request is gone | release **everything** |
   | `WorkerStatus` | a worker died or came back (empty) | forget its cache and load |

   After a hot swap the router is primed with `Stored` events for every
   worker's cache, in no particular order (a chain may arrive before its
   parent).
4. **Decide** in `route`: get candidates with `eligibility::pool(..)` (or
   your own rules — the engine fails requests sent to a dead or wrong-role
   worker), pick one, record the decision immediately, return
   `explain::assign(..)` with one row per candidate whose terms add up to its
   cost, or `explain::reject_empty(..)`.
5. **Knobs**: a struct implementing `params::Knobs`; `params()` =
   `params::to_map`, `set_param()` = `params::set_checked` (see
   `least_loaded.rs`). Ranges in the spec are enforced for you.
6. **Test without the engine** (`testkit`):

   ```rust
   let h = Harness::new(aggregated(4));
   let mut r = MyRouter::new(1);
   h.init(&mut r);
   let req = request(1, &tokens(1, 320), 16);
   h.store(&mut r, WorkerId(2), &req);                   // w2 caches the prompt
   assert_eq!(assigned(&h.route(&mut r, Stage::Prefill, &req)), Some(WorkerId(2)));
   ```

   Add your kind to `ALL_KINDS` in `src/tests/mod.rs` to run it through the
   chaos driver (random lifecycles, deaths, abnormal event orders) too.

### Pitfalls

* **Leaks.** Release on `Finished` *and* `Failed`, on rejection (earlier
  stages were charged), and have an expiry for requests nobody finishes.
* **Recording late.** Charge the worker in `route`, not on an event: the
  next request may arrive before any event does.
* **Herding.** "Lowest id wins" ties, or trusting `ctx.loads` (stale by up to
  `load_report_interval_us`), send bursts to one worker.
* **Non-determinism.** No `thread_rng`, no wall clock, no decisions that
  depend on `HashMap` iteration order; use `rng::DetRng` seeded from
  `RouterConfig::seed`.
* **Panics.** Events can name unknown requests or workers, arrive twice or
  out of order; `route` may come before `init`. Use `.get()`, not `[]`.
* **Partial blocks.** `block_hashes` covers full blocks only; a 10-token
  prompt has none but still needs prefill and a KV block.
* **Dead workers' news.** KV events are delayed; a `Stored` for a worker you
  were told is dead is stale.

## Running

```
export CARGO_TARGET_DIR=target-router      # if others build in this workspace
cargo test -p lab-router
cargo run --release -p lab-router --example bench
```

Reference numbers (release build, 32 workers, 500-block prompts, 1.2 M
blocks indexed): `kv` `route()` ≈ 13 µs mean, ≈ 21 µs p99; approximate mode ≈
31 µs; `find_matches` 0.05–3 µs; indexer stores ≈ 38 M entries/s; a worker
death on the full tree ≈ 8 ms.
