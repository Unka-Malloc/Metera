//! Agent-side transcript collection wired through the standard source
//! entry: `acop-usage-source` reads declared counters out of ACOP
//! transcripts, and this module pushes the resulting payloads through
//! `usage.publish` exactly like any other source — bound by the host's
//! admission, never self-asserted.
//!
//! The binding minted here names the codec as the source: one binding per
//! agent codec, one epoch per collector run, scopes the host grants.

use acativa::usage_ledger::LedgerError;
use acop::SessionEntry;
use acop_usage_source::{ReadCheckpoint, ReadStats, TranscriptSource};
use anyhow::{Context, Result};
use serde_json::Value;
use token_usage_detector::collection::PublishBatch;
use token_usage_detector::{RecoveryAction, SourceBinding};

use crate::journal::{IngestReport, SourceAdmission};
use crate::source_host::UsageSourceHost;

/// The extension id transcript collection settles under — one logical
/// producer no matter which codec read the store.
pub const TRANSCRIPT_EXTENSION_ID: &str = "acop.transcript";

/// The scope transcript observations settle under: the aggregate range a
/// host grants when it collects agent-side counters.
pub const TRANSCRIPT_SCOPE: &str = "agent:transcripts";

/// The binding one codec's transcript collection presents — the source
/// identity names the codec so facts stay attributable to the store they
/// came from; epoch and scopes are the host's facts, supplied by the
/// caller the way the transport would.
pub fn transcript_binding(
    codec_id: &str,
    instance_id: &str,
    source_epoch: &str,
    scope_grants: &[&str],
) -> Result<SourceBinding> {
    SourceBinding::new(
        format!("source:acop-transcript#{codec_id}"),
        TRANSCRIPT_EXTENSION_ID,
        instance_id,
        1,
        source_epoch,
        scope_grants.iter().copied(),
    )
    .context("transcript source binding")
}

/// The settled ingest plus the store defects the read observed.
#[derive(Debug)]
pub struct TranscriptReport {
    /// The journal-side result: accepted, refused, events and cursor.
    pub ingest: IngestReport,
    /// Store lines the read could not decode — a store defect the caller
    /// must see, since swallowing it would read as "no usage".
    pub skipped_lines: usize,
    /// Store lines refused because one exceeded the source's bounded line
    /// allocation. The pathologically large line is skipped; the healthy
    /// tail still settles.
    pub oversized_lines: usize,
    /// The persisted checkpoint no longer matched the store, so this read
    /// replayed the session from the beginning.
    pub rescanned: bool,
    /// Legacy `session#<digits>` ids retired before this settle — the
    /// one-time cutover clearing pre-marker identities; nonzero once
    /// per journal, always zero after.
    pub retired: u64,
    /// The position persisted for the next collection of this session and
    /// epoch.
    pub checkpoint: ReadCheckpoint,
}

/// Collect one session's declared counters into the journal.
///
/// The epoch and scope inside each payload are the admission's own: the
/// payload carries what the host bound, never a second opinion about who
/// produced it. The read streams publish-sized batches and each batch
/// commits in its own bounded transaction (`publish_all`) — a long
/// session never pins the WAL for its whole read. `skipped_lines`,
/// `oversized_lines` and `rescanned` stay visible to the caller:
/// undecodable store lines are the store's defect, an oversized line is
/// skipped rather than truncating the healthy tail, and a changed prefix
/// is an explicit replay rather than an invented increment. The read
/// resumes from the checkpoint persisted for `(source_ref, session,
/// source_epoch)`, so a growing transcript costs the new tail instead of a
/// reparse of everything already settled. Before the first batch commits, the
/// source's unversioned `session#<digits>` ids — from any pre-marker id
/// scheme — are retired once per journal, so the versioned
/// `session#L<line>` identities settling here never collide or coexist
/// with them.
pub fn collect_transcript_session(
    host: &mut UsageSourceHost,
    admission: &SourceAdmission,
    source: &TranscriptSource<'_>,
    entry: &SessionEntry,
    scope_ref: &str,
    fallback_observed_at: &str,
) -> Result<TranscriptReport> {
    collect_transcript_session_measured(
        host,
        admission,
        source,
        entry,
        scope_ref,
        fallback_observed_at,
        |_| None,
    )
}

