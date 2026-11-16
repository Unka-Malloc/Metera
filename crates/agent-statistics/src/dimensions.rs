//! Native statistics path over the kernel's open-label dimension rule.
//!
//! The aggregation itself is `metera_sdk::dimensions`, the same function the
//! WebAssembly kernel runs. Keeping one implementation means the native
//! statistics consumer and a non-Rust host cannot drift on grouping, idle
//! density, trace completeness, deduplication or metadata redaction.
//!
//! A host hands this module samples whose labels it chose. Metera never maps a
//! label key to a product meaning.

pub use metera_sdk::dimensions::{
    DimensionAggregation, DimensionAggregationRequest, DimensionError, DimensionGroup,
    DimensionSample, DimensionTokens, IdleSummary, MAX_DIMENSION_GROUPS, MAX_DIMENSION_LABELS,
    MAX_DIMENSION_SAMPLES, MAX_LABEL_KEY_BYTES, MAX_LABEL_VALUE_BYTES, MAX_METADATA_ENTRIES,
    MAX_METADATA_KEY_BYTES, MAX_METADATA_VALUE_BYTES, MetadataSummary, Ratio, TokenSums,
    TraceCompleteness, TraceSummary,
};
use serde_json::Value;

/// Fold typed samples through the shared kernel rule.
pub fn aggregate(
    samples: Vec<DimensionSample>,
    associate_metadata: bool,
) -> Result<DimensionAggregation, DimensionError> {
    metera_sdk::dimensions::aggregate(&DimensionAggregationRequest {
        samples,
        associate_metadata,
    })
}

/// Fold one JSON request, the shape the kernel's `dimensions.aggregate`
/// operation accepts. The error keeps the stable refusal code in its text so
/// a host can distinguish an oversized batch from an invalid sample.
pub fn aggregate_json(request: &Value) -> Result<DimensionAggregation, String> {
    let request: DimensionAggregationRequest =
        serde_json::from_value(request.clone()).map_err(|_| "dimensions_invalid".to_owned())?;
    metera_sdk::dimensions::aggregate(&request).map_err(|error| error.code().to_owned())
}

/// The aggregation as the kernel wire shape.
pub fn aggregate_value(request: &Value) -> Result<Value, String> {
    serde_json::to_value(aggregate_json(request)?).map_err(|_| "encoding_failed".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_native_path_and_the_kernel_rule_agree_on_one_fixture() {
        let request = json!({
            "samples": [
                {
                    "sampleId": "wake-1",
                    "labels": {"trigger_kind": "wake", "outcome": "empty"},
                    "tokens": {},
                    "active": false,
                    "trace": {"expectedHops": 2, "observedHops": 2},
                    "metadata": {"chain": "private-canary"}
                },
                {
                    "sampleId": "wake-2",
                    "labels": {"trigger_kind": "wake", "outcome": "empty"},
                    "tokens": {"input": 12, "output": 3},
                    "active": true,
                    "metadata": {"chain": "private-canary"}
                }
            ],
            "associateMetadata": true
        });
        let native = aggregate_value(&request).expect("native aggregation");
        let shared = serde_json::to_value(
            metera_sdk::dimensions::aggregate(
                &serde_json::from_value::<DimensionAggregationRequest>(request).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(native, shared);
        assert_eq!(native["groups"][0]["idle"]["density"]["perMille"], 500);
        assert_eq!(native["groups"][0]["metadata"]["keys"][0], "chain");
        assert!(!native.to_string().contains("private-canary"));
    }
}
