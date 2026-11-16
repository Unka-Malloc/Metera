//! Cross-dialect deduplication and aggregation regression tests.
//!
//! The same call can arrive twice: once as an ACOP transcript record read by
//! `acop-usage-source`, and once as a gateway-forwarded metric record in a
//! different shape. These tests drive the real acquisition, binding, journal
//! and retained-report layers and prove that the host-issued measurement
//! identity — not the payload spelling — decides what is one measurement.

use acop::codec::SessionRef;
use acop::{CapabilityMatrix, Codec, HistoryRoot, SessionEntry, TranscriptUsage, UsageTemporality};
use acop_usage_source::TranscriptSource;
use agent_statistics::contract::{
    AGENT_USAGE_MODE, AGENT_USAGE_SCHEMA_VERSION, AGENT_USAGE_TOKEN_SOURCE_MODE, AgentDef,
};
use agent_statistics::journal::{EventOutcome, FactOutcome, SettlementEligibility};
use agent_statistics::persistence::{persist_report, read_retained_reports};
use agent_statistics::registry::EmptyModelRegistry;
use agent_statistics::source_host::UsageSourceHost;
use agent_statistics::transcript::{
    TRANSCRIPT_SCOPE, collect_transcript_session_measured, transcript_binding,
};
use agent_statistics::{StatisticsHost, install_host};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use token_usage_detector::SourceBinding;
use token_usage_detector::metrics;
use token_usage_detector::normalize::{FieldMapping, MetricFieldMapping};
use token_usage_detector::usage::{Quality, Temporality};

const SPEC: TranscriptUsage = TranscriptUsage {
    root: "synthetic-session-store",
    record: Some(("type", "usage_record")),
    container: "payload.usage",
    input: &["input_tokens"],
    cached: &[],
    output: &["output_tokens"],
    total: &[],
    temporality: UsageTemporality::Delta,
};

struct TranscriptCodec;

impl Codec for TranscriptCodec {
    fn id(&self) -> &'static str {
        "synthetic"
    }
    fn history(&self) -> Vec<HistoryRoot> {
        Vec::new()
    }
    fn session_kinds(&self) -> &'static [&'static str] {
        &["synthetic-session-store"]
    }
    fn capabilities(&self) -> &'static CapabilityMatrix {
        &CapabilityMatrix::READ_ONLY
    }
    fn transcript_usage(&self) -> Option<TranscriptUsage> {
        Some(SPEC)
    }
    fn decode(&self, _path: &Path) -> acop::Result<acop::codec::Decoded> {
        unreachable!("file-backed sessions are line-read")
    }
    fn encode(&self, _conversation: &acop::Conversation) -> acop::Result<acop::codec::Encoded> {
        unreachable!("read-only")
    }
    fn store_path(
        &self,
        _home: &Path,
        _conversation: &acop::Conversation,
    ) -> acop::Result<PathBuf> {
        unreachable!("read-only")
    }
    fn redact_line(&self, _line: &Value, _pattern: &str) -> Option<Value> {
        unreachable!("read-only")
    }
}

