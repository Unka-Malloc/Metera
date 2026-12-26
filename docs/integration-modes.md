# Integration modes

There is no sidecar: the crates are embedded in the host process. Provider
acquisition, credentials, retries and account custody stay in the host. The
detectors validate and bind what the host acquired; `agent-statistics` owns the
usage journal, aggregation and retained reports.

## SDK — embed the crates

```toml
[dependencies]
token-usage-detector = "0.3"   # records → bound usage observations
balance-detector = "0.3"       # provider responses → bound balance facts
agent-statistics = "0.4"       # usage journal, aggregation and retained reports
```

`agent-statistics` 0.4.0 is the first release with the measured-transport,
trace-attribution and open-label-dimension API described below; the 0.3.0
crate on crates.io predates it. `acop-usage-source` 0.2.0 adds the resumable
`ReadCheckpoint`, and `collection-store` 0.2.0 adds the keyed
`write_collection_upserting_items` that `agent-statistics` 0.4.0 consumes, so
both also need releases. `metera-sdk` 0.2.0 is a feature release: it adds
the `attribution`, `dimensions` and `window` host surface, so the published
0.1.0 content cannot absorb it. A published version is immutable, so publish
each requirement before the crate that names it:

1. `token-usage-detector` 0.3.0
2. `metera-sdk` 0.2.0
3. `acop-usage-source` 0.2.0
4. `collection-store` 0.2.0
5. `balance-detector` 0.3.0
6. `agent-statistics` 0.4.0

`metera-sdk` 0.2.0 names `token-usage-detector` 0.3.0; `acop-usage-source`
0.2.0 names `metera-sdk` 0.2.0 and `token-usage-detector` 0.3.0;
`balance-detector` 0.3.0 names `token-usage-detector` 0.3.0; and
`agent-statistics` 0.4.0 names all four, so the numbered order resolves every
requirement from crates.io without patching.

`collection-store` is the storage primitive underneath `agent-statistics`; depend
on it directly only when the host also needs bounded collection documents.

`token-usage-detector::agent::{TokenUsage, from_aliases, from_opencode_tokens}`
provides raw Agent counters, alias parsing and nested OpenCode token mapping
without depending on `agent-statistics`, Acativa or SQLite. A4AA transports
acquire and forward the counters; protocol acquisition, framing and quota-error
classification remain in A4AA.
`TokenUsage` is not a `BoundObservation`: the host must map the counters into
usage observations and bind them through the existing `SourceBinding` before
accounting. Source identity, epoch, scope and measurement authority stay with
the host.

### Statistics host and scanning

Install the product answers once at process start, then call `scan` and
`report`. `scan` reads each supported agent through the host's
`summarize_agent_history` answer, settles the readings into the base usage
journal composed by `source_host`, and persists the retained report.
`report` returns the retained reports plus the current ledger projection.

```rust
use agent_statistics::registry::EmptyModelRegistry;
use agent_statistics::{StatisticsHost, install_host, report, scan};
use serde_json::json;
use std::sync::Arc;

fn statistics(state_root: &str) -> Result<(), Box<dyn std::error::Error>> {
    install_host(StatisticsHost {
        supported_agents: || Vec::new(), // the host's AgentDef catalog
        summarize_agent_history: |_def, _params, _window, _warnings| {
            // The host's reader for this agent: Result<HistoryUsageSummary>.
            unimplemented!("host history reader")
        },
        target_status: |_params, _warnings| Default::default(),
        model_registry_snapshot: |_state_root| Arc::new(EmptyModelRegistry),
    })
    .expect("the host installs once per process");

    let params = json!({"stateRoot": state_root, "days": 30});
    let _measured = scan(&params)?; // measures, settles into the journal, retains the report
    let _retained = report(&params)?; // reads retained reports and the ledger projection
    Ok(())
}
```

`scan` composes the journal itself, so a host that only uses the native history
readers does not open it separately. A journal that cannot be opened is reported
as a warning on the scan and as `available: false` on the report; it never
invents an empty ledger.

### Usage delivered by a source host

