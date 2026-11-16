//! The two exported mappers must answer the same question over one record.
//!
//! `attribution::message_usage` reads a native history message; the
//! documented statistics reader also exposes `normalize::extract_token_usage`.
//! They used to keep separate alias inventories and had already drifted:
//! Gemini spellings and `totalInputTokens` were counted by one path and
//! dropped by the other. Both now fold through
//! `token_usage_detector::counters`, and this fixture proves it.

use agent_statistics::attribution::message_usage;
use agent_statistics::normalize::extract_token_usage;
use serde_json::{Value, json};

fn assert_parity(record: &Value) {
    let normalized = extract_token_usage(record)
        .unwrap_or_else(|| panic!("normalize refused the fixture: {record}"));
    let attributed = message_usage(record, None)
        .unwrap_or_else(|| panic!("attribution refused the fixture: {record}"));
    assert_eq!(
        attributed.prompt_tokens,
        normalized["promptTokens"].as_u64().unwrap(),
        "prompt tokens disagree: {record}"
    );
    assert_eq!(
        attributed.cached_input_tokens,
        normalized["cachedInputTokens"].as_u64().unwrap(),
        "cached input disagrees: {record}"
    );
    assert_eq!(
        attributed.completion_tokens,
        normalized["completionTokens"].as_u64().unwrap(),
        "completion tokens disagree: {record}"
    );
    assert_eq!(
        attributed.total_tokens,
        normalized["totalTokens"].as_u64().unwrap(),
        "total tokens disagree: {record}"
    );
}

#[test]
fn both_exported_mappers_fold_the_same_alias_inventory() {
    for record in [
        // The spellings the documented statistics reader used to drop.
        json!({"usage": {
            "totalInputTokens": 100,
            "totalOutputTokens": 20,
            "totalTokens": 120
        }}),
        json!({"usage": {
            "promptTokenCount": 100,
            "cachedContentTokenCount": 40,
            "candidatesTokenCount": 12,
            "thoughtsTokenCount": 3,
            "totalTokenCount": 115
        }}),
        // Additive cache categories outside the base count.
        json!({"usage": {
            "input_tokens": 10,
            "cache_read_input_tokens": 30,
            "cache_creation_input_tokens": 5,
            "output_tokens": 8
        }}),
        // Kimi's flat additive spellings.
        json!({"usage": {
            "input_other": 80,
            "input_cache_read": 20,
            "input_cache_creation": 5,
            "output": 15
        }}),
        // The normalized OpenCode shape: nested cache and bare reasoning.
        json!({"usage": {
            "input": 10,
            "output": 4,
            "reasoning": 2,
            "cache": {"read": 3, "write": 1}
        }}),
        // A reported total below the folded parts reconciles the same way.
        json!({"usage": {
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 110
        }}),
        // A nested cached subset inside the base count.
        json!({"usage": {
            "prompt_tokens": 12,
            "prompt_tokens_details": {"cached_tokens": 4},
            "completion_tokens": 3,
            "total_tokens": 15
        }}),
        // Numeric text, an accepted spelling in both readers.
        json!({"usage": {
            "prompt_tokens": "8",
            "completion_tokens": 7,
            "total_tokens": 10
        }}),
    ] {
        assert_parity(&record);
    }
}

#[test]
fn both_exported_mappers_refuse_the_same_unusable_record() {
    for record in [
        json!({"usage": {"prompt_tokens": null, "completion_tokens": 2}}),
        json!({"usage": {"prompt_tokens": 10, "cache_read_input_tokens": "n/a"}}),
        json!({"usage": {"prompt_tokens": 10, "completion_tokens": "unknown"}}),
        json!({"usage": {"prompt_tokens": u64::MAX, "cache_read_input_tokens": 1}}),
        json!({"usage": {"prompt_tokens": 0, "completion_tokens": 0}}),
    ] {
        assert!(
            extract_token_usage(&record).is_none(),
            "normalize should refuse {record}"
        );
        assert!(
            message_usage(&record, None).is_none(),
            "attribution should refuse {record}"
        );
    }
}