/// Collect one session's declared counters into the journal, naming for
/// every payload the host-issued logical measurement it reports.
///
/// The correlation is the host's fact, never the payload's: when a gateway
/// forwards the same call the agent log already recorded, the host returns
/// the same reference for both reports and the journal settles them into one
/// fact instead of billing the session twice. `None` leaves the payload keyed
/// by its own observation identity, exactly like
/// [`collect_transcript_session`].
pub fn collect_transcript_session_measured<F>(
    host: &mut UsageSourceHost,
    admission: &SourceAdmission,
    source: &TranscriptSource<'_>,
    entry: &SessionEntry,
    scope_ref: &str,
    fallback_observed_at: &str,
    measurement_of: F,
) -> Result<TranscriptReport>
where
    F: Fn(&Value) -> Option<String>,
{
    let stats = std::cell::Cell::new(ReadStats::default());
    let checkpoint_key = checkpoint_key(
        &admission.binding().source_ref,
        &entry.session.id,
        &admission.binding().source_epoch,
    );
    let start = host
        .metadata(&checkpoint_key)
        .ok()
        .flatten()
        .and_then(|value| decode_checkpoint(&value));
    // The codec's own error (path and cause) rides the report's context
    // through this cell — the ledger surface itself carries only the
    // refusal vocabulary, never a filesystem path.
    let read_cause = std::cell::RefCell::new(None::<acop::Error>);
    let batches = source
        .payload_batches_from(
            entry,
            &admission.binding().source_epoch,
            scope_ref,
            fallback_observed_at,
            &stats,
            start.as_ref(),
        )
        .map(|batch| {
            batch
                .map_err(|error| {
                    // A missing or unreadable store is a permanent input
                    // defect; a mid-read io failure is transient like any
                    // storage call.
                    let retryable = match &error {
                        acop::Error::Io { source, .. } => !matches!(
                            source.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                        ),
                        _ => false,
                    };
                    let action = match retryable {
                        true => RecoveryAction::RetryAfterRecovery,
                        false => RecoveryAction::CorrectRequest,
                    };
                    *read_cause.borrow_mut() = Some(error);
                    LedgerError {
                        code: "transcript_read_failed".into(),
                        stage: "acop.transcript".into(),
                        retryable,
                        recovery: action.wire().to_owned(),
                    }
                })
                .and_then(|observations| {
                    PublishBatch::new(observations).map_err(|_| {
                        LedgerError::refused("acop.transcript", "transcript_batch_invalid")
                    })
                })
        });
    let retired = host
        .retire_transcript_ids("source:acop-transcript#*", scope_ref)
        .map_err(anyhow::Error::new)
        .with_context(|| format!("transcript session `{}`", entry.session.id))?;
    let ingest =
        match host.publish_all_measured(admission, batches, |_, payload| measurement_of(payload)) {
            Ok(report) => report,
            Err(error) => match read_cause.borrow_mut().take() {
                Some(cause) => return Err(anyhow::Error::new(error).context(format!("{cause}"))),
                None => {
                    return Err(error)
                        .with_context(|| format!("transcript session `{}`", entry.session.id));
                }
            },
        };
    let stats = stats.get();
    let checkpoint = stats.checkpoint(start.as_ref());
    // Persist only after the publish succeeded: every earlier batch is
    // durable then, and a failed publish leaves the old checkpoint so the
    // replay dedup decides what still settles. A crash between the last
    // batch commit and this write costs one replay, never a gap.
    host.set_metadata(&checkpoint_key, &encode_checkpoint(&checkpoint))
        .map_err(anyhow::Error::new)
        .with_context(|| format!("transcript checkpoint for `{}`", entry.session.id))?;
    Ok(TranscriptReport {
        ingest,
        skipped_lines: stats.skipped_lines,
        oversized_lines: stats.oversized_lines,
        rescanned: stats.rescanned,
        retired,
        checkpoint,
    })
}

/// The metadata key one session's checkpoint lives under. The identity is the
/// journal's own `(source_ref, session, source_epoch)`: two codecs reading a
/// session with the same id and epoch are distinct sources, so one source's
/// position must never become the other's. The epoch is part of the key: a
/// replaced store generation starts from its own beginning.
fn checkpoint_key(source_ref: &str, session_id: &str, source_epoch: &str) -> String {
    let scope = serde_json::to_string(&[source_ref, session_id, source_epoch]).unwrap_or_default();
    format!("transcript_checkpoint:{scope}")
}

fn encode_checkpoint(checkpoint: &ReadCheckpoint) -> String {
    serde_json::json!({
        "byteOffset": checkpoint.byte_offset,
        "lineOrdinal": checkpoint.line_ordinal,
        "prefixDigest": checkpoint.digest_hex(),
    })
    .to_string()
}