Pushed batches, pulled pages and resumed cursors settle through the same
journal. Compose the host, issue the admission, then deliver on it:

```rust
use agent_statistics::journal::SettlementEligibility;
use agent_statistics::source_host;
use serde_json::json;
use token_usage_detector::SourceBinding;
use token_usage_detector::collection::PublishBatch;

fn deliver(state_root: &str, batch: &PublishBatch) -> Result<(), Box<dyn std::error::Error>> {
    let params = json!({"stateRoot": state_root});
    source_host::install(&params)?;
    let journal = source_host::source_host(&params)?;
    let mut journal = journal.lock().expect("journal lock");

    let admission = journal.admit_source(
        SourceBinding::new(
            "source:example.analytics#1",
            "example.analytics",
            "instance-1",
            1,
            "epoch-1",
            ["scope-1"],
        )?,
        SettlementEligibility::SettlementEligible,
    );
    journal.publish(&admission, batch)?;
    Ok(())
}
```

`admit_page` accepts a pulled page against the request `resume_request` issued;
`admit_observation` accepts one observation the host already bound. All three
paths land in the same ledger as the scan's native readings.

### Cross-layer read-only probes and Prometheus

Upstream Silverboom components can expose a small observability snapshot
without Metera linking to their implementation crates or opening their
business-state stores. The strongest boundary is a versioned snapshot file:
the upstream component writes a temporary file in the same directory and
renames it atomically; Metera's `SnapshotFileProbe` only reads the completed
snapshot. Keep the path in the host-controlled snapshot directory and make the
rename target a regular file: reads are capped at 256 KiB, non-regular files
fail closed, and on Linux/macOS a final-component symlink is not followed. A
component that embeds Rust may instead implement `ReadOnlyProbe` itself.
Either way `ProbeTarget` supplies the component and instance identity
— the payload cannot choose them — and the method set has no reverse write,
flush, repair or cursor operation.

```rust
use agent_statistics::metrics_endpoint::MetricsEndpoint;
use agent_statistics::probe::{
    ProbeCollector, ProbeTarget, SnapshotFileProbe, exposition_renderer,
};

fn serve_metrics() -> Result<(), Box<dyn std::error::Error>> {
    let probes = ProbeCollector::new([ProbeTarget::new(
        "a4aa",
        "instance-1",
        SnapshotFileProbe::new("component-probe.json"),
    )?])?;
    // Prefer loopback or the host's authenticated proxy. Each scrape pulls
    // fresh immutable readings; POST/PUT/PATCH/DELETE and other paths are refused.
    let endpoint = MetricsEndpoint::loopback(9464, exposition_renderer(probes))?;
    let _bound_at = endpoint.local_addr();
    Ok(())
}
```

The response body uses the Prometheus 0.0.4 text exposition format and is served
as `text/plain; version=0.0.4; charset=utf-8`.

The snapshot document is measurement data only. Decimal values are strings so
JSON's binary floating-point representation never rounds token or balance
accounting:

```json
{
  "schemaVersion": 1,
  "reading": {
    "observedAt": "2026-12-25T12:00:00Z",
    "tokens": [
      { "kind": "input", "value": "120" },
      { "kind": "total", "value": "168", "model": "model-a", "scope": "scope-a" }
    ],
    "balances": [
      {
        "metric": "balance.example/credit.remaining",
        "value": "4.25",
        "unit": "USD",
        "scope": "account:example"
      }
    ],
    "process": {
      "cpuSecondsTotal": "12.5",
      "residentMemoryBytes": 4096,
      "threads": 3,
      "diskReadBytesTotal": 512,
      "diskWriteBytesTotal": 1024
    }
  }
}
```

A missing measurement stays absent; a malformed, oversized or wrong-version
snapshot makes only that component report `metera_probe_up 0`. It never emits
an invented zero. The exporter publishes token counters under
`metera_upstream_tokens_total`, remaining balances under
`metera_upstream_balance_remaining`, and process samples under the
`metera_upstream_process_*` families, beside `metera_probe_up` and pull
duration. `render_with_probes` can merge these upstream families with Metera's
own journal/gateway exposition; both projections are reads, and journal rows
past retention are filtered from the answer rather than deleted by a scrape.

