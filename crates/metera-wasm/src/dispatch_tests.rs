use super::*;

fn call(request: Value) -> Value {
    let output = Kernel.handle(&serde_json::to_vec(&request).unwrap());
    serde_json::from_slice(&output).unwrap()
}

#[test]
fn malformed_frames_and_payloads_return_static_codes() {
    let output = Kernel.handle(b"private-synthetic-sentinel");
    assert!(!String::from_utf8_lossy(&output).contains("private-synthetic-sentinel"));
    let response: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(response["error"]["code"], "invalid_request");
    for request in [json!([]), json!([PROTOCOL, "describe", {}])] {
        assert_eq!(call(request)["error"]["code"], "invalid_request");
    }
    for payload in [Value::Null, json!([]), json!("synthetic")] {
        assert_eq!(
            call(json!({
                "protocol": PROTOCOL, "operation": "describe", "payload": payload
            }))["error"]["code"],
            "invalid_payload"
        );
    }
    assert_eq!(
        call(json!({"protocol":"other", "operation":"describe", "payload":{}}))["error"]["code"],
        "protocol_mismatch"
    );
    assert_eq!(
        call(json!({"protocol":PROTOCOL, "operation":"unsupported", "payload":{}}))["error"]["code"],
        "unsupported_operation"
    );
}

#[test]
fn description_names_only_the_implemented_pure_operations() {
    let response = call(json!({
        "protocol":PROTOCOL, "operation":"describe", "payload":{}
    }));
    assert_eq!(response["protocol"], PROTOCOL);
    assert_eq!(response["result"]["abi"], 1);
    assert_eq!(
        response["result"]["operations"],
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
}

#[test]
fn attribution_aggregation_is_a_pure_kernel_operation() {
    let response = call(json!({
        "protocol":PROTOCOL,
        "operation":"attribution.aggregate",
        "payload":{"records":[
            {
                "traceId":"trace-1","turnId":"turn-1","measurementRef":"m-1",
                "hop":"metera.client","observedAt":"2026-07-15T12:00:00Z",
                "tokens":[{"metric":"metera.tokens.input","value":"10","unit":"tokens","quality":"reported"}]
            },
            {
                "traceId":"trace-1","turnId":"turn-1","measurementRef":"m-1",
                "hop":"gateway.example","observedAt":"2026-07-15T12:00:01Z",
                "tokens":[{"metric":"metera.tokens.input","value":"10","unit":"tokens","quality":"reported"}]
            }
        ]}
    }));
    assert_eq!(response["result"]["totals"]["measurementCount"], 1);
    assert_eq!(response["result"]["totals"]["duplicateReports"], 1);
    assert_eq!(response["result"]["totals"]["tokens"][0]["value"], "10");
}

#[test]
fn an_empty_advance_batch_is_a_valid_empty_result() {
    let response = call(json!({
        "protocol":PROTOCOL, "operation":"store.advance", "payload":{"series":[]}
    }));
    assert_eq!(response["result"], json!({"advances":[]}));
}

#[test]
fn a_cursor_serialized_under_the_v1_vocabulary_still_advances() {
    // The published v1 name for the counter's identity field is read back
    // from the acop usage-detail wire vocabulary it mirrored rather than
    // spelled out here.
    let v1_name = serde_json::to_value(acop_usage_core::UsageDetail {
        key: "counter-name-probe".to_owned(),
        model: None,
        task: String::new(),
        first_seen: 0.0,
        last_seen: 0.0,
        time_inferred: false,
        tokens: metera_sdk::store::ReportedTokens::default(),
        requests: None,
        coverage: acop_usage_core::Coverage::Included,
    })
    .unwrap()
    .as_object()
    .and_then(|object| {
        object
            .iter()
            .find_map(|(name, value)| (*value == json!("counter-name-probe")).then(|| name.clone()))
    })
    .unwrap();
    let session = |input, output| {
        crate::store::normalize(
            &acop_usage_core::UsageSession {
                id: "synthetic-session".to_owned(),
                model: Some("last-selected-model".to_owned()),
                started_at: 100.0,
                last_activity_at: 200.0,
                tokens: metera_sdk::store::ReportedTokens {
                    input: Some(input),
                    output: Some(output),
                    cache_read: Some(0),
                    cache_write: Some(0),
                },
                requests: None,
                details: Vec::new(),
            },
            metera_sdk::store::InputAccounting::ExcludesCache,
            false,
        )
        .unwrap()
    };
    let mut previous =
        serde_json::to_value(metera_sdk::store::UsageCursor::from(&session(100, 10))).unwrap();
    for counter in previous["counters"].as_array_mut().unwrap() {
        let object = counter.as_object_mut().unwrap();
        let id = object.remove("id").unwrap();
        object.insert(v1_name.clone(), id);
    }
    let current =
        serde_json::to_value(metera_sdk::store::UsageCursor::from(&session(110, 11))).unwrap();
    let response = call(json!({
        "protocol": PROTOCOL,
        "operation": "store.advance",
        "payload": {"series": [{"previous": previous, "current": current, "countInitial": false}]}
    }));
    assert_eq!(response["result"]["advances"][0]["kind"], "delta");
    assert_eq!(response["result"]["advances"][0]["delta"]["total"], 11);
    let mut forged =
        serde_json::to_value(metera_sdk::store::UsageCursor::from(&session(100, 10))).unwrap();
    forged["counters"][0]["forgedName"] = json!("forged");
    let response = call(json!({
        "protocol": PROTOCOL,
        "operation": "store.advance",
        "payload": {"series": [{"previous": forged, "current": current, "countInitial": false}]}
    }));
    assert_eq!(response["error"]["code"], "invalid_payload");
    // A lone unrelated name field is not the documented v1 position: it is
    // refused instead of silently taking over the counter identity.
    let mut unrelated =
        serde_json::to_value(metera_sdk::store::UsageCursor::from(&session(100, 10))).unwrap();
    for counter in unrelated["counters"].as_array_mut().unwrap() {
        let object = counter.as_object_mut().unwrap();
        let id = object.remove("id").unwrap();
        object.insert("counterLabel".to_owned(), id);
    }
    let response = call(json!({
        "protocol": PROTOCOL,
        "operation": "store.advance",
        "payload": {"series": [{"previous": unrelated, "current": current, "countInitial": false}]}
    }));
    assert_eq!(response["error"]["code"], "invalid_payload");
}

#[test]
fn a_window_projection_requires_the_observation_instant() {
    let response = call(json!({
        "protocol":PROTOCOL,
        "operation":"window.project",
        "payload":{"params":{},"dates":["2026-07-15"]}
    }));
    assert_eq!(response["error"]["code"], "invalid_payload");
    let response = call(json!({
        "protocol":PROTOCOL,
        "operation":"window.project",
        "payload":{"params":{"now":"2026-07-15T12:00:00Z"},"dates":["2026-07-15"]}
    }));
    assert_eq!(response["result"]["dates"][0]["contained"], true);
}
