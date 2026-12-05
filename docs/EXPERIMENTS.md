# Experiments

Eight guided experiments. Each one gives the commands, the numbers they
produced, and a short explanation of why.

## Before you start

**Exact output, reproducible.** Every number below was measured with the
commands shown, on the presets as they are in `scenarios/` (release build).
Runs are deterministic, so you should get exactly the same tables. If you
change a preset or a router, the numbers change too; the explanations should
still hold.

**Commands.** The commands assume you are at the repository root with the
binary built (`cargo build --release`):

```sh
alias routerlab=./target/release/routerlab
```

**Reading the tables.** A `compare` row is one router on the same workload.

- TTFT is the time to first token and ITL the time between tokens, both in
  milliseconds.
- *goodput* counts the requests per second that met the scenario's SLA.
- *SLA ok* is the same thing as a share of all requests.
- *cache hit* is the share of prompt tokens that were already in the chosen
  GPU's KV cache.

`run --series S` prints a time series in S-second buckets of the engine's
one-second samples:

- `in_flight` and `queued` are the values at the end of the bucket.
- `ttft_p95` and `itl_p95` are the worst one-second value in it.
- The last column is the mean number of sequences running on each GPU, in the
  order of the `run` summary's worker table.

Experiments 7 and 8 drive the live server through its HTTP API with `curl`
and `jq`. The dashboard can do the same by hand: the worker kill switch, the
records table and step.

---

## 1. Cache-blind vs KV-aware routing

**What it shows.** On the 12-GPU rack, KV-aware routing reuses far more cache
than round-robin, and that extra prefill capacity decides the SLA.

```sh
routerlab compare rack-prefix-heavy --routers rr,random,ll,sa,kv,kv-plus
routerlab run rack-prefix-heavy --router round-robin --series 600
routerlab run rack-prefix-heavy --router kv --series 600
```

| router | TTFT p50 | TTFT p95 | SLA ok | cache hit |
|---|---|---|---|---|
| round-robin | 301 | 2638 | 64% | 53% |
| random | 412 | 3981 | 59% | 53% |
| least-loaded | 285 | 1630 | 79% | 55% |
| session-affinity | 63 | 840 | 97% | 87% |
| kv | 163 | 889 | 95% | 74% |
| kv-plus | 58 | 659 | 98% | 89% |

Mean running sequences per GPU over the run (eight H100s, then four A100s):

- round-robin: `8 9 8 8 8 8 8 7 19 22 23 23`
- kv: `8 9 8 8 7 8 8 8 10 8 9 9`

**Why.** Every turn re-sends the whole conversation, but only the GPU that
served the previous turn has it cached.

- Round-robin still gets 53%. The popular system prompts end up cached
  everywhere, so it reuses those, but it re-prefills each session's own
  history on a new GPU 11 times out of 12.
- That extra prefill costs capacity. The slower A100s fall behind first,
  running about 20 sequences each where kv keeps every GPU near 9. Their
  queues are where round-robin's TTFT tail comes from.

The per-GPU `util` column in `run` is 94-99% for every GPU under both
routers. It only says that something was decoding, so use queues and TTFT to
judge saturation.

## 2. What the kv cost is made of

**What it shows.** Dynamo's cost has two sides, and their balance decides how
much cache kv actually uses.

```text
cost = prefill_load_scale * max(0, prefill backlog + prompt - overlap_score_credit * cached prefix)
     + KV blocks the worker would hold for decoding
```

The knobs are documented in `routerlab routers`.

```sh
routerlab compare rack-prefix-heavy --routers kv:overlap_score_credit=0,kv:overlap_score_credit=0.5,kv,kv:overlap_score_credit=2,kv:overlap_score_credit=4,kv:prefill_load_scale=0,kv:prefill_load_scale=2,kv:prefill_load_scale=4,kv:prefill_load_scale=8,kv:router_temperature=0.5,kv:use_kv_events=0,sa
```