### One measurement, several transports

An agent log and a gateway forward can report the same call in different record
shapes. The host decides they are one measurement by issuing one measurement
reference for both reports — the payload itself never names it:

```rust
use agent_statistics::transcript::{TRANSCRIPT_SCOPE, collect_transcript_session_measured};

// The host correlates an ACOP record to the call identity it knows.
let report = collect_transcript_session_measured(
    &mut host,
    &admission,
    &source,
    &entry,
    TRANSCRIPT_SCOPE,
    fallback_observed_at,
    |payload| correlate(payload), // the host's Option<String>, never from the store
)?;
```

The gateway binds its own transport with the same reference
(`gateway_binding.bind_value(payload, Some(measurement))` or
`bind_observation(observation, Some(measurement))`) and admits it through
`admit_observation`; a pushed gateway batch can use
`publish_measured`/`publish_all_measured` to apply the same correlation.
The journal keys facts by `scope#measurement:<reference>#metric`, so the second
transport settles `Unchanged` beside the first instead of billing the session
twice. A report that carries no reference keeps its own observation identity,
which is the deduplication a rescan of the same agent store already gets.

### Trace and turn attribution

A routed call can be observed at several hops. The host binds each observation
to the trace, turn and hop it knows, then records one report per hop:

```rust
use agent_statistics::trace::{
    TraceAttributionStore, TraceBinding, attribution_record, trace_attribution_summary,
};

fn attribute(state_root: &str, observation: &token_usage_detector::BoundObservation)
    -> Result<(), Box<dyn std::error::Error>> {
    let binding = TraceBinding::new("trace-1", "turn-1", "gateway.a4mp")?;
    let report = attribution_record(&binding, observation)?;
    let store = TraceAttributionStore::open(&serde_json::json!({"stateRoot": state_root}))?;
    store.record(&report)?;

    // Strongly typed, deduplicated and ready for a client or backend consumer.
    let summary = trace_attribution_summary(&serde_json::json!({"stateRoot": state_root}))?;
    let _tokens = summary.totals.tokens;
    let _cost = summary.totals.cost;
    Ok(())
}
```

Reports are stored in the `agent-trace-attribution` collection through
`collection-store` and are upserted by `(trace, turn, measurement, hop, source)`,
so replaying a hop replaces its report instead of growing the collection. The
fold deduplicates by the host-issued `measurementRef`: the same call reported by
a client, a gateway and a provider contributes one measurement, while every hop
remains in `hops`. Different measurements add by trace and turn, exact decimal
costs are totalled per currency, and a disagreement between hops keeps the
stronger claim and appears in `conflicts`. A reading with `quality: unknown`
contributes no zero; it is counted in `unknownReadings`.

The same fold is the Wasm kernel operation `attribution.aggregate`
(`metera_sdk::Kernel::aggregate_attribution`). The checked-in
`attribution-golden.json` fixture is compared natively, through the tracked
kernel and through the collection-backed store, so a non-Rust consumer and a
Rust host cannot disagree about multi-hop deduplication or cost totals.

### Open-label dimensions and trace completeness

The runtime owns the vocabulary. Build samples with any bounded label keys and
fold them through the same rule the kernel runs:

```rust
use agent_statistics::dimensions::{DimensionSample, aggregate};

let samples = vec![DimensionSample {
    sample_id: "wake-1".to_owned(),
    labels: [
        ("trigger_kind".to_owned(), "wake".to_owned()),
        ("outcome".to_owned(), "empty".to_owned()),
    ]
    .into_iter()
    .collect(),
    tokens: Default::default(),
    active: Some(false),
    trace: Some(agent_statistics::dimensions::TraceCompleteness {
        expected_hops: 2,
        observed_hops: 2,
    }),
    // Associate only host-redacted metadata; values never leave the fold.
    metadata: Some([("chain".to_owned(), "run-1".to_owned())].into_iter().collect()),
}];
let aggregation = aggregate(samples, true)?;
for group in &aggregation.groups {
    let _idle = group.idle.density;              // Option<Ratio>, None if unclassified
    let _complete = group.trace.completeness;    // observed / expected hops
    let _keys = &group.metadata.keys;            // key names, never values
}
```

