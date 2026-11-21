//! A host reader that fails must be visible in the scan report: the agent is
//! skipped with a warning, never emitted as an all-zero summary that reads
//! like "this agent used nothing".

use agent_statistics::contract::AgentDef;
use agent_statistics::registry::EmptyModelRegistry;
use agent_statistics::{StatisticsHost, install_host, scan};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const READER_PATH: &str = "fixtures/unreadable/history.jsonl";

fn install_failing_host() {
    let _ = install_host(StatisticsHost {
        supported_agents: || {
            vec![
                AgentDef {
                    id: "unreadable",
                    label: "Unreadable",
                },
                AgentDef {
                    id: "readable",
                    label: "Readable",
                },
            ]
        },
        summarize_agent_history: |def, _, _, _| match def.id {
            "unreadable" => Err(anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "reader io failure",
            ))
            .context(format!("opening {READER_PATH}"))),
            _ => Ok(Default::default()),
        },
        target_status: |_, _| BTreeMap::new(),
        model_registry_snapshot: |_| Arc::new(EmptyModelRegistry),
    });
}

fn temp_root(label: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "metera-command-reader-{label}-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("temp root");
    root
}

#[test]
fn a_failed_agent_reader_is_reported_as_skipped_not_as_zero_usage() {
    install_failing_host();
    let state = temp_root("state");
    let report = scan(&json!({
        "stateRoot": state.to_string_lossy(),
        "now": "2026-07-10T12:00:00Z"
    }))
    .expect("scan completes around the failed reader");

    let agents = report["agents"].as_array().expect("agents");
    let unreadable = agents
        .iter()
        .find(|agent| agent["agentId"] == "unreadable")
        .expect("failing agent is still listed");
    let skipped = unreadable["sources"]["skipped"]
        .as_array()
        .expect("skipped list");
    assert_eq!(skipped.len(), 1, "the failed read is named: {unreadable}");
    assert_eq!(skipped[0]["code"], "agent_history_read_failed");
    assert_eq!(skipped[0]["agentId"], "unreadable");
    assert_eq!(unreadable["confidence"], "unavailable");
    assert_eq!(
        unreadable["sources"]["historyRoots"]
            .as_array()
            .map(Vec::len),
        Some(0),
        "a failed reader contributes no source path"
    );

    let warnings: &Vec<Value> = report["warnings"].as_array().expect("warnings");
    let failure_warning = warnings
        .iter()
        .find(|warning| {
            warning["code"] == "agent_history_read_failed" && warning["agentId"] == "unreadable"
        })
        .expect("the failure is not silent");
    assert_eq!(
        failure_warning["reason"], "history_permission_denied",
        "the warning names a stable failure class: {failure_warning}"
    );
    assert!(
        !report.to_string().contains(READER_PATH),
        "the reader's raw error text never reaches the report: {report}"
    );

    let readable = agents
        .iter()
        .find(|agent| agent["agentId"] == "readable")
        .expect("readable agent");
    assert_eq!(
        readable["sources"]["skipped"].as_array().map(Vec::len),
        Some(0),
        "a healthy reader is not marked skipped"
    );

    let _ = std::fs::remove_dir_all(state);
}