| kv setting | TTFT p50 | TTFT p95 | SLA ok | cache hit |
|---|---|---|---|---|
| `overlap_score_credit=0` (cache ignored) | 245 | 1303 | 82% | 58% |
| `overlap_score_credit=0.5` | 187 | 1106 | 90% | 68% |
| defaults (`credit=1`, `scale=1`) | 163 | 889 | 95% | 74% |
| `overlap_score_credit=2` | 189 | 922 | 94% | 73% |
| `overlap_score_credit=4` | 210 | 987 | 93% | 71% |
| `prefill_load_scale=0` (decode memory only) | 289 | 1647 | 79% | 58% |
| `prefill_load_scale=2` | 115 | 782 | 96% | 79% |
| `prefill_load_scale=4` | 87 | 651 | 98% | 83% |
| `prefill_load_scale=8` | 71 | 602 | 99% | 87% |
| `router_temperature=0.5` | 313 | 1827 | 73% | 56% |
| `use_kv_events=0` (predicted caches) | 175 | 946 | 93% | 71% |
| *session-affinity, for reference* | 63 | 840 | 97% | 87% |

**Why.**

- **Decode memory outweighs the cache at the defaults.** The decode term
  counts every block of every running sequence. In this long-context
  workload, with about eight sequences per GPU, its swings from GPU to GPU
  are as large as what a cached history saves in prefill, so it often
  outvotes the cache. With `prefill_load_scale=0` only that term is left,
  and the hit ratio falls to that of cache-blind routing (58%). Raising the
  scale tips the balance back toward the cache. At 8, kv matches
  session-affinity's hit ratio and beats its TTFT.
- **A credit above 1 does not chase hits harder here.** It makes them
  slightly worse. Take the GPU holding a session's history and another GPU
  holding only its system prompt. With credit 2, both prefill terms often go
  negative and are clamped to 0, so the decode term alone decides.
- **Temperature and predicted caches.**
  - Sampling with temperature 0.5 throws affinity away.
  - Predicting caches from the router's own decisions
    (`use_kv_events=0`) costs only 3 points of hit ratio.

## 3. Heterogeneous cards: blocks are not seconds

**What it shows.** Three cards of very different speed (RTX 3060, 3090,
4090). Card-blind routers overload the slow card; kv-plus, which prices work
in seconds per card, gives the fast card most of it.

```sh
routerlab compare homelab-3pc --routers rr,ll,kv,kvp,kvp:card_speed_normalisation=0,kv:prefill_load_scale=4
routerlab run homelab-3pc --router round-robin --series 600     # likewise for each row
routerlab run homelab-3pc --router kv-plus
```

| router | TTFT p50 | TTFT p95 | ITL p99 | SLA ok | cache hit | running 3060 / 3090 / 4090 |
|---|---|---|---|---|---|---|
| round-robin | 94 | 1171 | 151 | 91% | 66% | 8 / 3 / 2 |
| least-loaded | 72 | 684 | 29 | 98% | 70% | 3 / 3 / 2 |
| kv | 67 | 428 | 38 | 100% | 78% | 3 / 3 / 2 |
| kv-plus | 31 | 194 | 24 | 100% | 88% | 0 / 2 / 3 |
| kv-plus `card_speed_normalisation=0` | 67 | 428 | 38 | 100% | 78% | 3 / 3 / 2 |
| kv `prefill_load_scale=4` | 58 | 272 | 38 | 100% | 84% | 4 / 3 / 2 |

**Why.**

- **Round-robin.** It gives the 3060 a third of the requests. The 3060
  prefills 4× and decodes 2.4× slower than the 4090, so it ends up holding
  four times as many sequences. Its long chunked prefills then stretch every
  decode step they share (ITL p99 151 ms).
- **kv.** It counts blocks, not seconds. It balances memory across the three
  cards, so the 3060 still takes a full share.
- **kv-plus.** It prices waiting in seconds on each card. The 4090 prefills
  four times faster than the 3060, so it is the cheapest card until the
  pause its prompts would force on the sequences already decoding there
  (`interference`) outweighs that. It served 844 requests, the 3090 420 and
  the 3060 only 33. With `card_speed_normalisation=0` it is exactly kv, so
  the whole gain comes from pricing in seconds.

Experiment 5 shows why kv-plus prices waiting rather than the answer's
decode time.

## 4. Disaggregation: where to decode

