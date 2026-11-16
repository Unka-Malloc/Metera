//! Wasm/native trace-attribution parity.
//!
//! The same fixture is folded three ways: by the shared native rule, by the
//! tracked WebAssembly kernel, and by the native collection-backed store. All
//! three must produce the checked-in summary, so a non-Rust host and a Rust
//! host cannot disagree about multi-hop deduplication or cost totals.

use agent_statistics::trace::{
    TraceAttributionRecord, TraceAttributionStore, TraceAttributionSummary, aggregate,
};
use collection_store::CollectionStore;
use metera_sdk::Kernel;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const FIXTURE: &str = include_str!("../../metera-wasm/tests/fixtures/attribution-golden.json");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Fixture {
    records: Vec<TraceAttributionRecord>,
    expected: TraceAttributionSummary,
}

fn temp_root() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "metera-wasm-attribution-{}-{nonce}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

#[test]
fn wasm_aggregation_core_matches_the_native_store_and_golden_summary() {
    let fixture: Fixture = serde_json::from_str(FIXTURE).expect("attribution fixture");
    let native = aggregate(&fixture.records).expect("native aggregation");
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let wasm = kernel
        .aggregate_attribution(&fixture.records)
        .expect("wasm aggregation");
    assert_eq!(native, wasm);
    assert_eq!(native, fixture.expected);

    let root = temp_root();
    let store = TraceAttributionStore::new(CollectionStore::new(root.clone()).unwrap());
    store.record_all(&fixture.records).expect("stored reports");
    assert_eq!(store.summary().expect("stored summary"), native);
    std::fs::remove_dir_all(root).unwrap();
}