The label set is the group key, sorted deterministically. A duplicate
`sample_id` is counted once and reported in `duplicate_samples`; a conflicting
duplicate also increments `conflicting_samples`. `associate_metadata = false`
ignores metadata entirely; `true` aggregates only presence and key names.
The same request shape is the Wasm operation `dimensions.aggregate`, so a Go
or another non-Rust host gets byte-identical JSON from the tracked kernel.

### Local limits are host configuration

Two local limits are deployment policy rather than build-time constants; each
keeps an explicit default and validates the value the host supplies:

- `acop_usage_source::TranscriptSourceConfig` sets the transcript line ceiling.
  `max_line_bytes` defaults to `MAX_LINE_BYTES` (8 MiB of content, excluding
  the trailing `\n`); `TranscriptSourceConfig::new` accepts up to
  `MAX_CONFIGURABLE_LINE_BYTES` (64 MiB) and refuses zero or a larger value.
  Pass it with `TranscriptSource::of_with_config(codec, config)`.
- `agent_statistics::gateway::GatewayUsageConfig` sets how often the gateway
  request-counter document is written. The cadence defaults to
  `DEFAULT_FLUSH_INTERVAL` (30 seconds); `GatewayUsageConfig::new` accepts
  between `MIN_FLUSH_INTERVAL` (1 second) and `MAX_FLUSH_INTERVAL` (1 hour).
  Pass it with `GatewayUsageRecorder::open_with_config(path, config)`. The
  write stays atomic, and `flush`/`Drop` still persist the final batch.

Both bounds are allocation and durability guards, not accounting policy: a
line at the configured ceiling settles and one past it is refused without
cutting off the healthy tail; a crash loses at most the configured flush window
of operational request counters, never journal facts.

### Balance facts are not statistics input

`balance-detector` answers a different question: how much credit or quota
remains on an account. `agent-statistics` does not consume `BoundBalance`.
The host binds and maps the provider response, then hands the facts to its own
account surface or downstream accounting; do not route them through
`scan`/`report`.

### Exhaustion signals

`BoundBalance::depletions` returns the structured `ExhaustionSignal` for every
fact whose remaining share or amount is zero. The shared vocabulary in
`token_usage_detector::exhaustion` keeps the two shapes apart:

- `ExhaustionSignal::RateLimited { retry_after_ms, resets_at }` is the
  transient bucket A4AA/A4MP publish as `rate_limited`; a request may succeed
  after the bucket resets.
- `ExhaustionSignal::BalanceWindowDepleted(BalanceWindowDepleted { window, resets_at })`
  is a spent budget or balance cycle. Its wire class is
  `balance_window_depleted`; `a4_failure_class()` maps it to `quota_exhausted`
  for consumers that only know the four shared refusal classes.

`ExhaustionSignal::from_a4_failure_class` maps an incoming A4AA/A4MP
`failureClass` and `retryAfterMs` into the same signal, so a gateway can route
a provider refusal and a Metera balance read through one decision point.
A spent cycle is never converted into a rate limit, and a transient bucket
never claims a cycle window.

## Boundary rules the consumer relies on

- A payload **never names its own account, source, epoch or scope** — the
  host binds every fact to a custody-issued `AccountBinding` or
  `SourceBinding` before it counts. Payload self-assertion fields are rejected
  at normalization.
- Detectors never round, convert or fetch: facts carry the provider's
  verbatim values; mapping is declared per source (`BalanceMapping`, token
  mapping tables), never improvised.
- Missing data stays absent. A balance mapping that finds none of its declared
  fields returns `Ok(None)`, never a zero; a usage count the producer does not
  know is `Quality::Unknown`, never a number.

## Skills

- `skills/sdk/` — embedding guidance (bindings, facts, registry, boundary
  discipline).