fn decode_checkpoint(value: &str) -> Option<ReadCheckpoint> {
    let value: Value = serde_json::from_str(value).ok()?;
    ReadCheckpoint::from_hex(
        value.get("byteOffset")?.as_u64()?,
        value.get("lineOrdinal")?.as_u64()?,
        value.get("prefixDigest")?.as_str()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use acop::codec::SessionRef;
    use acop::{CapabilityMatrix, Codec, HistoryRoot, TranscriptUsage, UsageTemporality};
    use serde_json::json;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use token_usage_detector::collection::MAX_BATCH_OBSERVATIONS;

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

    struct StubCodec;
    impl Codec for StubCodec {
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

    #[test]
    fn transcript_counters_settle_into_the_journal() {
        let dir = std::env::temp_dir().join(format!("metera-transcript-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_path = dir.join("session-1.jsonl");
        std::fs::write(
            &session_path,
            "{\"type\":\"usage_record\",\"payload\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":4}}}\n",
        )
        .unwrap();
        let entry = SessionEntry {
            session: SessionRef {
                id: "session-1".to_owned(),
                path: session_path,
                key: None,
                parent: None,
            },
            kind: "synthetic-session-store",
        };
        let mut host =
            UsageSourceHost::open(&json!({"stateRoot": dir.to_string_lossy()})).expect("host");
        let binding = transcript_binding("synthetic", "pid-test", "epoch-1", &[TRANSCRIPT_SCOPE])
            .expect("binding");
        let admission = host.admit_source(
            binding,
            crate::journal::SettlementEligibility::SettlementEligible,
        );
        let source = TranscriptSource::of(&StubCodec).expect("spec declared");
        let report = collect_transcript_session(
            &mut host,
            &admission,
            &source,
            &entry,
            TRANSCRIPT_SCOPE,
            "2026-11-02T00:00:00Z",
        )
        .expect("collect");
        assert_eq!(report.ingest.accepted, 1);
        assert_eq!(report.skipped_lines, 0);
        assert_eq!(report.oversized_lines, 0);
        assert!(!report.rescanned);
        assert_eq!(report.checkpoint.line_ordinal, 1);
        assert!(report.ingest.refused.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_growing_session_resumes_from_its_persisted_checkpoint() {
        let dir = std::env::temp_dir().join(format!("metera-transcript-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_path = dir.join("session-1.jsonl");
        let first = "{\"type\":\"usage_record\",\"payload\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":4}}}\n";
        let second = "{\"type\":\"usage_record\",\"payload\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n";
        std::fs::write(&session_path, first).unwrap();
        let entry = SessionEntry {
            session: SessionRef {
                id: "session-1".to_owned(),
                path: session_path.clone(),
                key: None,
                parent: None,
            },
            kind: "synthetic-session-store",
        };
        let mut host =
            UsageSourceHost::open(&json!({"stateRoot": dir.to_string_lossy()})).expect("host");
        let binding = transcript_binding("synthetic", "pid-test", "epoch-1", &[TRANSCRIPT_SCOPE])
            .expect("binding");
        let admission = host.admit_source(
            binding,
            crate::journal::SettlementEligibility::SettlementEligible,
        );
        let source = TranscriptSource::of(&StubCodec).expect("spec declared");
        let first_report = collect_transcript_session(
            &mut host,
            &admission,
            &source,
            &entry,
            TRANSCRIPT_SCOPE,
            "2026-11-02T00:00:00Z",
        )
        .expect("first collect");
        assert_eq!(first_report.ingest.accepted, 1);
        assert_eq!(first_report.checkpoint.line_ordinal, 1);
        assert!(!first_report.rescanned);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&session_path)
            .unwrap()
            .write_all(second.as_bytes())
            .unwrap();
        let resumed = collect_transcript_session(
            &mut host,
            &admission,
            &source,
            &entry,
            TRANSCRIPT_SCOPE,
            "2026-11-02T00:00:00Z",
        )
        .expect("resumed collect");
        assert_eq!(resumed.ingest.accepted, 1, "only the appended line is read");
        assert!(!resumed.rescanned);
        assert_eq!(resumed.checkpoint.line_ordinal, 2);

        // A rewritten prefix is a rescan, not a silent increment.
        let rewritten = first.replace("\"input_tokens\":11", "\"input_tokens\":13");
        assert_eq!(rewritten.len(), first.len());
        std::fs::write(&session_path, [rewritten.as_str(), second].concat()).unwrap();
        let rescanned = collect_transcript_session(
            &mut host,
            &admission,
            &source,
            &entry,
            TRANSCRIPT_SCOPE,
            "2026-11-02T00:00:00Z",
        )
        .expect("rescan");
        assert!(rescanned.rescanned, "the changed prefix is reported");
        assert_eq!(rescanned.ingest.accepted, 2, "every record is replayed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkpoints_are_scoped_by_source_ref_not_session_id_alone() {
        let dir = std::env::temp_dir().join(format!("metera-transcript-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_path = dir.join("session-1.jsonl");
        std::fs::write(
            &session_path,
            concat!(
                "{\"type\":\"usage_record\",\"payload\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":4}}}\n",
                "{\"type\":\"usage_record\",\"payload\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n",
            ),
        )
        .unwrap();
        let entry = SessionEntry {
            session: SessionRef {
                id: "shared-session".to_owned(),
                path: session_path,
                key: None,
                parent: None,
            },
            kind: "synthetic-session-store",
        };
        let mut host =
            UsageSourceHost::open(&json!({"stateRoot": dir.to_string_lossy()})).expect("host");
        let source = TranscriptSource::of(&StubCodec).expect("spec declared");
        // Same session id, same epoch, two distinct source identities — the
        // shape that collides when the key omits source_ref.
        let first_binding = transcript_binding(
            "synthetic-first",
            "pid-test",
            "epoch-1",
            &[TRANSCRIPT_SCOPE],
        )
        .expect("first binding");
        let first = host.admit_source(
            first_binding,
            crate::journal::SettlementEligibility::SettlementEligible,
        );
        let second_binding = transcript_binding(
            "synthetic-second",
            "pid-test",
            "epoch-1",
            &[TRANSCRIPT_SCOPE],
        )
        .expect("second binding");
        let second = host.admit_source(
            second_binding,
            crate::journal::SettlementEligibility::SettlementEligible,
        );

        let first_report = collect_transcript_session(
            &mut host,
            &first,
            &source,
            &entry,
            TRANSCRIPT_SCOPE,
            "2026-11-02T00:00:00Z",
        )
        .expect("first collect");
        assert_eq!(first_report.ingest.accepted, 2);
        assert_eq!(first_report.checkpoint.line_ordinal, 2);

        let second_report = collect_transcript_session(
            &mut host,
            &second,
            &source,
            &entry,
            TRANSCRIPT_SCOPE,
            "2026-11-02T00:00:00Z",
        )
        .expect("second collect");
        assert_eq!(
            second_report.ingest.accepted, 2,
            "a distinct source starts from its own beginning"
        );
        assert!(!second_report.rescanned);
        assert_eq!(second_report.checkpoint.line_ordinal, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unversioned_ids_are_retired_before_the_versioned_settle() {
        let dir = std::env::temp_dir().join(format!("metera-transcript-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_path = dir.join("session-1.jsonl");
        std::fs::write(
            &session_path,
            "{\"type\":\"usage_record\",\"payload\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":4}}}\n",
        )
        .unwrap();
        let entry = SessionEntry {
            session: SessionRef {
                id: "session-1".to_owned(),
                path: session_path,
                key: None,
                parent: None,
            },
            kind: "synthetic-session-store",
        };
        let mut host =
            UsageSourceHost::open(&json!({"stateRoot": dir.to_string_lossy()})).expect("host");
        // A journal already holding the pre-marker `session-1#0` — the
        // upgrade path the cutover exists for.
        let binding = transcript_binding("synthetic", "pid-test", "epoch-0", &[TRANSCRIPT_SCOPE])
            .expect("binding");
        let admission = host.admit_source(
            binding,
            crate::journal::SettlementEligibility::SettlementEligible,
        );
        let legacy = serde_json::json!({
            "schema": "metera.usage-observation.v1",
            "observationId": "session-1#0",
            "revision": 1,
            "sourceEpoch": "epoch-0",
            "scopeRef": TRANSCRIPT_SCOPE,
            "observedAt": "2026-11-01T00:00:00Z",
            "operation": "upsert",
            "metrics": {
                "metera.tokens.input": {"value": "9", "unit": "tokens", "temporality": "delta", "quality": "reported"}
            },
        });
        let seeded = host
            .publish(&admission, &PublishBatch::new(vec![legacy]).expect("batch"))
            .expect("legacy settle");
        assert!(seeded.refused.is_empty(), "{seeded:?}");
        let binding = transcript_binding("synthetic", "pid-test", "epoch-1", &[TRANSCRIPT_SCOPE])
            .expect("binding");
        let admission = host.admit_source(
            binding,
            crate::journal::SettlementEligibility::SettlementEligible,
        );
        let source = TranscriptSource::of(&StubCodec).expect("spec declared");
        let report = collect_transcript_session(
            &mut host,
            &admission,
            &source,
            &entry,
            TRANSCRIPT_SCOPE,
            "2026-11-02T00:00:00Z",
        )
        .expect("collect");
        assert_eq!(report.retired, 2, "one fact and one event retired");
        assert_eq!(report.ingest.accepted, 1);
        assert!(report.ingest.refused.is_empty());
        // The total counts only the versioned fact: legacy is gone, not
        // double-counted beside it.
        assert_eq!(
            host.settled_total(TRANSCRIPT_SCOPE, "metera.tokens.input")
                .expect("total")
                .as_deref(),
            Some("11")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_longer_than_one_batch_settles_in_one_publish() {
        let dir = std::env::temp_dir().join(format!("metera-transcript-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let records = MAX_BATCH_OBSERVATIONS + 3;
        let body: String = (0..records)
            .map(|index| {
                format!(
                    "{{\"type\":\"usage_record\",\"payload\":{{\"usage\":{{\"input_tokens\":{index},\"output_tokens\":1}}}}}}\n"
                )
            })
            .collect();
        let session_path = dir.join("session-long.jsonl");
        std::fs::write(&session_path, body).unwrap();
        let entry = SessionEntry {
            session: SessionRef {
                id: "session-long".to_owned(),
                path: session_path,
                key: None,
                parent: None,
            },
            kind: "synthetic-session-store",
        };
        let mut host =
            UsageSourceHost::open(&json!({"stateRoot": dir.to_string_lossy()})).expect("host");
        let binding = transcript_binding("synthetic", "pid-test", "epoch-1", &[TRANSCRIPT_SCOPE])
            .expect("binding");
        let admission = host.admit_source(
            binding,
            crate::journal::SettlementEligibility::SettlementEligible,
        );
        let source = TranscriptSource::of(&StubCodec).expect("spec declared");
        let report = collect_transcript_session(
            &mut host,
            &admission,
            &source,
            &entry,
            TRANSCRIPT_SCOPE,
            "2026-11-02T00:00:00Z",
        )
        .expect("collect");
        assert_eq!(report.ingest.accepted, records);
        assert!(report.ingest.refused.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_oversized_line_is_reported_and_the_healthy_tail_still_settles() {
        use acop_usage_source::MAX_LINE_BYTES;

        let dir = std::env::temp_dir().join(format!("metera-transcript-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let session_path = dir.join("session-pathological.jsonl");
        let pathological = format!("{}\n", "x".repeat(MAX_LINE_BYTES + 1));
        let healthy = "{\"type\":\"usage_record\",\"payload\":{\"usage\":{\"input_tokens\":7,\"output_tokens\":1}}}\n";
        std::fs::write(&session_path, [pathological.as_str(), healthy].concat()).unwrap();
        let entry = SessionEntry {
            session: SessionRef {
                id: "session-pathological".to_owned(),
                path: session_path,
                key: None,
                parent: None,
            },
            kind: "synthetic-session-store",
        };
        let mut host =
            UsageSourceHost::open(&json!({"stateRoot": dir.to_string_lossy()})).expect("host");
        let binding = transcript_binding("synthetic", "pid-test", "epoch-1", &[TRANSCRIPT_SCOPE])
            .expect("binding");
        let admission = host.admit_source(
            binding,
            crate::journal::SettlementEligibility::SettlementEligible,
        );
        let source = TranscriptSource::of(&StubCodec).expect("spec declared");
        let report = collect_transcript_session(
            &mut host,
            &admission,
            &source,
            &entry,
            TRANSCRIPT_SCOPE,
            "2026-11-02T00:00:00Z",
        )
        .expect("collect");
        assert_eq!(
            report.oversized_lines, 1,
            "the pathological line is surfaced, not hidden"
        );
        assert_eq!(report.skipped_lines, 0);
        assert_eq!(
            report.ingest.accepted, 1,
            "the healthy line behind the refused one still settles"
        );
        assert_eq!(
            report.checkpoint.line_ordinal, 2,
            "the refused line consumes exactly one ordinal"
        );
        assert_eq!(
            host.settled_total(TRANSCRIPT_SCOPE, "metera.tokens.input")
                .expect("total")
                .as_deref(),
            Some("7"),
            "only the healthy line is counted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
