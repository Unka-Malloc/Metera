//! Golden comparison for the trace-attribution aggregation core.
//!
//! The native SDK and the tracked WebAssembly kernel fold the same fixture.
//! Both sides must produce the checked-in summary byte for byte, including the
//! deduplication counts, the chosen conflict value and the unknown readings.

use metera_sdk::attribution::{TraceAttributionRecord, TraceAttributionSummary, aggregate};
use metera_sdk::{Error, Kernel};
use serde::Deserialize;

const FIXTURE: &str = include_str!("fixtures/attribution-golden.json");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Fixture {
    records: Vec<TraceAttributionRecord>,
    expected: TraceAttributionSummary,
}

fn fixture() -> Fixture {
    serde_json::from_str(FIXTURE).expect("attribution fixture")
}

#[test]
fn wasm_aggregation_core_matches_the_native_and_golden_summary() {
    let fixture = fixture();
    let native = aggregate(&fixture.records).expect("native aggregation");
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let wasm = kernel
        .aggregate_attribution(&fixture.records)
        .expect("wasm aggregation");
    assert_eq!(native, wasm, "native and wasm attribution differ");
    assert_eq!(
        serde_json::to_value(&native).expect("native summary"),
        serde_json::to_value(&fixture.expected).expect("golden summary"),
        "native attribution differs from the checked-in golden summary"
    );
    assert_eq!(native.totals.measurement_count, 5);
    assert_eq!(native.totals.report_count, 9);
    assert_eq!(native.totals.duplicate_reports, 4);
    assert_eq!(native.totals.conflict_count, 1);
    assert_eq!(native.totals.unknown_readings, 2);
    assert_eq!(
        native.hops,
        vec!["gateway.example", "metera.client", "provider.example"]
    );
}

#[test]
fn wasm_refusal_codes_match_the_native_rule() {
    let mut record = fixture().records.remove(0);
    record.hop = "notahop".to_owned();
    let native = aggregate(&[record.clone()]).expect_err("native refusal");
    assert_eq!(native.code(), "attribution_invalid");
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let error = kernel
        .aggregate_attribution(&[record])
        .expect_err("wasm refusal");
    assert!(
        matches!(error, Error::Refused { ref code } if code == "attribution_invalid"),
        "unexpected kernel error: {error}"
    );
}
