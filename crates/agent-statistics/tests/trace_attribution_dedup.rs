//! Multi-hop trace attribution regression tests.
//!
//! A call routed through a client, a gateway and a provider is one logical
//! measurement observed at three hops. These tests bind each hop's observation
//! through the real source binding, persist the reports through
//! `collection-store`, and prove the folded summary counts the measurement
//! once, retains every hop as provenance, and is stable across a reopen.

use agent_statistics::trace::{
    TraceAttributionStore, TraceBinding, attribution_record, trace_attribution_summary,
};
use collection_store::CollectionStore;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use token_usage_detector::SourceBinding;
use token_usage_detector::usage::wire;

fn temp_root(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "metera-trace-attribution-{label}-{}-{nonce}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn payload(observation_id: &str, input: u64, output: u64, cost: &str) -> Value {
    json!({
        "schema": wire::USAGE,
        "observationId": observation_id,
        "revision": 1,
        "operation": "upsert",
        "sourceEpoch": "epoch-1",
        "scopeRef": "scope-1",
        "observedAt": "2026-07-15T12:00:00Z",
        "metrics": {
            "metera.tokens.input": {
                "value": input.to_string(),
                "unit": "tokens",
                "temporality": "delta",
                "quality": "reported"
            },
            "metera.tokens.output": {
                "value": output.to_string(),
                "unit": "tokens",
                "temporality": "delta",
                "quality": "reported"
            }
        },
        "cost": {
            "amount": cost,
            "currency": "USD",
            "quality": "reported"
        }
    })
}

fn source(source_ref: &str, extension: &str) -> SourceBinding {
    SourceBinding::new(
        source_ref,
        extension,
        "instance-1",
        1,
        "epoch-1",
        ["scope-1"],
    )
    .expect("source binding")
}

#[test]
fn multi_hop_route_attribution_deduplicates_once() {
    let root = temp_root("multi-hop");
    let store = TraceAttributionStore::new(CollectionStore::new(root.clone()).unwrap());
    let hops = [
        ("metera.client", source("client:metera", "metera.client")),
        (
            "gateway.example",
            source("gateway:example", "gateway.example"),
        ),
        (
            "provider.example",
            source("provider:example", "provider.example"),
        ),
    ];
    for (index, (hop, binding)) in hops.iter().enumerate() {
        let bound = binding
            .bind_value(
                payload(&format!("obs-{index}"), 100, 20, "0.10"),
                Some("measurement-1"),
            )
            .expect("bound observation");
        let trace = TraceBinding::new("trace-1", "turn-1", *hop).expect("trace binding");
        let report = attribution_record(&trace, &bound).expect("attribution record");
        assert_eq!(report.measurement_ref, "measurement-1");
        store.record(&report).expect("persisted report");
    }
    // A second real call on the same trace/turn sums normally.
    let second = hops[0]
        .1
        .bind_value(payload("obs-second", 50, 5, "0.02"), Some("measurement-2"))
        .expect("bound observation");
    store
        .record(
            &attribution_record(
                &TraceBinding::new("trace-1", "turn-1", "metera.client").unwrap(),
                &second,
            )
            .expect("attribution record"),
        )
        .expect("persisted second measurement");

    assert_eq!(store.records().expect("reports").len(), 4);
    let summary = store.summary().expect("summary");
    assert_eq!(summary.schema, "metera.trace-attribution.v1");
    assert_eq!(summary.totals.measurement_count, 2);
    assert_eq!(summary.totals.report_count, 4);
    assert_eq!(summary.totals.duplicate_reports, 2);
    assert_eq!(
        summary.totals.tokens,
        vec![
            agent_statistics::trace::TokenTotal {
                metric: "metera.tokens.input".to_owned(),
                unit: "tokens".to_owned(),
                value: "150".to_owned(),
                quality: token_usage_detector::usage::Quality::Reported,
            },
            agent_statistics::trace::TokenTotal {
                metric: "metera.tokens.output".to_owned(),
                unit: "tokens".to_owned(),
                value: "25".to_owned(),
                quality: token_usage_detector::usage::Quality::Reported,
            },
        ]
    );
    assert_eq!(summary.totals.cost[0].amount, "0.12");
    assert_eq!(
        summary.hops,
        vec!["gateway.example", "metera.client", "provider.example"]
    );
    assert_eq!(summary.traces[0].turns[0].hops.len(), 3);
    assert!(summary.conflicts.is_empty());

    // Replaying a hop replaces its report, never appends another, and the
    // summary opened from a fresh store sees the same folded numbers.
    let replay = hops[0]
        .1
        .bind_value(payload("obs-0", 100, 20, "0.10"), Some("measurement-1"))
        .expect("bound replay");
    store
        .record(
            &attribution_record(
                &TraceBinding::new("trace-1", "turn-1", "metera.client").unwrap(),
                &replay,
            )
            .expect("attribution record"),
        )
        .expect("persisted replay");
    assert_eq!(store.records().expect("reports").len(), 4);
    drop(store);

    let reopened = TraceAttributionStore::new(CollectionStore::new(root.clone()).unwrap());
    assert_eq!(reopened.summary().expect("reopened summary"), summary);
    let params = json!({"stateRoot": root.to_string_lossy()});
    assert_eq!(
        trace_attribution_summary(&params)
            .expect("summary through the parameter entry")
            .totals
            .tokens,
        summary.totals.tokens
    );
    std::fs::remove_dir_all(root).unwrap();
}
