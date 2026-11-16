use crate::{Kernel, PROTOCOL};
use serde_json::json;

#[test]
fn bundled_kernel_exposes_the_store_surface() {
    let mut kernel = Kernel::bundled().unwrap();
    let result = kernel.call("describe", json!({})).unwrap();
    assert_eq!(result["protocol"], PROTOCOL);
    assert_eq!(result["abi"], 1);
    assert_eq!(
        result["operations"],
        json!([
            "describe",
            "store.schema",
            "store.plan",
            "store.decode",
            "store.normalize",
            "store.advance",
            "window.project",
            "attribution.aggregate",
            "dimensions.aggregate"
        ])
    );
    assert!(kernel.store_advance(&[]).unwrap().is_empty());
    assert_eq!(
        kernel.aggregate_attribution(&[]).unwrap().totals,
        Default::default()
    );
    assert_eq!(
        kernel
            .aggregate_dimensions(&crate::dimensions::DimensionAggregationRequest {
                samples: Vec::new(),
                associate_metadata: false,
            })
            .unwrap()
            .sample_count,
        0
    );
    let projection = kernel
        .project_window(
            &json!({"now": "2026-07-15T12:00:00Z", "historyDays": 7}),
            &["2026-07-09T00:00:00Z".to_owned()],
        )
        .unwrap();
    assert_eq!(projection.start, "2026-07-09");
    assert_eq!(projection.end, "2026-07-15");
    assert!(projection.dates[0].contained);
}
