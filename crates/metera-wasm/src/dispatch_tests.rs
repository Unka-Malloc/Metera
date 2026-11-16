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
    for request in [json!([]), json!(["metera.kernel.v1", "describe", {}])] {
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
