# Metera

The agent statistics family: detector crates that validate and bind the facts,
and the journal engine that measures and keeps them.

| Crate | Question it answers |
| --- | --- |
| `token-usage-detector` | What did the work cost? Maps conversation, session and stream records into bound usage observations through the push, bounded-pull and cursor collection protocol, with the source identity, epoch, scope and measurement attached by the host — never by the payload. |
| `balance-detector` | How much remains? Maps provider account responses into bound credit and subscription-quota facts (remaining amounts, weekly/monthly remaining percentages, reset times) and the structured `balance_window_depleted` signal that separates a spent budget/balance cycle from a transient rate-limit bucket, with the account bound by the host and provider-specific fetching behind the `BalanceSource` port. |
| `collection-store` | Where does local state live? Bounded, atomically written JSON collection documents under the portable client-state directory. |
| `agent-statistics` | What does the history say? The usage journal, incremental projection, windowing, attribution, retained-report persistence, trace/turn attribution summaries, request counters and their Prometheus exposition; product knowledge arrives through the `StatisticsHost` port. |
| `acop-usage-source` | What did an agent spend? Read-only agent-side token counters projected from ACOP transcripts and stores into usage payloads for a `SourceBinding`; the caller supplies epoch and scope. |
| `metera-sdk` | How does a host run the shared kernel? Rust host SDK that loads the bundled Metera WebAssembly usage kernel and calls its `metera.kernel.v2` store operations. |
| `metera-wasm` | The WebAssembly usage kernel itself (not published). `scripts/build-kernel.sh` builds it reproducibly into the tracked `crates/metera-sdk/wasm/metera.wasm`; `sdk/go` is the Go host for the same kernel. |

The detector crates are boundary layers: they open no connections, store no
ledgers and compute no charges. Provider-specific acquisition lives in
adapters; `agent-statistics` is the accounting side the host composes.
`balance-detector` builds on `token-usage-detector` — the usage vocabulary is
the shared base, and the dependency never runs the other way.

`token-usage-detector::agent` owns raw Agent token counters, alias parsing and
nested OpenCode token mapping; `token-usage-detector::provider` maps the
usage records provider APIs return — flat or nested, across spelling variants
— into the same counters while refusing transport-bound fields. A4AA
transports acquire protocol records and forward these counters through the
shared detector contract. Raw counters are not bound accounting observations:
the host must map them into usage observations and bind them through
`SourceBinding` before accounting.

## Trace and turn attribution

A call routed through a client, a gateway and a provider is one logical
measurement observed at several hops. `agent-statistics::trace` records one
report per `(trace, turn, measurement, hop, source)` through
`collection-store`, so a retried delivery replaces its own report, and
`agent_statistics::trace::trace_attribution_summary` folds the retained reports
into the strongly typed `TraceAttributionSummary`:

- reports sharing a host-issued `measurementRef` are one measurement and are
  counted once, while every hop stays visible as provenance;
- different measurements add by trace and turn, with exact decimal token and
  cost totals per currency;
- a disagreement between hops keeps the stronger claim (`reported` over
  `estimated`) and is listed in `conflicts` instead of being hidden;
- an unknown reading contributes no zero; it is counted as unknown.

The fold is shared with the Wasm kernel as `attribution.aggregate`, and
`metera_sdk::Kernel::aggregate_attribution` is the typed host call. The
checked-in `attribution-golden.json` fixture is compared natively, through the
tracked kernel, and through the collection-backed store.

## Open-label dimensions and trace completeness

Nothing in Metera decides what a trigger, outcome or phase is. A host hands
`metera_sdk::dimensions` samples with a map of bounded, low-cardinality labels
(`trigger_kind`, `outcome`, `phase`, or keys Metera has never seen) and gets
back one group per exact label set:

- exact token sums per group, with `consumed_samples` and no invented zeros;
- idle density as `idle_samples / (active + idle)`, keeping unclassified
  samples out of the ratio instead of calling them active;
- trace completeness as observed over expected hops, plus the count of
  complete and incomplete traces;
- duplicate/conflicting sample identities counted once, never folded twice;
- switchable metadata association that aggregates presence and key names but
  never emits a metadata value.

`agent_statistics::dimensions` calls the same function the Wasm kernel exposes
as `dimensions.aggregate`, and `dimensions-golden.json` is compared natively,
through the tracked kernel and through the native statistics adapter. The
kernel stays a metrics/detector boundary: no product-specific dimension names,
no routing policy and no payload content.

## Cross-layer read-only probes and `/metrics`

`agent_statistics::probe` is the unidirectional observability seam for
Silverboom components above Metera (A4AA, Nomosica, Telostate, Fairliny and
similar hosts). A component supplies a `ReadOnlyProbe` or atomically
materializes a versioned `ProbeSnapshot` JSON document for `SnapshotFileProbe`;
`ProbeTarget` binds the component and instance identity the host already knows,
so the snapshot cannot attach itself to another component. The trait has no
write, flush, repair or cursor-advance method, and the file probe performs only
metadata/read operations on the exposed snapshot — Metera does not open or
mutate upstream business-state stores.

A pull carries exact-decimal token counters, remaining-balance gauges and
process resource counters. Failed or unknown readings stay absent rather than
becoming zero. `probe::exposition` renders the immutable `ProbeCollection` in
the Prometheus 0.0.4 text exposition format; `probe::exposition_renderer`
adapts a collector directly to `metrics_endpoint::MetricsEndpoint`, a
dependency-free loopback-capable HTTP listener that serves only `GET`/`HEAD`
on `/metrics` and refuses mutation methods and every other path. The scrape
text can contain operational source and scope labels, so the host should keep
it on loopback or behind its own authenticated access boundary.

## Kernel parity

The WebAssembly kernel is the same accounting rule a Rust host runs, exposed
over `metera.kernel.v2`. `window.project` returns the local calendar day and
window decision for each timestamp; `store.normalize` and `store.advance`
return the normalized session reading and its deduction. The calendar rule
lives in `metera-sdk` and `agent-statistics` re-exports it, so both sides share
one implementation. Three golden comparisons keep the artifact honest:

- `crates/metera-wasm/tests/kernel_golden.rs` runs the native and Wasm store
  paths over `crates/metera-wasm/tests/fixtures/kernel-golden.json`.
- `crates/agent-statistics/tests/wasm_accounting_parity.rs` compares the
  native `agent-statistics` window and settled journal totals with the same
  kernel answers.
- `sdk/go/kernel_golden_test.go` loads the tracked Wasm file through the
  non-Rust Go host and compares it with the same fixture.

## Verify

`scripts/verify.sh` — fmt, the kernel build, clippy and tests across the
workspace, then `go vet` and `go test` for `sdk/go`. The kernel is built in a
pinned linux/amd64 Docker image and must match the tracked
`crates/metera-sdk/wasm/metera.wasm` byte for byte, so verification requires
Docker (with amd64 emulation on ARM hosts).

Every dependency, including `acop` and `acop-usage-core` from
[Agent-Context-Operators](https://github.com/Unka-Malloc/Agent-Context-Operators),
resolves from crates.io; a fresh clone builds on its own.

## License

Apache-2.0