**What it shows.** In `homelab-disagg`, every request is prefilled on one PC
and its KV cache copied over 2.5 GbE to a decode PC. A decode worker that
already holds the session's history only pulls the new tokens, so where you
decode decides how much crosses the network.

```sh
routerlab compare homelab-disagg --routers rr,kv,sa,kvp,kvp:network_aware_decode=0,kvp:interference=0,kvp:decode_time_weight=1,kvp:card_speed_normalisation=0,kvp:card_speed_normalisation=0:network_aware_decode=0,kv:conditional_disagg=1,kvp:conditional_disagg=1
routerlab run homelab-disagg --router kv          # "GB KV transferred" line; likewise for each row
routerlab run homelab-disagg --router kv-plus --param card_speed_normalisation=0
```

| router | TTFT p50 | TTFT p95 | ITL p50 | SLA ok | KV moved |
|---|---|---|---|---|---|
| round-robin | 489 | 2007 | 15 | 89% | 120 GB |
| kv | 440 | 1745 | 14 | 91% | 116 GB |
| session-affinity | 326 | 1036 | 14 | 99% | 62 GB |
| kv-plus | 293 | 979 | 7.8 | 99% | 61 GB |
| kv-plus `network_aware_decode=0` | 420 | 1810 | 7.8 | 92% | 105 GB |
| kv-plus `interference=0` | 301 | 1020 | 16 | 99% | 59 GB |
| kv-plus `decode_time_weight=1` | 285 | 938 | 8.0 | 99% | 60 GB |
| kv-plus, no card speed (network-aware decode only) | 367 | 1303 | 14 | 97% | 85 GB |
| kv-plus, neither | 440 | 1745 | 14 | 91% | 116 GB |
| kv `conditional_disagg=1` | 113 | 872 | 14 | 99% | 14 GB |
| kv-plus `conditional_disagg=1` | 68 | 602 | 8.0 | 100% | 9.8 GB |

**Why.**

- **kv.** Dynamo's cost places decode by memory load alone, so a session's
  turns land on different decode PCs and pull their whole history each time.
  It moves almost as much as round-robin.
- **session-affinity.** It keeps each session on one decode PC and moves
  half the bytes.
- **kv-plus.** At the decode stage it prices the copy of the missing KV, the
  wait for a batch slot, and how much the sequences already on each decode
  card would slow this answer's steps (`interference`). Sessions mostly go
  back to the decode PC that holds their history, so it moves half the
  bytes, like session-affinity. The 5090's steps slow least per extra
  sequence, so it takes most decodes (813 of 1292), which halves ITL.
  - Without `network_aware_decode` it moves almost as much as kv, and TTFT
    suffers.
  - Without `interference`, nothing spreads decodes below the batch cap.
    Histories attract their sessions: one 3090 decoded 864 requests, the
    5090 424 and the other 3090 none, and ITL is back at 16 ms.
  - With card speed switched off, the network-aware term alone still saves
    a quarter of the bytes.
- **`decode_time_weight=1`.** It adds the answer's decode time, so every
  decode goes to the 5090. At this load that costs nothing; experiment 5
  shows what the same preference costs under bursts.
- **Conditional disaggregation.** It prefills short follow-ups on the decode
  PC itself. That skips most transfers, the biggest win of all.

## 5. Bursts: queueing, and recovery

**What it shows.** In `burst-overload`, four cards (2× RTX 3090, 2× RTX 4090)
get a 24-second burst every two minutes, at about twice what they can serve.

```sh
routerlab compare burst-overload --routers rr,ll,sa,kv,kv-plus,kvp:queue_wait=0,kvp:interference=0,kvp:decode_time_weight=1,kvp:queue_wait=0:interference=0:decode_time_weight=1
routerlab run burst-overload --router kv --series 6         # and round-robin
routerlab run burst-overload --router kv-plus               # per-GPU table; likewise with --param ...
```

