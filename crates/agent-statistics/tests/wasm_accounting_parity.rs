use agent_statistics::journal::SettlementEligibility;
use agent_statistics::source_host::UsageSourceHost;
use agent_statistics::window::UsageWindow;
use metera_sdk::Kernel;
use metera_sdk::store::{
    AdvanceInput, Counts, InputAccounting, ModelCounts, ReportedTokens, SessionUsage, UsageCounter,
    UsageCursor,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use token_usage_detector::SourceBinding;
use token_usage_detector::collection::PublishBatch;
use token_usage_detector::metrics;
use token_usage_detector::usage::{
    MetricValue, Temporality, UsageObservation, UsageOperation, wire,
};

const GOLDEN: &str = include_str!("../../metera-wasm/tests/fixtures/kernel-golden.json");

const SOURCE: &str = "source:example.wasm-parity#1";
const EXTENSION: &str = "example.wasm-parity";
const SCOPE: &str = "scope-parity";

fn fixture() -> Value {
    serde_json::from_str(GOLDEN).expect("golden fixture")
}

fn root(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("metera-wasm-parity-{label}-{nonce}"))
}

fn observed_at() -> String {
    (OffsetDateTime::now_utc() - time::Duration::hours(1))
        .format(&Rfc3339)
        .expect("rfc3339")
}

fn counts(prompt: u64, cached: u64, completion: u64) -> Counts {
    Counts {
        prompt: Some(prompt),
        cached: Some(cached),
        completion: Some(completion),
        total: Some(prompt + completion),
        requests: None,
    }
}

fn session(input: u64, output: u64) -> SessionUsage {
    let counts = counts(input, 0, output);
    SessionUsage {
        id: "session-1".to_owned(),
        input_accounting: InputAccounting::ExcludesCache,
        started_at: 100.0,
        last_activity_at: 200.0,
        counts,
        models: vec![ModelCounts {
            model: None,
            counts,
        }],
        counters: vec![UsageCounter {
            key: "session".to_owned(),
            reported: ReportedTokens {
                input: Some(input),
                output: Some(output),
                cache_read: Some(0),
                cache_write: Some(0),
            },
            counts,
            models: vec![ModelCounts {
                model: None,
                counts,
            }],
        }],
        allocations: Vec::new(),
        allocation_complete: true,
        issues: Vec::new(),
    }
}

fn reading(value: u64) -> MetricValue {
    MetricValue::reported(value.to_string(), "tokens", Temporality::Delta)
}

fn observation(revision: u32, input: u64, output: u64) -> UsageObservation {
    UsageObservation {
        schema: wire::USAGE.to_owned(),
        observation_id: "obs-1".to_owned(),
        revision,
        operation: UsageOperation::Upsert,
        source_epoch: "epoch-1".to_owned(),
        scope_ref: SCOPE.to_owned(),
        observed_at: observed_at(),
        interval_start: None,
        metrics: BTreeMap::from([
            (metrics::TOKENS_TOTAL.to_owned(), reading(input + output)),
            (metrics::TOKENS_INPUT.to_owned(), reading(input)),
            (metrics::TOKENS_OUTPUT.to_owned(), reading(output)),
        ]),
        cost: None,
    }
}

fn batch(observation: &UsageObservation) -> PublishBatch {
    PublishBatch::new(vec![serde_json::to_value(observation).expect("wire")]).expect("batch")
}

#[test]
fn native_window_and_wasm_window_agree_on_every_golden_case() {
    let fixture = fixture();
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let cases = fixture["window"].as_array().expect("window cases");
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let params = case["params"].clone();
        let dates = case["dates"]
            .as_array()
            .expect("dates")
            .iter()
            .map(|value| value.as_str().expect("date").to_owned())
            .collect::<Vec<_>>();
        let expected = case["expected"].clone();
        let native = UsageWindow::from_params(&params).project(&dates);
        assert_eq!(
            serde_json::to_value(&native).unwrap(),
            expected,
            "{name}: native"
        );
        let wasm = kernel.project_window(&params, &dates).expect("wasm window");
        assert_eq!(wasm, native, "{name}: wasm vs native");
    }
}

#[test]
fn journal_settlement_and_wasm_advance_agree_on_the_deduction() {
    let root = root("journal");
    let first = observation(1, 100, 10);
    let second = observation(2, 110, 11);
    let (settled_first, settled_second, fact_count) = {
        let mut host = UsageSourceHost::open(&json!({"stateRoot": root.to_string_lossy()}))
            .expect("source host");
        let admission = host.admit_source(
            SourceBinding::new(SOURCE, EXTENSION, "instance-1", 1, "epoch-1", [SCOPE])
                .expect("binding"),
            SettlementEligibility::SettlementEligible,
        );
        let report = host.publish(&admission, &batch(&first)).expect("first");
        assert!(report.refused.is_empty(), "{report:?}");
        let settled_first = host
            .settled_total(SCOPE, metrics::TOKENS_TOTAL)
            .expect("total")
            .expect("reported total");
        let report = host.publish(&admission, &batch(&second)).expect("second");
        assert!(report.refused.is_empty(), "{report:?}");
        let settled_second = host
            .settled_total(SCOPE, metrics::TOKENS_TOTAL)
            .expect("total")
            .expect("reported total");
        let fact_count = host.read(None, 100).expect("facts").facts.len();
        (settled_first, settled_second, fact_count)
    };
    let _ = fs::remove_dir_all(root);

    assert_eq!(settled_first, "110");
    assert_eq!(settled_second, "121");
    assert_eq!(
        fact_count, 3,
        "a revision updates facts, it does not append them"
    );

    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let previous = UsageCursor::from(&session(100, 10));
    let current = UsageCursor::from(&session(110, 11));
    let advance = kernel
        .store_advance(&[AdvanceInput {
            previous: Some(previous),
            current,
            count_initial: false,
        }])
        .expect("advance");
    assert_eq!(advance.len(), 1);
    let delta = advance[0].delta.expect("delta");
    assert_eq!(delta.total, Some(11));
    assert_eq!(
        settled_second.parse::<u64>().unwrap() - settled_first.parse::<u64>().unwrap(),
        delta.total.unwrap(),
        "the native journal's settled growth equals the Wasm deduction"
    );
}

#[test]
fn agent_statistics_reexports_the_shared_window_rule() {
    let window = UsageWindow::from_params(&json!({
        "now": "2026-07-15T12:00:00Z",
        "historyDays": 7
    }));
    assert_eq!(window.start(), "2026-07-09");
    assert_eq!(window.end(), "2026-07-15");
    assert_eq!(window.days(), 7);
    assert_eq!(
        agent_statistics::contract::DEFAULT_USAGE_WINDOW_DAYS,
        metera_sdk::window::DEFAULT_USAGE_WINDOW_DAYS
    );
    assert_eq!(
        agent_statistics::contract::MAX_USAGE_WINDOW_DAYS,
        metera_sdk::window::MAX_USAGE_WINDOW_DAYS
    );
}
