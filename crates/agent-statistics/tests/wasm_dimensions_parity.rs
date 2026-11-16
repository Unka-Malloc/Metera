//! Acceptance: the native statistics path and the WebAssembly kernel agree on
//! open-label aggregation, completeness ratios and redacted metadata.

use agent_statistics::dimensions::{aggregate_json, aggregate_value};
use metera_sdk::Kernel;
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../metera-wasm/tests/fixtures/dimensions-golden.json"
    ))
    .expect("fixture")
}

#[test]
fn native_statistics_matches_the_wasm_kernel_on_the_open_label_fixture() {
    let fixture = fixture();
    let expected = fixture["expected"].clone();
    let native = aggregate_value(&fixture["request"]).expect("native aggregation");
    assert_eq!(native, expected);

    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let wasm = kernel
        .call("dimensions.aggregate", fixture["request"].clone())
        .expect("wasm aggregation");
    assert_eq!(wasm, native, "agent-statistics and wasm disagree");
    assert_eq!(
        native["groups"][0]["idle"]["density"]["perMille"], 1000,
        "idle density is exact"
    );
    assert_eq!(
        native["groups"][1]["trace"]["completeness"]["perMille"], 0,
        "an incomplete chain reports zero observed over expected"
    );
}

#[test]
fn metadata_association_is_switchable_on_both_paths_and_leaks_nothing() {
    let fixture = fixture();
    let mut off = fixture["request"].clone();
    off["associateMetadata"] = Value::Bool(false);
    let native_off = aggregate_value(&off).expect("native off");
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let wasm_off = kernel.call("dimensions.aggregate", off).expect("wasm off");
    assert_eq!(native_off, wasm_off);
    for group in native_off["groups"].as_array().expect("groups") {
        assert_eq!(group["metadata"]["metadataSamples"], 0);
        assert_eq!(group["metadata"]["keys"].as_array().map(Vec::len), Some(0));
    }

    let native_on = aggregate_value(&fixture["request"]).expect("native on");
    assert!(!native_on.to_string().contains("private-canary"));
    let parsed = aggregate_json(&fixture["request"]).expect("typed aggregation");
    assert_eq!(parsed.sample_count, 5, "one duplicate identity counts once");
    assert_eq!(parsed.duplicate_samples, 1);
    assert_eq!(parsed.conflicting_samples, 1);
}
