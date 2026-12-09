---
name: agent-statistics-sdk
description: Embed the statistics detectors and registry in a Rust host — bound facts, account bindings, boundary discipline.
---

# agent-statistics SDK mode

Embed `token-usage-detector`, `balance-detector` and `agent-statistics`.
The detectors are boundary layers, not clients. Local measurement and
persistence belong to `agent-statistics`.

## When to use

- The host already acquires provider payloads (tokens, quotas, balances)
  and wants validated, bound facts; token usage can also settle into the
  usage journal below.
- Provider-specific fetching stays in the host's adapters — the detectors
  never open a connection.

## Canonical calls

```rust
use balance_detector::{
    AccountBinding, BalanceFact, BalanceMapping, QuotaMapping, QuotaWindow,
};

// The host issued the query, so it already knows the account identity.
let binding = AccountBinding::new(provider_ref, account_ref, account_epoch)?;

// Direct path: bind facts the host mapped itself. The list must be non-empty.
let claims: Vec<BalanceFact> = host_facts;
let _bound = binding.bind(claims, observed_at.clone())?;

// Declarative path: map a raw response through a declared shape.
let mapping = BalanceMapping {
    quotas: vec![QuotaMapping {
        remaining_percent: Some("usage.weekly.remainingPercent".to_owned()),
        resets_at: Some("usage.weekly.resetsAt".to_owned()),
        ..QuotaMapping::new(QuotaWindow::Weekly)
    }],
    ..BalanceMapping::default()
};
match mapping.normalize(&payload, &binding, observed_at)? {
    Some(bound) => {
        // `bound.facts` is the non-empty, ≤32-fact list; `bound.observed_at`
        // is the host clock, not a timestamp from the payload.
        //
        // A zero remainder becomes a structured cycle signal. A balance read
        // never emits the transient `RateLimited` variant; that variant is for
        // a transport refusal forwarded by the host (`from_refusal_failure_class`).
        for signal in bound.depletions()? {
            if let balance_detector::ExhaustionSignal::BalanceWindowDepleted(cycle) = signal {
                let _window = cycle.window; // Session / Weekly / Monthly / Credit / Custom
                let _resets_at = cycle.resets_at; // provider text, when reported
            }
        }
    }
    None => {
        // The response carried none of the mapped fields. That is no claim,
        // not a zero balance; the host decides whether silence is retryable.
    }
}
```

## Native local collectors

- `agent_statistics::resource::scan_with_discovery(params, discover)` emits
  the schema-v1 host, client and agent resource report. Discovery supplies
  `{"candidates": [...]}`; explicit `targets` or `targetsJson` bypass it,
  including `[]`. Supply `clientPid` for independent client attribution and
  `processes` to inject snapshots. `resource::scan(params)` uses the installed
  statistics host's catalog if targets are absent.
- `agent_statistics::devin_usage::summarize_devin(params, default_home,
  window, warnings)` reads the native session database read-only. `homeDir`
  overrides the supplied home resolver; `summarize_devin_sessions_db` accepts
  an explicit source path. `devin-usage-cache.sqlite3` lives in the client
  state root and holds the source watermark and daily/model rollups. An absent
  source is unavailable; a failed sync returns `devin_usage_sync_failed`.

## Rules that keep the contract

- **Host issues identity**: `provider_ref`/`account_ref`/`account_epoch` are
  namespaced strings the host derives from custody (JWT claims, keyring
  records) — never from the payload. Self-asserted account fields in the
  payload are rejected recursively.
- Facts are verbatim: no rounding, no unit conversion, no arithmetic —
  `Quota.remaining_percent` is the provider's own text.
- A payload carrying none of the mapped fields produces no facts
  (`normalize` returns `Ok(None)`); an empty fact list refuses to bind
  (`bind` returns an error).
- A zero remainder is a `BalanceWindowDepleted` cycle signal, not a transient
  rate limit. `refusal_failure_class()` maps it to `quota_exhausted` for
  consumers of the four-class refusal vocabulary; `from_refusal_failure_class()`
  maps a transport refusal back to an exhaustion signal when applicable.
- `agent-statistics` owns accounting below the boundary; the detectors
  own validation above it — don't let either grow the other's job.

## Publishing a workspace crate

Push a `<crate>-v<version>` tag, or select the existing tag in the **Publish**
workflow's `tag` input. The read-only jobs verify the tagged workspace, package
the crate and test the detector on Rust 1.85. Only the `release` job environment
grants publishing identity, after the tested commit and crate version match the
tag and the commit is confirmed to be on the default branch's history.
