// Glossary of LLM-serving terms as routerlab models them. Definitions follow
// docs/ARCHITECTURE.md (§2 vocabulary, §3 lifecycle, §4 engine model, §4.8
// metrics, §5 routers) so that what the dashboard says matches what the
// simulator does.

export interface GlossaryEntry {
  id: string;
  term: string;
  /** One line, shown in hover help. */
  short: string;
  /** Longer explanation (paragraphs). */
  body?: string[];
  /** Formula or rule, shown in a code style. */
  formula?: string;
  see?: string[];
  group: 'Latency & metrics' | 'Inference engine' | 'KV cache' | 'Deployment' | 'Routing' | 'Simulation';
}

export const GLOSSARY: GlossaryEntry[] = [
  // ---------------------------------------------------------------- metrics
  {
    id: 'ttft',
    term: 'TTFT — time to first token',
    group: 'Latency & metrics',
    short: 'Time from a request arriving at the gateway until its first output token reaches the gateway.',
    formula: 'TTFT = first token at gateway − arrival at gateway',
    body: [
      'Everything before the first token counts: queueing, image encoding, prefill, a KV transfer in disaggregated serving, and network latency.',
      'Prefill work dominates it, so cached prompt prefixes (less to prefill) and short queues lower it. It is what a chat user feels as "how long until it starts typing".',
    ],
    see: ['prefill', 'kv-aware-routing', 'sla'],
  },
  {
    id: 'itl',
    term: 'ITL — inter-token latency',
    group: 'Latency & metrics',
    short: 'Gap between consecutive output tokens of one request, measured at the gateway.',
    formula: 'ITL = time of token k+1 − time of token k (at the gateway)',
    body: [
      'Set by the decode engine step time: every decoding sequence gets one token per step, so a step that also prefills a long prompt (aggregated worker) stretches every sequence\'s ITL — the interference that motivates disaggregation.',
      'The SLA check uses the request\'s mean ITL.',
    ],
    see: ['decode', 'continuous-batching', 'disaggregated'],
  },
  {
    id: 'e2e',
    term: 'E2E latency',
    group: 'Latency & metrics',
    short: 'End-to-end latency: last token at the gateway − arrival.',
    formula: 'E2E = last token at gateway − arrival at gateway',
  },
  {
    id: 'percentile',
    term: 'p50 / p95 / p99',
    group: 'Latency & metrics',
    short: 'Percentiles: p95 is the value 95% of samples are at or below. p50 is the median.',
    body: [
      'Each metrics point summarises the samples of one sample interval (1 s of simulated time by default). The headline tiles average the per-interval percentiles over the last 10 s, weighted by sample count — an approximation; the run summary has exact whole-run percentiles.',
    ],
  },
  {
    id: 'throughput',
    term: 'Output tokens/s',
    group: 'Latency & metrics',
    short: 'Output tokens generated per second of simulated time, summed over all workers.',
    body: ['Prefill tokens/s counts prompt tokens actually computed (cached tokens are not computed and do not count).'],
  },
  {
    id: 'requests-per-s',
    term: 'Requests/s',
    group: 'Latency & metrics',
    short: 'Completed requests per second of simulated time.',
  },
  {
    id: 'cache-hit',
    term: 'Cache hit ratio',
    group: 'Latency & metrics',
    short: 'Cached prompt tokens / prompt tokens — the share of prompt work skipped thanks to the KV cache.',
    formula: 'cache hit ratio = cached prompt tokens / prompt tokens',
    body: ['Per metrics point it covers requests whose prefill was admitted in the interval.'],
    see: ['kv-cache', 'overlap'],
  },
  {
    id: 'sla',
    term: 'SLA ok',
    group: 'Latency & metrics',
    short: 'A completed request meets the SLA if TTFT ≤ sla.ttft_ms and its mean ITL ≤ sla.itl_ms.',
    formula: 'SLA ok = ttft <= sla.ttft_ms  and  mean ITL <= sla.itl_ms',
    body: ['The targets come from the scenario and are drawn as reference lines on the latency charts.'],
    see: ['goodput'],
  },
  {
    id: 'goodput',
    term: 'Goodput',
    group: 'Latency & metrics',
    short: 'SLA-ok completions per second: throughput that actually met the latency targets.',
    formula: 'goodput = SLA-ok completions / second',
    body: ['A router can raise raw throughput while lowering goodput (e.g. by queueing requests until they miss TTFT). Goodput is the fairer score.'],
  },
  {
    id: 'in-flight',
    term: 'In flight / queued',
    group: 'Latency & metrics',
    short: 'In flight: arrived and not yet finished. Queued: waiting in some worker\'s queue for admission.',
  },
  {
    id: 'utilisation',
    term: 'Utilisation',
    group: 'Latency & metrics',
    short: 'Fraction of the last sample interval the GPU spent executing engine steps — busy time, not how full it is.',
    body: [
      'Under continuous batching a worker with even one sequence in its batch steps back to back, so any loaded card reads ~95–100% under every router. It is not a saturation signal: use batch fill (sequences in batch ÷ max batch size), queue length, KV use and latency instead.',
    ],
  },
  {
    id: 'batch-fill',
    term: 'Batch fill',
    group: 'Latency & metrics',
    short: 'Sequences in a worker\'s running batch ÷ its max_batch_size. The left-edge strip of each card tile.',
    body: [
      'A card is saturated when its batch is full (or its KV memory is) and requests queue behind it — the strip turns orange while anything is queued. Batch fill distinguishes a lightly loaded card from a full one, which utilisation cannot.',
      'Prefill-only workers hold a sequence only while prefilling (and until its KV has been handed off); encode workers show busy or idle.',
    ],
    see: ['utilisation', 'continuous-batching', 'queue'],
  },

  // ---------------------------------------------------------------- engine
  {
    id: 'prefill',
    term: 'Prefill',
    group: 'Inference engine',
    short: 'Processing the whole prompt in one parallel pass to build its KV cache. Cost grows with the number of new (uncached) prompt tokens.',
    formula: 'prefill_us = prefill_tokens × 1e6 × compute_scale / gpu.prefill_tps',
    body: ['Determines TTFT. A sequence whose prefill completes in a step emits its first token at the end of that same step.'],
    see: ['ttft', 'chunked-prefill', 'kv-cache'],
  },
  {
    id: 'decode',
    term: 'Decode',
    group: 'Inference engine',
    short: 'Generating output tokens one per engine step, for all sequences in the batch at once.',
    formula: 'decode_us = 1e6 × compute_scale / gpu.decode_tps × (1 + decode_batch_slope × (decode_seqs − 1))',
    body: ['Determines ITL. A bigger batch makes each step a little slower but produces more tokens per step in total.'],
    see: ['itl', 'continuous-batching'],
  },
  {
    id: 'continuous-batching',
    term: 'Continuous batching',
    group: 'Inference engine',
    short: 'Sequences join and leave the running batch at every engine step instead of waiting for a whole batch to finish.',
    body: [
      'A worker alternates steps. At each step boundary it admits requests from the head of its FIFO queue while there is a batch slot (max_batch_size) and KV memory; if the head does not fit, everything behind it waits too (head-of-line blocking).',
      'Batch occupancy on a card tile shows its sequences by state: prefilling, awaiting KV (transfer in flight) and decoding.',
    ],
    see: ['queue', 'batch-fill'],
  },
  {
    id: 'chunked-prefill',
    term: 'Chunked prefill',
    group: 'Inference engine',
    short: 'Prefilling sequences share at most max_prefill_tokens_per_step prompt tokens per step, in admission order.',
    body: ['A long prompt therefore spreads over several steps, sharing each with the decoding sequences.'],
  },
  {
    id: 'step',
    term: 'Engine step',
    group: 'Inference engine',
    short: 'One forward pass: it prefills some prompt tokens and decodes one token for each decoding sequence.',
    formula: 'step_us = step_overhead_us + prefill_us + decode_us',
  },
  {
    id: 'queue',
    term: 'Queue & admission',
    group: 'Inference engine',
    short: 'Requests wait in a worker\'s FIFO queue until a batch slot and enough KV memory are free.',
    body: ['A request that could never fit in the worker\'s KV memory fails.'],
  },
  {
    id: 'worker',
    term: 'Worker',
    group: 'Deployment',
    short: 'One inference engine on one GPU card. Roles: encode, prefill, decode, aggregated.',
    see: ['aggregated', 'disaggregated', 'epd'],
  },

  // -------------------------------------------------------------- KV cache
  {
    id: 'kv-cache',
    term: 'KV cache',
    group: 'KV cache',
    short: 'The attention keys and values computed for every prompt and output token; reusing it skips prefill work.',
    formula: 'kv_capacity_blocks = floor((vram_gb − weights_gb − overhead_gb) × 1e9 / (kv_bytes_per_token × kv_block_size))',
    body: [
      'Each worker has a pool of KV blocks. Blocks used by running sequences are pinned (active). When a sequence ends its blocks stay as cached blocks that a later request with the same prefix can reuse; cached blocks are evicted least-recently-used when space is needed.',
      'On a card tile the KV bar shows pinned (active), cached and free blocks.',
    ],
    see: ['kv-block', 'overlap', 'cache-hit'],
  },
  {
    id: 'kv-block',
    term: 'KV block',
    group: 'KV cache',
    short: 'kv_block_size tokens of KV cache — the unit the cache is managed, hashed and shared in.',
    body: [
      'A block\'s sequence hash covers its tokens and everything before them, so two prompts share their first k hashes exactly when they share their first k blocks of tokens. A trailing partial block is not hashed (it cannot be shared until it fills up).',
    ],
    see: ['overlap'],
  },
  {
    id: 'overlap',
    term: 'Overlap',
    group: 'KV cache',
    short: 'How many leading blocks of the prompt a worker already caches (according to the router\'s KV index).',
    body: [
      'Those blocks need no prefill on that worker. A KV-aware router credits overlap against the worker\'s prefill load. The router\'s view comes from KV events, which arrive kv_event_delay_us after the change, so it can be slightly stale.',
    ],
    see: ['kv-aware-routing', 'kv-events'],
  },
  {
    id: 'cached-tokens',
    term: 'Cached tokens',
    group: 'KV cache',
    short: 'Prompt tokens served from the prefill worker\'s KV cache (longest cached prefix, whole blocks). At least one token is always computed.',
  },
  {
    id: 'kv-events',
    term: 'KV events',
    group: 'KV cache',
    short: 'Stored / Removed / Cleared notifications a worker publishes when blocks enter or leave its cache; the router builds its index from them.',
    body: ['With use_kv_events = 0 the router instead predicts cache contents from its own decisions, expiring them after ttl_secs.'],
  },

  // ------------------------------------------------------------ deployment
  {
    id: 'aggregated',
    term: 'Aggregated serving',
    group: 'Deployment',
    short: 'Classic single engine: prefill and decode of a request on the same card.',
    body: ['Simple and no KV transfer, but a long prefill stretches the step of every decoding sequence on that card (ITL spikes).'],
  },
  {
    id: 'disaggregated',
    term: 'Disaggregated serving',
    group: 'Deployment',
    short: 'Separate prefill and decode workers; the KV cache is copied prefill → decode over the network (Dynamo: NIXL).',
    body: [
      'When prefill ends the router is asked for a decode worker. Once the request is admitted there, the KV blocks that worker lacks are transferred while the sequence holds its batch slot ("awaiting KV"). The prefill worker keeps its blocks pinned until the transfer ends, then keeps them as cache.',
    ],
    formula: 'KV bytes = missing_tokens × kv_bytes_per_token',
    see: ['kv-transfer'],
  },
  {
    id: 'epd',
    term: 'E/P/D',
    group: 'Deployment',
    short: 'Encode → prefill → decode pipeline for vision-language (VLM) requests.',
    body: [
      'Images upload gateway → encode worker; the encoder runs jobs FIFO, one at a time, taking uncached_images / encode_ips seconds (images in its LRU embedding cache are free). Embeddings then travel to the prefill worker. Without encode workers, the prefill worker encodes inline and the encode time is added to the request\'s first prefill step.',
    ],
  },
  {
    id: 'kv-transfer',
    term: 'Bulk transfer',
    group: 'Deployment',
    short: 'Images, embeddings or KV moving between nodes. Duration = path latency + bytes × 8 / effective bandwidth.',
    formula: 'effective_bw = min over path links of bandwidth / (1 + transfers already active on that link)',
    body: ['Evaluated when the transfer starts. Transfers inside one host use the intra-node bandwidth and latency.'],
  },
  {
    id: 'gateway',
    term: 'Gateway',
    group: 'Deployment',
    short: 'The node hosting the frontend and the router. All requests enter and all tokens leave through it.',
  },
  {
    id: 'link',
    term: 'Link',
    group: 'Deployment',
    short: 'Undirected network connection with a bandwidth (Gb/s) and a one-way latency. Paths are shortest by latency.',
    body: ['Control and token messages pay path latency only; bulk transfers also pay bytes / bandwidth.'],
  },

  // ---------------------------------------------------------------- routing
  {
    id: 'kv-aware-routing',
    term: 'KV-aware routing',
    group: 'Routing',
    short: 'Send a request to the worker that already caches the longest prefix of it (less prefill), balanced against that worker\'s load.',
    see: ['cost-function', 'overlap'],
  },
  {
    id: 'cost-function',
    term: 'KV cost function (Dynamo)',
    group: 'Routing',
    short: 'kv router, per candidate worker: prefill blocks still owed minus credited overlap, plus decode blocks, plus a per-request weight. Lowest cost wins.',
    formula: [
      'raw_prefill_blocks      = active_prefill_blocks + incoming_prompt_blocks',
      'adjusted_prefill_blocks = max(0, raw_prefill_blocks − overlap_score_credit × overlap_blocks)',
      'potential_decode_blocks = active_decode_blocks + incoming_active_blocks',
      'active_request_blocks   = decode_active_request_weight × active_requests',
      'cost = prefill_load_scale × adjusted_prefill_blocks + potential_decode_blocks + active_request_blocks',
    ].join('\n'),
    body: [
      'Active blocks come from the router\'s own ledger of what it sent where: prefill blocks are charged from routing until the first token, decode blocks until the request finishes.',
      'Disaggregated: the prefill stage scores prefill workers with the prefill term only; the decode stage uses overlap_score_credit = 0 and no prefill term.',
      'With router_temperature > 0 the router samples by softmax over normalised costs instead of always taking the minimum.',
      'In the decision view each piece is a named term that adds up to the cost: overlap_credit is negative (the cached prefix is subtracted) and prefill_clamp adds back whatever the max(0, …) cut off. incoming_prompt_blocks is the prompt length in blocks (tokens ÷ block size, fractional).',
      'kv-plus states every term in estimated seconds on that card (prefill at its prefill_tps, decode at its decode_tps in the batch it would join, plus kv_transfer_s for the decode stage), so slower cards cost more for the same work.',
      'Encode stage (both kv routers): images still to encode on the worker + this request\'s images − those it recently encoded (its embedding cache).',
    ],
  },
  {
    id: 'route-stage',
    term: 'Routing stage',
    group: 'Routing',
    short: 'A request is routed up to three times: Encode (VLM only), Prefill, and Decode (only when the prefill worker cannot decode).',
  },
  {
    id: 'routers',
    term: 'Router policies',
    group: 'Routing',
    short: 'round-robin, random, least-loaded, p2c, session-affinity, kv (Dynamo), kv-plus, template.',
    body: [
      'round-robin: rotate through eligible workers (Dynamo\'s default). random: uniform. least-loaded: fewest requests the router has in flight on the worker. p2c: sample two, keep the less loaded. session-affinity: stick a session to its first worker. kv: Dynamo\'s KV cost function. kv-plus: kv in estimated seconds per card, with card-speed normalisation and network-aware decode placement. template: the starting point for writing your own router (picks the first eligible worker).',
      'Every policy except template also has conditional_disagg: when on, short prompts (below the effective-ISL threshold) skip the prefill workers and are prefilled on the decode worker.',
    ],
  },
  {
    id: 'rejected',
    term: 'Rejected / failed',
    group: 'Routing',
    short: 'Rejected: the router shed the request. Failed: it died — dead worker, invalid routing decision, or it can never fit in KV memory.',
  },

  // ------------------------------------------------------------- simulation
  {
    id: 'sim-time',
    term: 'Simulated time',
    group: 'Simulation',
    short: 'Every time axis and every *_us value is simulated microseconds since the run started, not wall-clock time.',
    body: ['Speed is simulated seconds per real second; "max" runs flat out and the achieved speed is shown next to the clock.'],
  },
  {
    id: 'session',
    term: 'Session / turn',
    group: 'Simulation',
    short: 'A session is a conversation; each turn is one request whose prompt re-sends the whole history — a growing shared prefix.',
    body: ['The next turn is sent think_time after the previous answer finished. A failed or rejected turn ends the session.'],
  },
  {
    id: 'arrival-scale',
    term: 'Arrival scale',
    group: 'Simulation',
    short: 'Live multiplier on the scenario\'s session arrival rate (sessions per second).',
  },
  {
    id: 'load-report',
    term: 'Load report',
    group: 'Simulation',
    short: 'Every load_report_interval_us each worker publishes its load; the router only sees the last published values (stale by up to one interval).',
  },
];

export const GLOSSARY_BY_ID = new Map(GLOSSARY.map((g) => [g.id, g]));
