//! The open-label dimension aggregation is a kernel rule: the native
//! implementation and the tracked WebAssembly artifact must emit the same
//! groups, ratios, strings and redaction for one fixture.

use metera_sdk::Kernel;
use metera_sdk::dimensions::{DimensionAggregationRequest, aggregate};
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/dimensions-golden.json")).expect("fixture")
}

fn request(fixture: &Value) -> DimensionAggregationRequest {
    serde_json::from_value(fixture["request"].clone()).expect("request")
}

#[test]
fn native_and_wasm_aggregate_open_labels_identically() {
    let fixture = fixture();
    let expected = fixture["expected"].clone();
    let native = serde_json::to_value(aggregate(&request(&fixture)).unwrap()).expect("native");
    assert_eq!(
        native, expected,
        "native aggregation drifted from the fixture"
    );

    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let wasm = kernel
        .call("dimensions.aggregate", fixture["request"].clone())
        .expect("wasm aggregation");
    assert_eq!(
        wasm, expected,
        "the tracked kernel drifted from the fixture"
    );
    assert_eq!(wasm, native, "native and wasm disagree");
}

#[test]
fn the_aggregation_never_emits_a_metadata_value() {
    let fixture = fixture();
    let native = serde_json::to_string(&aggregate(&request(&fixture)).unwrap()).unwrap();
    assert!(!native.contains("private-canary"));
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let wasm = kernel
        .call("dimensions.aggregate", fixture["request"].clone())
        .expect("wasm aggregation")
        .to_string();
    assert!(!wasm.contains("private-canary"));
    assert!(native.contains("\"keys\":[\"chain\",\"run\"]"));
    assert!(wasm.contains("\"keys\":[\"chain\",\"run\"]"));
}

#[test]
fn an_unbounded_sample_batch_is_refused_by_the_kernel() {
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let error = kernel
        .call(
            "dimensions.aggregate",
            serde_json::json!({
                "samples": [{
                    "sampleId": "x",
                    "labels": (0..=metera_sdk::dimensions::MAX_DIMENSION_LABELS)
                        .map(|index| (format!("k{index}"), "v"))
                        .collect::<std::collections::BTreeMap<_, _>>()
                }]
            }),
        )
        .expect_err("over-labelled sample is refused");
    assert!(matches!(
        error,
        metera_sdk::Error::Refused { ref code } if code == "dimensions_too_large"
    ));
}