fn temp_root(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "metera-cross-dialect-{label}-{}-{nonce}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// A fresh instant inside the journal's admission window.
fn observed_at() -> String {
    (OffsetDateTime::now_utc() - time::Duration::hours(1))
        .format(&Rfc3339)
        .expect("rfc3339")
}

fn write_session(root: &Path, records: &[(u64, u64)]) -> SessionEntry {
    std::fs::create_dir_all(root).expect("session root");
    let session_path = root.join("session-1.jsonl");
    let body: String = records
        .iter()
        .map(|(input, output)| {
            format!(
                "{{\"type\":\"usage_record\",\"payload\":{{\"usage\":{{\"input_tokens\":{input},\"output_tokens\":{output}}}}}}}\n"
            )
        })
        .collect();
    std::fs::write(&session_path, body).expect("session fixture");
    SessionEntry {
        session: SessionRef {
            id: "session-1".to_owned(),
            path: session_path,
            key: None,
            parent: None,
        },
        kind: "synthetic-session-store",
    }
}

/// The host's correlation for one transcript record: the transcript line's
/// stable ordinal names the call the gateway forwards too.
fn transcript_measurement(payload: &Value) -> Option<String> {
    let observation_id = payload.get("observationId")?.as_str()?;
    let ordinal = observation_id.rsplit_once("#L")?.1;
    Some(format!("call:session-1:{ordinal}"))
}

/// The gateway dialect: a differently shaped record mapped through the
/// normalizer, bound to the same host-issued measurement.
fn gateway_observation(
    binding: &SourceBinding,
    event_id: &str,
    measurement: &str,
    observed_at: &str,
    input: u64,
    output: u64,
) -> token_usage_detector::binding::BoundObservation {
    let mapping = FieldMapping {
        observation_id: "eventId".to_owned(),
        observed_at: "observedAt".to_owned(),
        scope_ref: Some("scope".to_owned()),
        metrics: BTreeMap::from([
            (
                "tokens.input".to_owned(),
                MetricFieldMapping::new(
                    metrics::TOKENS_INPUT,
                    "tokens",
                    Temporality::Delta,
                    Quality::Reported,
                ),
            ),
            (
                "tokens.output".to_owned(),
                MetricFieldMapping::new(
                    metrics::TOKENS_OUTPUT,
                    "tokens",
                    Temporality::Delta,
                    Quality::Reported,
                ),
            ),
        ]),
        ..FieldMapping::default()
    };
    let record = json!({
        "eventId": event_id,
        "observedAt": observed_at,
        "scope": TRANSCRIPT_SCOPE,
        "tokens": {"input": input, "output": output},
    });
    mapping
        .normalize(&record, binding, Some(measurement))
        .expect("gateway record maps")
        .expect("gateway record carries metrics")
}

fn install_report_host() {
    let _ = install_host(StatisticsHost {
        supported_agents: || {
            vec![AgentDef {
                id: "synthetic",
                label: "Synthetic",
            }]
        },
        summarize_agent_history: |_, _, _, _| Ok(Default::default()),
        target_status: |_, _| BTreeMap::new(),
        model_registry_snapshot: |_| Arc::new(EmptyModelRegistry),
    });
}

fn retained_report(total_input: u64, total_output: u64, generated_at: &str) -> Value {
    json!({
        "schemaVersion": AGENT_USAGE_SCHEMA_VERSION,
        "mode": AGENT_USAGE_MODE,
        "tokenSourceMode": AGENT_USAGE_TOKEN_SOURCE_MODE,
        "generatedAt": generated_at,
        "summary": {
            "agentCount": 1,
            "promptTokens": total_input,
            "completionTokens": total_output,
            "totalTokens": total_input + total_output,
        },
        "agents": [{
            "agentId": "synthetic",
            "history": {
                "promptTokens": total_input,
                "completionTokens": total_output,
                "totalTokens": total_input + total_output,
                "tokenSourceBuckets": {},
                "tokenSourceBreakdown": {"explicitRecords": 1},
            }
        }]
    })
}

#[test]
fn a_gateway_forward_of_the_same_call_settles_once_and_keeps_agent_attribution() {
    let root = temp_root("dedup");
    let entry = write_session(&root, &[(300, 40), (120, 10)]);
    let at = observed_at();
    let params = json!({"stateRoot": root.to_string_lossy()});
    let mut host = UsageSourceHost::open(&params).expect("host");
    let transcript_admission = host.admit_source(
        transcript_binding("synthetic", "instance-1", "epoch-1", &[TRANSCRIPT_SCOPE])
            .expect("binding"),
        SettlementEligibility::SettlementEligible,
    );
    let source = TranscriptSource::of(&TranscriptCodec).expect("declared transcript usage");

    let report = collect_transcript_session_measured(
        &mut host,
        &transcript_admission,
        &source,
        &entry,
        TRANSCRIPT_SCOPE,
        &at,
        transcript_measurement,
    )
    .expect("transcript collect");
    assert_eq!(report.ingest.accepted, 2);
    assert!(report.ingest.refused.is_empty(), "{report:?}");
    assert_eq!(
        host.read(None, 100).expect("facts").facts.len(),
        4,
        "two records carry two metrics each"
    );
    assert_eq!(
        host.settled_total(TRANSCRIPT_SCOPE, metrics::TOKENS_INPUT)
            .expect("input total")
            .as_deref(),
        Some("420")
    );
    assert_eq!(
        host.settled_total(TRANSCRIPT_SCOPE, metrics::TOKENS_OUTPUT)
            .expect("output total")
            .as_deref(),
        Some("50")
    );

    // A different transport delivers the same two calls in its own dialect.
    let gateway_binding = SourceBinding::new(
        "source:example.gateway#1",
        "example.gateway",
        "instance-1",
        1,
        "gateway-epoch-1",
        [TRANSCRIPT_SCOPE],
    )
    .expect("gateway binding");
    let gateway_admission = host.admit_source(
        gateway_binding.clone(),
        SettlementEligibility::SettlementEligible,
    );
    for (ordinal, (input, output)) in [(300, 40), (120, 10)].iter().enumerate() {
        let bound = gateway_observation(
            &gateway_binding,
            &format!("gateway-{ordinal}"),
            &format!("call:session-1:{ordinal}"),
            &at,
            *input,
            *output,
        );
        let settled = host
            .admit_observation(&gateway_admission, &bound)
            .expect("gateway forward settles");
        assert_eq!(
            settled.outcome,
            EventOutcome::Settled,
            "the gateway owns its own event, but the measurement is already settled"
        );
        assert!(
            settled
                .facts
                .iter()
                .all(|fact| fact.outcome == FactOutcome::Unchanged)
        );
    }

    let facts = host.read(None, 100).expect("facts").facts;
    assert_eq!(facts.len(), 4, "the forwarded events wrote no new facts");
    assert!(
        facts
            .iter()
            .all(|fact| fact.source_ref == "source:acop-transcript#synthetic"),
        "the first settlement keeps attribution even when another transport replays it"
    );
    assert!(
        facts.iter().any(|fact| {
            fact.fact_id
                == format!(
                    "{TRANSCRIPT_SCOPE}#measurement:call:session-1:0#{}",
                    metrics::TOKENS_INPUT
                )
        }),
        "the host-issued measurement, not the transport, keys the fact"
    );
    assert_eq!(
        host.settled_total(TRANSCRIPT_SCOPE, metrics::TOKENS_INPUT)
            .expect("input total")
            .as_deref(),
        Some("420")
    );

    // Replaying the agent log itself is idempotent too.
    let replay = collect_transcript_session_measured(
        &mut host,
        &transcript_admission,
        &source,
        &entry,
        TRANSCRIPT_SCOPE,
        &at,
        transcript_measurement,
    )
    .expect("transcript replay");
    assert!(replay.ingest.events.iter().all(|event| {
        event.outcome == EventOutcome::Replayed
            && event
                .facts
                .iter()
                .all(|fact| fact.outcome == FactOutcome::Unchanged)
    }));
    assert_eq!(
        host.read(None, 100).expect("facts").facts.len(),
        4,
        "a replay after a cross-source dedup still writes nothing"
    );

    // The settled facts survive reopening the journal.
    drop(host);
    let reopened = UsageSourceHost::open(&params).expect("reopened host");
    assert_eq!(
        reopened
            .settled_total(TRANSCRIPT_SCOPE, metrics::TOKENS_INPUT)
            .expect("durable input total")
            .as_deref(),
        Some("420")
    );
    assert_eq!(
        reopened
            .settled_total(TRANSCRIPT_SCOPE, metrics::TOKENS_OUTPUT)
            .expect("durable output total")
            .as_deref(),
        Some("50")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn distinct_measurements_still_accumulate_and_the_retained_report_keeps_the_deduped_total() {
    let root = temp_root("aggregate");
    let entry = write_session(&root, &[(10, 1)]);
    let at = observed_at();
    let params = json!({"stateRoot": root.to_string_lossy()});
    let mut host = UsageSourceHost::open(&params).expect("host");
    let transcript_admission = host.admit_source(
        transcript_binding("synthetic", "instance-1", "epoch-1", &[TRANSCRIPT_SCOPE])
            .expect("binding"),
        SettlementEligibility::SettlementEligible,
    );
    let source = TranscriptSource::of(&TranscriptCodec).expect("declared transcript usage");
    let report = collect_transcript_session_measured(
        &mut host,
        &transcript_admission,
        &source,
        &entry,
        TRANSCRIPT_SCOPE,
        &at,
        transcript_measurement,
    )
    .expect("transcript collect");
    assert_eq!(report.ingest.accepted, 1);

    let gateway_binding = SourceBinding::new(
        "source:example.gateway#1",
        "example.gateway",
        "instance-1",
        1,
        "gateway-epoch-1",
        [TRANSCRIPT_SCOPE],
    )
    .expect("gateway binding");
    let gateway_admission = host.admit_source(
        gateway_binding.clone(),
        SettlementEligibility::SettlementEligible,
    );
    // Two gateway-only calls carry the same numbers as the transcript record
    // but different host-issued measurements: they are different calls and
    // must both count.
    for (ordinal, measurement) in ["call:session-1:10", "call:session-1:11"]
        .iter()
        .enumerate()
    {
        let bound = gateway_observation(
            &gateway_binding,
            &format!("gateway-only-{ordinal}"),
            measurement,
            &at,
            10,
            1,
        );
        let settled = host
            .admit_observation(&gateway_admission, &bound)
            .expect("gateway call settles");
        assert_eq!(settled.outcome, EventOutcome::Settled);
        assert!(
            settled
                .facts
                .iter()
                .all(|fact| fact.outcome == FactOutcome::Inserted)
        );
    }
    assert_eq!(
        host.settled_total(TRANSCRIPT_SCOPE, metrics::TOKENS_INPUT)
            .expect("input total")
            .as_deref(),
        Some("30"),
        "three distinct calls of ten input tokens each"
    );
    assert_eq!(
        host.settled_total(TRANSCRIPT_SCOPE, metrics::TOKENS_OUTPUT)
            .expect("output total")
            .as_deref(),
        Some("3")
    );

    // The retained report is the consumer surface: it is built from the
    // journal's own totals, persisted through collection-store, and must
    // carry the deduped aggregate rather than a sum of the two transports.
    install_report_host();
    let settled_input: u64 = host
        .settled_total(TRANSCRIPT_SCOPE, metrics::TOKENS_INPUT)
        .expect("input total")
        .expect("input number")
        .parse()
        .expect("input counter");
    let settled_output: u64 = host
        .settled_total(TRANSCRIPT_SCOPE, metrics::TOKENS_OUTPUT)
        .expect("output total")
        .expect("output number")
        .parse()
        .expect("output counter");
    persist_report(
        &params,
        &retained_report(settled_input, settled_output, "2026-11-15T00:00:00Z"),
    )
    .expect("retain first report");
    // Replay the duplicate transports; totals and the report stay unchanged.
    collect_transcript_session_measured(
        &mut host,
        &transcript_admission,
        &source,
        &entry,
        TRANSCRIPT_SCOPE,
        &at,
        transcript_measurement,
    )
    .expect("transcript replay");
    for ordinal in 0..2 {
        let bound = gateway_observation(
            &gateway_binding,
            &format!("gateway-only-{ordinal}"),
            &format!("call:session-1:{}", 10 + ordinal),
            &at,
            10,
            1,
        );
        let settled = host
            .admit_observation(&gateway_admission, &bound)
            .expect("gateway replay");
        assert_eq!(settled.outcome, EventOutcome::Replayed);
    }
    persist_report(
        &params,
        &retained_report(settled_input, settled_output, "2026-11-15T00:00:01Z"),
    )
    .expect("retain second report");

    let retained = read_retained_reports(&params, None, 10, &EmptyModelRegistry).expect("retained");
    assert_eq!(retained.len(), 2);
    assert_eq!(
        retained[0]["summary"]["totalTokens"], 33,
        "the latest retained report carries one settlement per call"
    );
    assert_eq!(retained[0]["agents"][0]["agentId"], "synthetic");
    assert_eq!(
        retained[0]["agents"][0]["history"]["totalTokens"], 33,
        "the retained agent history carries one settlement per call"
    );

    let _ = std::fs::remove_dir_all(&root);
}
