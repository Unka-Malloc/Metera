use acop_usage_core::SqliteUsageSpec;
use metera_sdk::Kernel;
use metera_sdk::store::{AdvanceInput, UsageAdvance, UsageCursor};
use metera_wasm::store;
use serde_json::{Value, json};

const GOLDEN: &str = include_str!("fixtures/kernel-golden.json");

fn fixture() -> Value {
    serde_json::from_str(GOLDEN).expect("golden fixture")
}

fn cases(section: &Value, name: &str) -> Vec<Value> {
    section[name].as_array().expect("case list").clone()
}

fn spec(value: &Value) -> SqliteUsageSpec {
    serde_json::from_value(value.clone()).expect("spec")
}

fn native_normalize(spec: &SqliteUsageSpec, records: &[Value]) -> Result<Vec<Value>, String> {
    let mut output = Vec::with_capacity(records.len());
    for record in records {
        let session = acop_usage_core::kernel::decode_record(spec, record)
            .map_err(|error| error.to_string())?;
        let normalized = store::normalize(
            &session,
            spec.input_accounting,
            spec.sessions.requests.is_some(),
        )
        .map_err(|error| error.to_string())?;
        output.push(serde_json::to_value(normalized).expect("serialize"));
    }
    Ok(output)
}

fn wasm_code(error: metera_sdk::Error) -> String {
    match error {
        metera_sdk::Error::Refused { code } => code,
        other => panic!("unexpected host error: {other}"),
    }
}

#[test]
fn describe_lists_the_window_operation() {
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let result = kernel.call("describe", json!({})).expect("describe");
    let operations = result["operations"].as_array().expect("operations");
    assert!(
        operations
            .iter()
            .any(|operation| operation == "window.project")
    );
}

#[test]
fn wasm_and_native_window_decisions_match_the_golden_cases() {
    let fixture = fixture();
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    for case in cases(&fixture, "window") {
        let name = case["name"].as_str().expect("name");
        let params = case["params"].clone();
        let dates = case["dates"]
            .as_array()
            .expect("dates")
            .iter()
            .map(|value| value.as_str().expect("date").to_owned())
            .collect::<Vec<_>>();
        let expected = case["expected"].clone();

        let native = metera_sdk::window::UsageWindow::from_params(&params).project(&dates);
        assert_eq!(
            serde_json::to_value(&native).unwrap(),
            expected,
            "{name}: native"
        );
        let wasm = kernel.project_window(&params, &dates).expect("window");
        assert_eq!(
            serde_json::to_value(&wasm).unwrap(),
            expected,
            "{name}: wasm"
        );
        assert_eq!(wasm, native, "{name}: wasm vs native");
    }
}

#[test]
fn wasm_and_native_normalization_match_the_golden_cases() {
    let fixture = fixture();
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    for case in cases(&fixture, "normalize") {
        let name = case["name"].as_str().expect("name");
        let spec = spec(&case["spec"]);
        let records = case["records"].as_array().expect("records").clone();
        let expected = &case["expected"];

        let native = native_normalize(&spec, &records);
        let wasm = kernel.store_normalize(&spec, &records);

        match (expected.get("ok"), expected.get("error")) {
            (Some(expected), None) => {
                let native = native.unwrap_or_else(|error| panic!("{name}: native {error}"));
                assert_eq!(native.len(), 1, "{name}: one session");
                assert_eq!(native[0], *expected, "{name}: native");
                let wasm = wasm.unwrap_or_else(|error| panic!("{name}: wasm {error}"));
                assert_eq!(wasm.len(), 1, "{name}: one session");
                assert_eq!(
                    serde_json::to_value(&wasm[0]).unwrap(),
                    *expected,
                    "{name}: wasm"
                );
                assert_eq!(
                    serde_json::to_value(&wasm[0]).unwrap(),
                    native[0],
                    "{name}: parity"
                );
            }
            (None, Some(expected)) => {
                let expected = expected.as_str().expect("error code");
                let native = native.expect_err("native refusal");
                assert_eq!(native, expected, "{name}: native refusal");
                let wasm = wasm.expect_err("wasm refusal");
                assert_eq!(wasm_code(wasm), expected, "{name}: wasm refusal");
            }
            _ => panic!("{name}: malformed expected"),
        }
    }
}

#[test]
fn wasm_and_native_advances_match_the_golden_cases() {
    let fixture = fixture();
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    for case in cases(&fixture, "advance") {
        let name = case["name"].as_str().expect("name");
        let previous: Option<UsageCursor> = if case["previous"].is_null() {
            None
        } else {
            Some(serde_json::from_value(case["previous"].clone()).expect("previous"))
        };
        let current: UsageCursor =
            serde_json::from_value(case["current"].clone()).expect("current");
        let count_initial = case["countInitial"].as_bool().expect("countInitial");
        let expected = &case["expected"];

        let native = store::advance(previous.as_ref(), &current, count_initial);
        let wasm = kernel.store_advance(&[AdvanceInput {
            previous: previous.clone(),
            current: current.clone(),
            count_initial,
        }]);

        match (expected.get("ok"), expected.get("error")) {
            (Some(expected), None) => {
                let native = native.unwrap_or_else(|error| panic!("{name}: native {error}"));
                assert_eq!(
                    serde_json::to_value(&native).unwrap(),
                    *expected,
                    "{name}: native"
                );
                let wasm = wasm.unwrap_or_else(|error| panic!("{name}: wasm {error}"));
                assert_eq!(wasm.len(), 1, "{name}: one advance");
                assert_eq!(
                    serde_json::to_value(&wasm[0]).unwrap(),
                    *expected,
                    "{name}: wasm"
                );
                assert_eq!(wasm[0], native, "{name}: parity");
            }
            (None, Some(expected)) => {
                let expected = expected.as_str().expect("error code");
                let native = native.expect_err("native refusal");
                assert_eq!(native.to_string(), expected, "{name}: native refusal");
                let wasm = wasm.expect_err("wasm refusal");
                assert_eq!(wasm_code(wasm), expected, "{name}: wasm refusal");
            }
            _ => panic!("{name}: malformed expected"),
        }
    }
}

#[test]
fn window_project_bounds_the_date_batch() {
    let mut kernel = Kernel::bundled().expect("bundled kernel");
    let dates = vec!["2026-07-15".to_owned(); metera_sdk::window::MAX_WINDOW_DATES + 1];
    assert!(matches!(
        kernel.project_window(&json!({"now": "2026-07-15T00:00:00Z"}), &dates),
        Err(metera_sdk::Error::TooLarge)
    ));
}

#[test]
fn usage_advance_round_trips_through_the_wire_shape() {
    let advance = UsageAdvance {
        kind: metera_sdk::store::AdvanceKind::Delta,
        delta: None,
        models: Vec::new(),
        counters: Vec::new(),
        attribution_gap: false,
    };
    let value = serde_json::to_value(&advance).unwrap();
    assert_eq!(
        serde_json::from_value::<UsageAdvance>(value).unwrap(),
        advance
    );
}