| router | TTFT p50 | TTFT p95 | TTFT p99 | SLA ok | cache hit |
|---|---|---|---|---|---|
| round-robin | 71 | 5997 | 8225 | 79% | 74% |
| least-loaded | 72 | 1270 | 2310 | 93% | 74% |
| session-affinity | 37 | 668 | 1335 | 97% | 92% |
| kv | 51 | 1155 | 2867 | 94% | 82% |
| kv-plus | 37 | 905 | 1745 | 96% | 92% |
| kv-plus `queue_wait=0` | 38 | 1516 | 2867 | 90% | 92% |
| kv-plus `interference=0` | 36 | 963 | 1483 | 96% | 88% |
| kv-plus `decode_time_weight=1` | 40 | 1778 | 2408 | 88% | 91% |
| kv-plus, decode time and neither waiting term | 65 | 5014 | 6586 | 69% | 86% |

One seed can mislead when rows are this close. SLA ok averaged over ten
seeds (`--seed` 1-9 and the preset's own):

| kv | kv-plus | kv-plus `queue_wait=0` | kv-plus `interference=0` | kv-plus `decode_time_weight=1` | session-affinity |
|---|---|---|---|---|---|
| 89.1% | 92.2% | 87.2% | 88.7% | 84.2% | 93.3% |

The first burst, read from the 6-second series. New sessions arrive at the
burst rate from about 96 s to 120 s.

| | kv | round-robin |
|---|---|---|
| queued > 0 | 108-126 s | 108-162 s |
| worst one-second TTFT p95 | 4.9 s | 10.3 s |
| TTFT p95 back under 500 ms | 138 s | 174 s |
| ITL p95 during the burst | 31-52 ms (16 calm) | 38-146 ms (17 calm) |

**Why.**

- **The batch fills, then requests queue.** During a burst every batch
  reaches its cap of 24 sequences, and new requests wait for a slot. TTFT
  explodes while ITL only grows by the cost of bigger batches.
- **Round-robin recovers slowly.** It gives the slower 3090s the same share
  as the 4090s, so their queues take about a minute to drain. kv recovers in
  about 20 seconds.
- **kv-plus needs both of its waiting terms.**
  - `queue_wait`: once the router has 24 requests in flight on a card, the
    next one waits for a slot, and kv-plus adds that wait to the card's cost.
    Without it, a full 4090 still looks cheap and requests queue there while
    a 3090 has free slots.
  - `interference`: a prompt's uncached prefill pauses every sequence
    decoding on that card. Pricing that pause keeps new sessions off busy
    cards and lets follow-up turns stay with their cache. The 3090s then
    carry sessions before the burst, so their caches are warm when it comes.
    The 4090s served 1858 and 1740 requests, the 3090s 860 and 863.
- **Counting the answer's decode time hurts.** `decode_time_weight=1` makes
  a fast card worth queueing for: seconds of decode time saved outweigh
  the wait. That minimises end-to-end time, but the SLA counts time to first
  token. Add `queue_wait=0` and `interference=0` (roughly how kv-plus was
  first written) and the 4090s served 2327 and 2275 requests, the 3090s only
  357 and 350, at about 44% utilisation.
- **session-affinity is still slightly ahead on average,** with the same
  cache hit. The difference is at the start of each burst. kv-plus has given
  the 4090s twice as many sessions, so they fill first. At 114 s the series
  shows `16 18 24 24` running and 9 queued: moving a queued follow-up would
  mean re-prefilling its history on a busy 3090. session-affinity's even
  split fills all four cards together (`22 22 22 22`, none queued).

## 6. Finding the knee

**What it shows.** Replace the bursts with steady traffic and raise the rate
until each router breaks.

```sh
d=$(mktemp -d)
for rate in 3 4 5 6; do
  sed "s/^arrival = .*/arrival = { kind = \"poisson\", rate = $rate }/" scenarios/burst-overload.toml > $d/steady-$rate.toml
  echo "--- $rate sessions/s"; routerlab compare $d/steady-$rate.toml --routers rr,kv,kvp | tail -n 3
done
```

| new sessions/s | round-robin TTFT p95 / SLA | kv TTFT p95 / SLA | kv-plus TTFT p95 / SLA |
|---|---|---|---|
| 3 | 194 ms / 100% | 151 ms / 100% | 64 ms / 100% |
| 4 | 1188 ms / 93% | 159 ms / 100% | 68 ms / 100% |
| 5 | 61 s / 54% | 383 ms / 99% | 185 ms / 100% |
| 6 | 146 s / 52% | 10 s / 20% | 1237 ms / 91% |

**Why.**

- **Latency stays flat, then falls off a cliff.** Below capacity, queues stay
  empty and latency barely moves. Past it, the backlog grows for as long as
  the overload lasts.
- **Better routing moves the cliff.** Cache reuse frees prefill time and
  matching load to card speed keeps the slow cards from saturating first.
  That lifts this cluster's limit from about 4 sessions/s (round-robin) to
  about 5 (kv) and about 6 (kv-plus), with the same hardware.
- **kv-plus lasts longest** because it keeps the highest hit ratio (92%
  against kv's 81%) and, once a card's batch is full, weighs the wait for a
  slot against moving elsewhere. At 7 sessions/s every router collapses.

## 7. The vision encoder's cache (VLM)

**What it shows.** In `vlm-epd`, image requests go through a separate encode
worker (two RTX 3060s), which keeps an LRU cache of image embeddings. Every
turn of an image conversation re-sends its images.

```sh
routerlab compare vlm-epd --routers rr,ll,sa,kv,kv-plus,kv:embedding_cache_images=128
```

| router | TTFT p50 | TTFT p95 | SLA ok | cache hit |
|---|---|---|---|---|
| round-robin | 189 | 627 | 84% | 48% |
| least-loaded | 171 | 602 | 87% | 48% |
| session-affinity | 76 | 537 | 92% | 65% |
| kv | 97 | 528 | 92% | 61% |
| kv-plus | 88 | 528 | 92% | 61% |
| kv `embedding_cache_images=128` | 98 | 537 | 91% | 61% |

To see the encoder side, run each router on the live server, step it to the
end and inspect the last 2000 requests. Save this as `vlm.sh`, start
`routerlab serve` in another terminal, then run `bash vlm.sh round-robin`,
`bash vlm.sh kv` and `bash vlm.sh session-affinity`:

```bash
#!/bin/bash
# usage: vlm.sh <router> -- runs vlm-epd to the end, then looks at the last 2000 requests.
H=http://127.0.0.1:7900
post() { curl -s -X POST -H 'content-type: application/json' -d "$2" "$H$1" > /dev/null; }
post /api/sim/start "{\"scenario_id\":\"vlm-epd\",\"router\":{\"kind\":\"$1\"},\"paused\":true}"
post /api/sim/control '{"action":"step","sim_ms":700000}'
curl -s "$H/api/sim/records?limit=2000" | jq -r --arg r "$1" '
  [.[] | select(.status == "completed" and .images > 0)] as $img
  | ($img | map(select(.turn > 1))) as $later
  | ($img | map(select(.turn == 1))) as $first
  | def mean(f): (map(f) | add) / length;
    "\($r): follow-up image turns \($later | length), encode skipped (embedding cache hit) on \($later | map(select(.timeline.encode_start_us == .timeline.encode_end_us)) | length * 100 / ($later | length) | floor)%, their mean TTFT \($later | mean(.ttft_us) / 1000 | floor) ms; first turns: mean TTFT \($first | mean(.ttft_us) / 1000 | floor) ms, \($first | map(select(.ttft_us > 500000)) | length * 100 / ($first | length) | floor)% over 500 ms"'
```

```
round-robin: follow-up image turns 710, encode skipped (embedding cache hit) on 54%, their mean TTFT 284 ms; first turns: mean TTFT 461 ms, 48% over 500 ms
kv: follow-up image turns 709, encode skipped (embedding cache hit) on 92%, their mean TTFT 143 ms; first turns: mean TTFT 401 ms, 38% over 500 ms
session-affinity: follow-up image turns 709, encode skipped (embedding cache hit) on 98%, their mean TTFT 109 ms; first turns: mean TTFT 398 ms, 37% over 500 ms
```

**Why.**

- **Follow-up turns.** Sending a session back to the encoder that saw its
  images makes encoding free. With two encoders, round-robin gets there about
  half the time by luck. kv almost always gets there: it predicts each
  encoder's cache from where it sent each image, and also weighs encoder
  load. session-affinity gets there every time but once in a hundred.
- **The router's guess of the cache size.** The router cannot read the
  engine's settings, so it assumes each encoder keeps the last 256 images
  (the engine default; this preset sets 128). Telling it with
  `embedding_cache_images=128` makes no consistent difference here: within
  one point of SLA ok over four seeds. Sessions come back to their encoder
  long before 128 other images have pushed theirs out.
- **First turns.** They bring new images and pay for encoding, the 7 MB
  embedding transfer and prefill, whatever the router. They are why even the
  best policy misses the 500 ms TTFT target for about 8% of requests.

## 8. Killing the fast card

**What it shows.** In `homelab-disagg`, kv-plus with `decode_time_weight=1`
runs every decode on the RTX 5090 (worker 4; experiment 4). At its default it
gives the 5090 most decodes, not all. What happens when the 5090 dies
mid-run?

Save this as `kill.sh`. With `routerlab serve` running, run
`bash kill.sh homelab-disagg kv-plus 4 '{"decode_time_weight":1}'`,
`bash kill.sh homelab-disagg kv-plus 4` and
`bash kill.sh homelab-disagg session-affinity 4`:

```bash
#!/bin/bash
# usage: kill.sh <scenario> <router> <worker> [router params as JSON] -- kills <worker>
# at 300 s, looks at arrivals in the 2 minutes before and after. Needs `routerlab serve` on :7900.
H=http://127.0.0.1:7900
post() { curl -s -X POST -H 'content-type: application/json' -d "$2" "$H$1" > /dev/null; }
post /api/sim/start "{\"scenario_id\":\"$1\",\"router\":{\"kind\":\"$2\",\"params\":${4:-{\}}},\"paused\":true}"
post /api/sim/control '{"action":"step","sim_ms":300000}'
post /api/sim/command "{\"type\":\"set_worker_alive\",\"worker\":$3,\"alive\":false}"
post /api/sim/control '{"action":"step","sim_ms":180000}'
curl -s "$H/api/sim/records?limit=2000" | jq -r --arg r "$2" '
  def pct(p): sort | .[((length - 1) * p | floor)];
  def window(a; b): [.[] | select(.timeline.arrival_us >= a * 1e6 and .timeline.arrival_us < b * 1e6)];
  def stats(name):
    (map(select(.status == "completed"))) as $ok
    | "\($r) \(name): \(length) done, SLA ok \((map(select(.sla_ok)) | length) * 100 / length | floor)%, hit \(($ok | map(.cached_tokens) | add) * 100 / ($ok | map(.prompt_tokens) | add) | floor)%, TTFT p50/p95 \($ok | map(.ttft_us / 1000) | pct(0.5) | floor)/\($ok | map(.ttft_us / 1000) | pct(0.95) | floor) ms, ITL mean p50 \($ok | map(.itl_mean_us // 0 | . / 1000) | pct(0.5) * 10 | floor / 10) ms, KV moved \(($ok | map(.kv_transfer_bytes) | add) / 1e9 * 10 | floor / 10) GB";
  (map(select(.status != "completed")) | group_by(.error) | map("\($r) not completed: \(length) x \(.[0].status): \(.[0].error)") | .[]),
  (window(180; 300) | map(select(.status == "completed")) | stats("before [180,300) s")),
  (window(300; 420) | map(select(.status == "completed")) | stats("after  [300,420) s"))'
```

`kv-plus` with `decode_time_weight=1`, then at its default, then
`session-affinity`:

```
kv-plus not completed: 6 x failed: worker w4 (pc-5/gpu0) failed
kv-plus before [180,300) s: 259 done, SLA ok 100%, hit 67%, TTFT p50/p95 215/921 ms, ITL mean p50 8 ms, KV moved 11.6 GB
kv-plus after  [300,420) s: 252 done, SLA ok 96%, hit 66%, TTFT p50/p95 398/1284 ms, ITL mean p50 16.3 ms, KV moved 17.1 GB
kv-plus not completed: 4 x failed: worker w4 (pc-5/gpu0) failed
kv-plus before [180,300) s: 259 done, SLA ok 99%, hit 67%, TTFT p50/p95 238/956 ms, ITL mean p50 7.8 ms, KV moved 12 GB
kv-plus after  [300,420) s: 265 done, SLA ok 98%, hit 67%, TTFT p50/p95 331/1112 ms, ITL mean p50 16.5 ms, KV moved 14.4 GB
session-affinity not completed: 3 x failed: worker w4 (pc-5/gpu0) failed
session-affinity before [180,300) s: 261 done, SLA ok 100%, hit 67%, TTFT p50/p95 237/948 ms, ITL mean p50 14.3 ms, KV moved 11.9 GB
session-affinity after  [300,420) s: 260 done, SLA ok 98%, hit 68%, TTFT p50/p95 362/1119 ms, ITL mean p50 16.5 ms, KV moved 14.1 GB
```

**Why.**

- **What fails.** The requests in flight on the 5090 fail with it: 6 under
  kv-plus with `decode_time_weight=1`, which had put everything there, 4
  under default kv-plus and 3 under session-affinity. The routers hear
  about the death and stop choosing the card.
- **Concentration costs most.** With `decode_time_weight=1`, decode moves to
  the 3090s and ITL doubles. The bytes moved rise by almost half, because
  every session's history was cached on the dead card and has to be pulled
  in full once more. That is also why TTFT p50 nearly doubles and SLA ok
  drops to 96%.
- **Spread placements notice less.** Default kv-plus loses its ITL advantage
  (only the 3090s are left), but its bytes moved rise by a fifth, like
  session-affinity's, and SLA ok only drops to 98%.

---

## Effects that did not show up

These are things the scenarios or the router docs led us to expect, which
the measurements did not confirm.

- **"Pricing work in seconds makes kv a better kv."** Not by itself.
  kv-plus was first written to price the answer's decode time, with no
  notion of the batch cap; `kvp:decode_time_weight=1:queue_wait=0:interference=0`
  still behaves that way. On `burst-overload` that meets the SLA for 69% of
  requests against kv's 94% (experiment 5). Pricing *waiting* instead fixed
  it. Mean SLA ok over ten seeds (`--seed` 1-9 and the preset's own), at
  the defaults:

  | preset | kv | kv-plus | session-affinity |
  |---|---|---|---|
  | homelab-3pc | 99.3% | 100.0% | 99.8% |
  | homelab-disagg | 88.4% | 98.7% | 98.9% |
  | rack-prefix-heavy | 95.2% | 98.4% | 97.2% |
  | vlm-epd | 90.8% | 91.2% | 91.0% |
  | burst-overload | 89.1% | 92.2% | 93.3% |
  | steady-chat | 100.0% | 100.0% | 100.0% |

  kv-plus is ahead of kv on every preset and every one of those seeds, but
  not ahead of session-affinity under bursts or in the disaggregated preset.
- **"An `overlap_score_credit` above 1 chases cache hits."** The knob's
  description used to say so. On the rack the hit ratio went from 74% to 73%
  to 71% for credit 1, 2 and 4, and TTFT got worse (experiment 2). The
  `max(0, ...)` clamp takes away the difference between partial and full
  cache hits, and a large credit also cancels the prefill already queued on
  a worker. The description now says this.
- **"kv reuses cache best."** In every preset, session-affinity has a higher
  cache-hit ratio than kv at its defaults:

  | preset | session-affinity | kv |
  |---|---|---|
  | rack | 87% | 74% |
  | homelab-3pc | 87% | 78% |
  | burst | 92% | 82% |
  | vlm | 65% | 61% |
  | disagg | 67% | 66% |
  | steady-chat | 93% | 82% |

  kv trades cache hits for decode-memory balance; `prefill_load_scale` buys
  them back (experiment 2).
- **"Losing the fast card hurts round-robin."** We ran
  `bash kill.sh homelab-3pc round-robin 2`, which kills the 4090 at 300 s.
  The next two minutes did not look worse: SLA ok went from 84% to 86% and
  TTFT p95 from 2.0 s to 1.4 s. Only the median ITL got worse, from 15.9 to
  19.3 ms. But the window after the kill happened to see fewer requests
  (220 against 271), and round-robin's tail there comes from overload
  episodes on the 3060. Two-minute windows are too short to separate the
  two, so we draw no conclusion.
- **GPU utilisation as a load signal.** Every GPU on the rack reports 94-99%
  `util` under both round-robin and kv, although one of them overloads the
  A100s and the other does not. `util` counts time with anything to do, so
  read queues and TTFT instead (experiment 1).
