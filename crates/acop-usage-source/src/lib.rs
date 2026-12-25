//! Agent-side usage acquisition read through ACOP transcripts.
//!
//! This crate is the read path the C11 profile expects for agent stores:
//! ACOP's codec owns session discovery and the declared `TranscriptUsage`
//! spec — which root holds counters, which record shape carries them and
//! which fields mean input, cached input, output and total — and this
//! adapter projects that declaration straight onto the persisted lines.
//! No per-agent store knowledge lives here; adding an agent is adding a
//! codec, not touching this crate.
//!
//! The output is `usage` wire payloads ready for a
//! `token-usage-detector` [`token_usage_detector::SourceBinding`]: the
//! caller supplies the epoch and scope because those are the transport's
//! facts, not the store's. Counters a record does not report stay absent —
//! a missing field is never emitted as zero, and a record shape the spec
//! does not match is skipped, never guessed at.
//!
//! The adapter is strictly read-only: it opens session files, never writes
//! to the store, and carries no ledger, no charge and no network surface.

pub mod stored;

use acop::{Codec, SessionEntry, StoreScan, TranscriptUsage, UsageTemporality, store};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::Path;
use token_usage_detector::metrics;
use token_usage_detector::usage::wire;

/// One metric a `TranscriptUsage` field list maps to, in declaration order.
fn counter_fields(usage: &TranscriptUsage) -> [(&'static str, &'static [&'static str]); 4] {
    [
        (metrics::TOKENS_INPUT, usage.input),
        (metrics::TOKENS_CACHED_INPUT, usage.cached),
        (metrics::TOKENS_OUTPUT, usage.output),
        (metrics::TOKENS_TOTAL, usage.total),
    ]
}

/// Timestamp fields raw transcript lines commonly carry; first present wins.
const RECORD_TIME_FIELDS: &[&str] = &["timestamp", "ts", "time", "created_at"];

/// The wire shape one counter record produces; the temporality is the
/// store's own declaration, never inferred here.
fn counter_metric(value: impl Into<String>, temporality: UsageTemporality) -> Value {
    let temporality = match temporality {
        UsageTemporality::Delta => "delta",
        UsageTemporality::Cumulative => "cumulative",
    };
    json!({
        "value": value.into(),
        "unit": "tokens",
        "temporality": temporality,
        "quality": "reported",
    })
}

/// Resolve a dotted `a.b.c` path inside a JSON value.
fn dotted<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.')
        .try_fold(value, |node, segment| node.get(segment))
}

/// Read a numeric counter field as decimal text; non-numeric is absent.
fn counter_value(container: &Value, field: &str) -> Option<String> {
    let value = dotted(container, field)?;
    match value {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) => text.parse::<i64>().ok().map(|_| text.clone()),
        _ => None,
    }
}

/// A session-backed usage source over one agent codec.
///
/// Built from the codec's declared [`Codec::transcript_usage`]; a codec
/// that declares no transcript counters yields `None` and the agent simply
/// contributes no transcript observations. The read policy defaults to
/// [`TranscriptSourceConfig::default`]; [`Self::of_with_config`] accepts an
/// explicit line ceiling.
pub struct TranscriptSource<'a> {
    codec: &'a dyn Codec,
    usage: TranscriptUsage,
    config: TranscriptSourceConfig,
}

/// What one session file yielded: the payloads to publish, the store
/// defects the caller may surface, and the position a later collection
/// resumes from.
pub struct Collected {
    pub payloads: Vec<Value>,
    pub skipped_lines: usize,
    /// Lines refused because one exceeded the configured line ceiling
    /// ([`MAX_LINE_BYTES`] unless a [`TranscriptSourceConfig`] raises it).
    /// The line is skipped, never allowed to cut the healthy tail off the
    /// session.
    pub oversized_lines: usize,
    /// The persisted prefix no longer matched the store, so the read
    /// restarted from the beginning and every payload was replayed.
    pub rescanned: bool,
    /// The position after the last consumed line.
    pub checkpoint: ReadCheckpoint,
}

/// The default line ceiling: the largest single store line a read with
/// [`TranscriptSourceConfig::default`] accepts, measured as content bytes
/// excluding the trailing `\n`. A line past it is drained and refused — a
/// pathological record cannot make a healthy session's tail unreachable or
/// turn one read into unbounded memory. Content of exactly this many bytes
/// plus its delimiter is at the limit and settles normally.
///
/// A deployment with a legitimate larger record raises the ceiling through
/// [`TranscriptSourceConfig::new`], up to [`MAX_CONFIGURABLE_LINE_BYTES`].
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// The largest line ceiling a host may configure.
///
/// The bound exists so a configuration value cannot turn one read into
/// unbounded memory: a store line is read into memory whole, and accepting an
/// arbitrary ceiling would make the caller's own setting the denial-of-service
/// surface. Sixty-four MiB is well above the largest legitimate transcript
/// record observed and still a bounded allocation.
pub const MAX_CONFIGURABLE_LINE_BYTES: usize = 64 * 1024 * 1024;

/// Why a [`TranscriptSourceConfig`] line ceiling was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranscriptSourceConfigError {
    /// A ceiling of zero refuses every non-empty line.
    Zero,
    /// A ceiling above [`MAX_CONFIGURABLE_LINE_BYTES`].
    AboveCeiling,
}

impl std::fmt::Display for TranscriptSourceConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Zero => {
                formatter.write_str("the transcript line ceiling must be greater than zero")
            }
            Self::AboveCeiling => write!(
                formatter,
                "the transcript line ceiling must not exceed {MAX_CONFIGURABLE_LINE_BYTES} bytes"
            ),
        }
    }
}

impl std::error::Error for TranscriptSourceConfigError {}

/// The read policy a host applies to one source.
///
/// The default line ceiling is [`MAX_LINE_BYTES`] (8 MiB of content, excluding
/// the `\n`). A deployment with a legitimate larger record can raise it, up to
/// [`MAX_CONFIGURABLE_LINE_BYTES`]; the ceiling is validated at construction so
/// a zero or unbounded value never reaches the read loop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TranscriptSourceConfig {
    max_line_bytes: usize,
}

impl Default for TranscriptSourceConfig {
    fn default() -> Self {
        Self {
            max_line_bytes: MAX_LINE_BYTES,
        }
    }
}

impl TranscriptSourceConfig {
    /// A policy with an explicit line ceiling, in content bytes excluding the
    /// trailing delimiter.
    pub fn new(max_line_bytes: usize) -> Result<Self, TranscriptSourceConfigError> {
        if max_line_bytes == 0 {
            return Err(TranscriptSourceConfigError::Zero);
        }
        if max_line_bytes > MAX_CONFIGURABLE_LINE_BYTES {
            return Err(TranscriptSourceConfigError::AboveCeiling);
        }
        Ok(Self { max_line_bytes })
    }

    /// The configured ceiling in content bytes.
    pub fn max_line_bytes(&self) -> usize {
        self.max_line_bytes
    }
}

/// The read buffer used to recompute the checkpoint's prefix digest. The
/// digest covers every consumed byte, not a window, so an edit anywhere
/// before the offset is detected; the buffer only bounds allocation.
const CHECKPOINT_HASH_BYTES: usize = 64 * 1024;

/// A persisted position in one session's transcript.
///
/// The host persists this per `(session, source_epoch)`; the source only
/// reads it. `line_ordinal` is the count of every store line already
/// consumed — the settled observation identity uses the same ordinal, so a
/// resumed read numbers new lines exactly as an unresumed one would.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReadCheckpoint {
    pub byte_offset: u64,
    pub line_ordinal: u64,
    /// SHA-256 over every byte before `byte_offset`. Hashing the whole
    /// prefix (not only a window near the offset) is what makes a
    /// same-length edit anywhere in the settled region a detectable rescan.
    pub prefix_digest: [u8; 32],
}

impl ReadCheckpoint {
    /// The digest as the lowercase hex the journal metadata stores.
    pub fn digest_hex(&self) -> String {
        let mut text = String::with_capacity(64);
        for byte in self.prefix_digest {
            let _ = std::fmt::Write::write_fmt(&mut text, format_args!("{byte:02x}"));
        }
        text
    }

    /// Inverse of [`Self::digest_hex`]. A malformed digest yields `None`,
    /// so a corrupted metadata row is treated as "no checkpoint".
    pub fn from_hex(byte_offset: u64, line_ordinal: u64, digest: &str) -> Option<Self> {
        if digest.len() != 64 {
            return None;
        }
        let mut prefix_digest = [0u8; 32];
        for (index, pair) in digest.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let text = std::str::from_utf8(pair).ok()?;
            prefix_digest[index] = u8::from_str_radix(text, 16).ok()?;
        }
        Some(Self {
            byte_offset,
            line_ordinal,
            prefix_digest,
        })
    }
}

/// The read's outcome beyond the payloads themselves.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadStats {
    /// Native lines that failed to decode — a store defect the caller
    /// must see, since swallowing it would read as "no usage".
    pub skipped_lines: usize,
    /// Lines refused because one exceeded the configured line ceiling
    /// ([`MAX_LINE_BYTES`] unless a [`TranscriptSourceConfig`] raises it).
    pub oversized_lines: usize,
    /// The resume checkpoint did not match the store: this read restarted
    /// from byte zero and its payloads are a rescan, not an increment.
    pub rescanned: bool,
    /// Bytes consumed from the resume position (oversized lines included).
    pub bytes_read: u64,
    /// Lines consumed from the resume position (skipped lines included).
    pub lines_read: u64,
    /// SHA-256 over every byte consumed up to the final position.
    pub prefix_digest: [u8; 32],
}

impl ReadStats {
    /// The position a caller persists after this read succeeds. A rescan
    /// discards the stale start and reports the position from byte zero.
    pub fn checkpoint(&self, start: Option<&ReadCheckpoint>) -> ReadCheckpoint {
        let (byte_offset, line_ordinal) = match (self.rescanned, start) {
            (false, Some(start)) => (start.byte_offset, start.line_ordinal),
            _ => (0, 0),
        };
        ReadCheckpoint {
            byte_offset: byte_offset.saturating_add(self.bytes_read),
            line_ordinal: line_ordinal.saturating_add(self.lines_read),
            prefix_digest: self.prefix_digest,
        }
    }
}

/// Payloads one emitted batch carries: the publish bound the wire
/// vocabulary already names.
const MAX_BATCH_OBSERVATIONS: usize = token_usage_detector::collection::MAX_BATCH_OBSERVATIONS;

/// The streaming read's open state — decoded container records, a
/// buffered file walk, or the open/read failure surfaced once.
enum BatchState {
    Decoded(std::vec::IntoIter<Value>),
    Lines {
        reader: std::io::BufReader<std::fs::File>,
        /// Bytes consumed from the resume position.
        bytes: u64,
        /// Store-line ordinal of the next line, counted from the store's
        /// first line even when the read resumed mid-file.
        line_no: u64,
        /// The ordinal this read started at: `lines_read` is relative to it.
        line_base: u64,
        /// Every byte consumed so far, seeded with the verified prefix when
        /// the read resumed, for the checkpoint digest.
        hasher: Sha256,
        pending: Vec<Value>,
    },
    Failed(Option<acop::Error>),
}

/// The read bounds: a resume position and the line allocation guard. Bundled
/// so the streaming entry keeps a readable argument list.
#[derive(Clone, Copy)]
struct ReadBounds<'a> {
    start: Option<&'a ReadCheckpoint>,
    max_line_bytes: usize,
}

/// What one store line projects to under the spec.
enum LineProjection {
    /// Whitespace or empty — not a record at all.
    Empty,
    /// Undecodable — a store defect the read reports as skipped.
    Malformed,
    /// Decodable but carries none of the declared counters.
    NoCounters,
    /// A settled usage payload.
    Payload(Value),
}

impl<'a> TranscriptSource<'a> {
    /// The usage source a codec declares, when it declares one, with the
    /// default [`TranscriptSourceConfig`].
    pub fn of(codec: &'a dyn Codec) -> Option<Self> {
        Self::of_with_config(codec, TranscriptSourceConfig::default())
    }

    /// The usage source a codec declares under an explicit read policy.
    pub fn of_with_config(codec: &'a dyn Codec, config: TranscriptSourceConfig) -> Option<Self> {
        codec.transcript_usage().map(|usage| Self {
            codec,
            usage,
            config,
        })
    }

    /// The read policy this source applies.
    pub fn config(&self) -> TranscriptSourceConfig {
        self.config
    }

    /// ACOP's session scan narrowed to the root the spec binds counters to.
    pub fn sessions(&self, home: &Path) -> acop::Result<StoreScan> {
        let mut scan = store::scan(self.codec, home)?;
        scan.sessions.retain(|entry| entry.kind == self.usage.root);
        Ok(scan)
    }

    /// Read one session and emit every counter record's payload.
    ///
    /// File-backed sessions are line-read with the spec applied verbatim.
    /// Container-backed sessions (`session.key` set — a database row, not
    /// a file) go through the codec's `decode_session` instead: each
    /// canonical `meta` record's `{subtype, data}` is rewrapped as
    /// `{type, payload}` so the spec's raw-record paths still resolve —
    /// the codec stays the only authority on how a row becomes a record.
    pub fn collect(
        &self,
        entry: &SessionEntry,
        source_epoch: &str,
        scope_ref: &str,
        fallback_observed_at: &str,
    ) -> acop::Result<Collected> {
        self.collect_from(entry, source_epoch, scope_ref, fallback_observed_at, None)
    }

    /// [`Self::collect`] from a persisted checkpoint. A checkpoint whose
    /// consumed prefix no longer matches the store is discarded and the read
    /// reports `rescanned`.
    pub fn collect_from(
        &self,
        entry: &SessionEntry,
        source_epoch: &str,
        scope_ref: &str,
        fallback_observed_at: &str,
        start: Option<&ReadCheckpoint>,
    ) -> acop::Result<Collected> {
        let stats = std::cell::Cell::new(ReadStats::default());
        let mut payloads = Vec::new();
        for batch in self.payload_batches_from(
            entry,
            source_epoch,
            scope_ref,
            fallback_observed_at,
            &stats,
            start,
        ) {
            payloads.extend(batch?);
        }
        let stats = stats.get();
        Ok(Collected {
            payloads,
            skipped_lines: stats.skipped_lines,
            oversized_lines: stats.oversized_lines,
            rescanned: stats.rescanned,
            checkpoint: stats.checkpoint(start),
        })
    }

    /// Stream one session's payloads in publish-sized batches.
    ///
    /// A file-backed session is never materialized: it streams through a
    /// buffered reader whose line allocation is bounded by the source's
    /// configured ceiling ([`MAX_LINE_BYTES`] by default), a pathological
    /// line is drained and refused rather than cutting the rest of the
    /// session off, and each batch carries at most `MAX_BATCH_OBSERVATIONS`
    /// payloads — peak memory is one batch plus one bounded line. A container
    /// session is different: `decode_session` materializes the canonical
    /// conversation by contract, so its bound is the codec's own.
    pub fn payload_batches(
        &'a self,
        entry: &'a SessionEntry,
        source_epoch: &'a str,
        scope_ref: &'a str,
        fallback_observed_at: &'a str,
        stats: &'a std::cell::Cell<ReadStats>,
    ) -> impl Iterator<Item = acop::Result<Vec<Value>>> + 'a {
        self.payload_batches_from(
            entry,
            source_epoch,
            scope_ref,
            fallback_observed_at,
            stats,
            None,
        )
    }

    /// [`Self::payload_batches`] resuming from a persisted checkpoint.
    ///
    /// The open verifies the checkpoint's whole consumed prefix and then
    /// seeks to the offset; an append-only store therefore costs one
    /// sequential hash instead of a reopen-and-reparse, and no settled
    /// record is projected or replayed again. A mismatched prefix (or a file
    /// shorter than the checkpoint) restarts at zero and reports `rescanned`,
    /// so the caller knows the payloads are a replay rather than new lines.
    pub fn payload_batches_from(
        &'a self,
        entry: &'a SessionEntry,
        source_epoch: &'a str,
        scope_ref: &'a str,
        fallback_observed_at: &'a str,
        stats: &'a std::cell::Cell<ReadStats>,
        start: Option<&'a ReadCheckpoint>,
    ) -> impl Iterator<Item = acop::Result<Vec<Value>>> + 'a {
        self.payload_batches_with(
            entry,
            source_epoch,
            scope_ref,
            fallback_observed_at,
            stats,
            ReadBounds {
                start,
                max_line_bytes: self.config.max_line_bytes,
            },
        )
    }

    /// The one streaming implementation; `max_line_bytes` is explicit so a
    /// test can drive the oversized-line branch without writing an 8 MiB
    /// record.
    fn payload_batches_with(
        &'a self,
        entry: &'a SessionEntry,
        source_epoch: &'a str,
        scope_ref: &'a str,
        fallback_observed_at: &'a str,
        stats: &'a std::cell::Cell<ReadStats>,
        bounds: ReadBounds<'a>,
    ) -> impl Iterator<Item = acop::Result<Vec<Value>>> + 'a {
        let max_line_bytes = bounds.max_line_bytes;
        let mut state = if entry.session.key.is_some() {
            match self.collect_decoded(entry, source_epoch, scope_ref, fallback_observed_at) {
                Ok(collected) => {
                    let mut current = stats.get();
                    current.skipped_lines = collected.skipped_lines;
                    stats.set(current);
                    BatchState::Decoded(collected.payloads.into_iter())
                }
                Err(error) => BatchState::Failed(Some(error)),
            }
        } else {
            match open_at(&entry.session.path, bounds.start) {
                Ok(opened) => {
                    if opened.rescanned {
                        let mut current = stats.get();
                        current.rescanned = true;
                        stats.set(current);
                    }
                    BatchState::Lines {
                        reader: std::io::BufReader::new(opened.file),
                        bytes: 0,
                        line_no: opened.line_ordinal,
                        line_base: opened.line_ordinal,
                        hasher: opened.hasher,
                        pending: Vec::new(),
                    }
                }
                Err(error) => BatchState::Failed(Some(acop::Error::io(&entry.session.path)(error))),
            }
        };
        let session_id = &entry.session.id;
        std::iter::from_fn(move || {
            let flush = |pending: &mut Vec<Value>| match pending.is_empty() {
                true => None,
                false => Some(Ok(std::mem::take(pending))),
            };
            loop {
                match &mut state {
                    BatchState::Failed(error) => return error.take().map(Err),
                    BatchState::Decoded(payloads) => {
                        if payloads.len() == 0 {
                            return None;
                        }
                        return Some(Ok(payloads.by_ref().take(MAX_BATCH_OBSERVATIONS).collect()));
                    }
                    BatchState::Lines {
                        reader,
                        bytes,
                        line_no,
                        line_base,
                        hasher,
                        pending,
                    } => {
                        let mut raw = Vec::new();
                        // One byte over the content budget, so a line of exactly
                        // `max_line_bytes` content plus its `\n` is read whole
                        // and judged by its delimiter rather than truncated.
                        let guard = u64::try_from(max_line_bytes)
                            .unwrap_or(u64::MAX)
                            .saturating_add(1);
                        let read = match (&mut *reader).take(guard).read_until(b'\n', &mut raw) {
                            Ok(read) => read,
                            Err(error) => {
                                return Some(Err(acop::Error::io(&entry.session.path)(error)));
                            }
                        };
                        if read == 0 {
                            let mut current = stats.get();
                            current.bytes_read = *bytes;
                            current.lines_read = line_no.saturating_sub(*line_base);
                            current.prefix_digest = digest_of(hasher);
                            stats.set(current);
                            return flush(pending);
                        }
                        *bytes += read as u64;
                        *line_no += 1;
                        hasher.update(&raw);
                        // The limit is content bytes excluding the delimiter:
                        // exactly `max_line_bytes` content plus `\n` is at the
                        // limit, not past it. A complete line is never drained;
                        // doing so would swallow the next record and leave
                        // `line_no` short, shifting every later observation id.
                        let oversized = raw.len() > max_line_bytes && raw.last() != Some(&b'\n');
                        if oversized {
                            match drain_line(reader, bytes, hasher) {
                                Ok(()) => {}
                                Err(error) => {
                                    return Some(Err(acop::Error::io(&entry.session.path)(error)));
                                }
                            }
                            let mut current = stats.get();
                            current.oversized_lines += 1;
                            current.bytes_read = *bytes;
                            current.lines_read = line_no.saturating_sub(*line_base);
                            stats.set(current);
                            continue;
                        }
                        let ordinal = (*line_no - 1) as usize;
                        let line = String::from_utf8_lossy(&raw);
                        match self.project_line(
                            session_id,
                            ordinal,
                            line.trim(),
                            source_epoch,
                            scope_ref,
                            fallback_observed_at,
                        ) {
                            LineProjection::Payload(payload) => {
                                pending.push(payload);
                                let mut current = stats.get();
                                current.bytes_read = *bytes;
                                current.lines_read = line_no.saturating_sub(*line_base);
                                stats.set(current);
                                if pending.len() >= MAX_BATCH_OBSERVATIONS {
                                    return Some(Ok(std::mem::take(pending)));
                                }
                            }
                            LineProjection::Malformed => {
                                let mut current = stats.get();
                                current.skipped_lines += 1;
                                current.bytes_read = *bytes;
                                current.lines_read = line_no.saturating_sub(*line_base);
                                stats.set(current);
                            }
                            LineProjection::Empty | LineProjection::NoCounters => {
                                let mut current = stats.get();
                                current.bytes_read = *bytes;
                                current.lines_read = line_no.saturating_sub(*line_base);
                                stats.set(current);
                            }
                        }
                    }
                }
            }
        })
    }

    /// The spec applied to one raw store line: the projection every read
    /// path shares, so identities and payloads cannot drift between the
    /// streaming walk and `collect_lines`. `line_ordinal` is the line's
    /// own position in the store — every line counts, including empty
    /// and undecodable ones — because settled observation ids carry it:
    /// The stability the id actually promises is bounded: an ordinal
    /// survives its line changing between usage and non-usage content,
    /// but stores are append-only artifacts — any insertion, removal or
    /// reorder of a preceding line renumbers every record behind it and
    /// a rescan settles those records under their new positions.
    fn project_line(
        &self,
        session_id: &str,
        line_ordinal: usize,
        line: &str,
        source_epoch: &str,
        scope_ref: &str,
        fallback_observed_at: &str,
    ) -> LineProjection {
        if line.is_empty() {
            return LineProjection::Empty;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return LineProjection::Malformed;
        };
        let Some(metrics) = self.counters(&record) else {
            return LineProjection::NoCounters;
        };
        let observed_at = RECORD_TIME_FIELDS
            .iter()
            .find_map(|field| record.get(field).and_then(Value::as_str))
            .unwrap_or(fallback_observed_at);
        LineProjection::Payload(json!({
            "schema": wire::USAGE,
            "observationId": observation_id(session_id, line_ordinal),
            "revision": 1,
            "operation": "upsert",
            "sourceEpoch": source_epoch,
            "scopeRef": scope_ref,
            "observedAt": observed_at,
            "metrics": metrics,
        }))
    }

    /// The container-store path: canonical records out of `decode_session`,
    /// meta bodies rewrapped into the raw shape the spec's paths name.
    fn collect_decoded(
        &self,
        entry: &SessionEntry,
        source_epoch: &str,
        scope_ref: &str,
        fallback_observed_at: &str,
    ) -> acop::Result<Collected> {
        let decoded = self.codec.decode_session(&entry.session)?;
        let mut payloads = Vec::new();
        for record in &decoded.conversation.records {
            let acop::Body::Meta { subtype, data } = &record.body else {
                continue;
            };
            let raw = json!({"type": subtype, "payload": data});
            let Some(metrics) = self.counters(&raw) else {
                continue;
            };
            let observed_at = record.ts.as_deref().unwrap_or(fallback_observed_at);
            payloads.push(json!({
                "schema": wire::USAGE,
                "observationId": observation_id(&entry.session.id, record.ordinal as usize),
                "revision": 1,
                "operation": "upsert",
                "sourceEpoch": source_epoch,
                "scopeRef": scope_ref,
                "observedAt": observed_at,
                "metrics": metrics,
            }));
        }
        Ok(Collected {
            payloads,
            skipped_lines: decoded.skipped.len(),
            oversized_lines: 0,
            rescanned: false,
            checkpoint: ReadCheckpoint::default(),
        })
    }

    /// The line-level projection [`Self::collect`] applies, exposed for callers
    /// holding session text already. `lines` must supply *every* store
    /// line in file order — including empty and undecodable ones — since
    /// each line's own position is the settled observation identity; a
    /// filtered list renumbers records and ids will not replay against
    /// the streaming path or against previously settled facts.
    pub fn collect_lines(
        &self,
        session_id: &str,
        lines: impl Iterator<Item = impl AsRef<str>>,
        source_epoch: &str,
        scope_ref: &str,
        fallback_observed_at: &str,
    ) -> Collected {
        let mut payloads = Vec::new();
        let mut skipped_lines = 0;
        for (index, line) in lines.enumerate() {
            match self.project_line(
                session_id,
                index,
                line.as_ref().trim(),
                source_epoch,
                scope_ref,
                fallback_observed_at,
            ) {
                LineProjection::Payload(payload) => payloads.push(payload),
                LineProjection::Malformed => skipped_lines += 1,
                LineProjection::Empty | LineProjection::NoCounters => {}
            }
        }
        Collected {
            payloads,
            skipped_lines,
            oversized_lines: 0,
            rescanned: false,
            checkpoint: ReadCheckpoint::default(),
        }
    }

    /// Apply the spec to one raw record: match the discriminator, read the
    /// counter object, map the declared fields. Absent counters stay absent.
    fn counters(&self, record: &Value) -> Option<Value> {
        if let Some((path, expected)) = self.usage.record
            && dotted(record, path).and_then(Value::as_str) != Some(expected)
        {
            return None;
        }
        let container = dotted(record, self.usage.container)?;
        let mut metrics = serde_json::Map::new();
        for (metric, fields) in counter_fields(&self.usage) {
            if let Some(value) = fields
                .iter()
                .find_map(|field| counter_value(container, field))
            {
                metrics.insert(
                    (*metric).to_owned(),
                    counter_metric(value, self.usage.temporality),
                );
            }
        }
        if metrics.is_empty() {
            return None;
        }
        // `includes` keeps a total from being summed with its own subsets:
        // cached input inside input, input and output inside a reported total.
        if metrics.contains_key(metrics::TOKENS_INPUT)
            && metrics.contains_key(metrics::TOKENS_CACHED_INPUT)
        {
            metrics[metrics::TOKENS_INPUT]["includes"] = json!([metrics::TOKENS_CACHED_INPUT]);
        }
        if metrics.contains_key(metrics::TOKENS_TOTAL) {
            let subsets: Vec<String> = [metrics::TOKENS_INPUT, metrics::TOKENS_OUTPUT]
                .iter()
                .filter(|metric| metrics.contains_key(**metric))
                .map(|metric| (*metric).to_owned())
                .collect();
            metrics[metrics::TOKENS_TOTAL]["includes"] = json!(subsets);
        }
        Some(Value::Object(metrics))
    }
}

/// One file opened at its resume position.
struct OpenedFile {
    file: std::fs::File,
    /// The next store-line ordinal the read will assign.
    line_ordinal: u64,
    /// SHA-256 seeded with every byte before the resume offset, ready to
    /// absorb the appended tail. Empty at byte zero.
    hasher: Sha256,
    rescanned: bool,
}

/// Open `path` and seek to `start` when its whole prefix still matches.
///
/// A missing start or a shorter file restarts at zero. Otherwise the read
/// re-hashes every byte before the offset and compares the digest: a window
/// near the offset would miss a same-length edit elsewhere in a large
/// session, so the checkpoint digest covers the complete consumed prefix.
/// The verification pass seeds the hasher the appended tail continues into,
/// and costs one sequential read — no record parsing, no payload replay.
fn open_at(path: &Path, start: Option<&ReadCheckpoint>) -> std::io::Result<OpenedFile> {
    let mut file = std::fs::File::open(path)?;
    let Some(start) = start.filter(|start| start.byte_offset > 0) else {
        return Ok(OpenedFile {
            file,
            line_ordinal: 0,
            hasher: Sha256::new(),
            rescanned: false,
        });
    };
    let length = file.metadata()?.len();
    if length < start.byte_offset {
        return Ok(OpenedFile {
            file,
            line_ordinal: 0,
            hasher: Sha256::new(),
            rescanned: true,
        });
    }
    let mut hasher = Sha256::new();
    let mut remaining = start.byte_offset;
    let buffer_bytes = (start.byte_offset.min(CHECKPOINT_HASH_BYTES as u64) as usize).max(1);
    let mut buffer = vec![0u8; buffer_bytes];
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        let read = file.read(&mut buffer[..want])?;
        if read == 0 {
            // The file shrank between the metadata check and the read.
            file.seek(SeekFrom::Start(0))?;
            return Ok(OpenedFile {
                file,
                line_ordinal: 0,
                hasher: Sha256::new(),
                rescanned: true,
            });
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    if digest_of(&hasher) != start.prefix_digest {
        file.seek(SeekFrom::Start(0))?;
        return Ok(OpenedFile {
            file,
            line_ordinal: 0,
            hasher: Sha256::new(),
            rescanned: true,
        });
    }
    file.seek(SeekFrom::Start(start.byte_offset))?;
    Ok(OpenedFile {
        file,
        line_ordinal: start.line_ordinal,
        hasher,
        rescanned: false,
    })
}

/// The digest the hasher carries so far, without consuming it.
fn digest_of(hasher: &Sha256) -> [u8; 32] {
    let digest = hasher.clone().finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Consume the rest of an oversized line, feeding every byte to the
/// checkpoint digest. Returns an io error from the underlying reader.
fn drain_line(
    reader: &mut std::io::BufReader<std::fs::File>,
    bytes: &mut u64,
    hasher: &mut Sha256,
) -> std::io::Result<()> {
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(());
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let consumed = match newline {
            Some(index) => index + 1,
            None => available.len(),
        };
        hasher.update(&available[..consumed]);
        reader.consume(consumed);
        *bytes += consumed as u64;
        if newline.is_some() {
            return Ok(());
        }
    }
}

/// A bounded, deterministic observation id: the session's own id plus the
/// record's position inside it. The `#L` marker versions the id scheme —
/// any earlier shape (`#<ordinal>` without a scheme marker) is legacy:
/// the collector retires those rows before the first settle so a rescan
/// under this scheme can never collide with them.
fn observation_id(session_id: &str, line_index: usize) -> String {
    const LIMIT: usize = token_usage_detector::usage::MAX_OBSERVATION_ID_BYTES;
    let suffix = format!("#L{line_index}");
    let budget = LIMIT.saturating_sub(suffix.len());
    let end = (0..=budget.min(session_id.len()))
        .rev()
        .find(|&i| session_id.is_char_boundary(i))
        .unwrap_or(0);
    format!("{}{}", &session_id[..end], suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use token_usage_detector::usage::UsageObservation;

    const SPEC: TranscriptUsage = TranscriptUsage {
        root: "synthetic-session-store",
        record: Some(("payload.type", "token_count")),
        container: "payload.info.last_token_usage",
        input: &["input_tokens"],
        cached: &["cached_input_tokens"],
        output: &["output_tokens"],
        total: &[],
        temporality: UsageTemporality::Delta,
    };

    fn source() -> TranscriptSource<'static> {
        TranscriptSource {
            codec: &NeverCodec,
            usage: SPEC,
            config: TranscriptSourceConfig::default(),
        }
    }

    struct NeverCodec;
    impl Codec for NeverCodec {
        fn id(&self) -> &'static str {
            "synthetic"
        }
        fn history(&self) -> Vec<acop::HistoryRoot> {
            Vec::new()
        }
        fn session_kinds(&self) -> &'static [&'static str] {
            &[]
        }
        fn capabilities(&self) -> &'static acop::CapabilityMatrix {
            &acop::CapabilityMatrix::READ_ONLY
        }
        fn decode(&self, _path: &Path) -> acop::Result<acop::codec::Decoded> {
            unreachable!("tests never decode")
        }
        fn encode(&self, _conversation: &acop::Conversation) -> acop::Result<acop::codec::Encoded> {
            unreachable!("tests never encode")
        }
        fn store_path(
            &self,
            _home: &Path,
            _conversation: &acop::Conversation,
        ) -> acop::Result<std::path::PathBuf> {
            unreachable!("tests never import")
        }
        fn redact_line(&self, _line: &Value, _pattern: &str) -> Option<Value> {
            unreachable!("tests never redact")
        }
        fn transcript_usage(&self) -> Option<TranscriptUsage> {
            Some(SPEC)
        }
    }

    fn lines(lines: &[&str]) -> Collected {
        source().collect_lines(
            "session-1",
            lines.iter(),
            "epoch-1",
            "scope-1",
            "2026-10-08T00:00:00Z",
        )
    }

    #[test]
    fn declared_counters_become_token_metrics() {
        let collected = lines(&[
            r#"{"type":"session_meta","payload":{"id":"s-1"}}"#,
            r#"{"type":"token_usage_record","timestamp":"2026-10-08T12:00:00Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":42,"cached_input_tokens":10,"output_tokens":7}}}}"#,
        ]);
        assert_eq!(collected.payloads.len(), 1);
        let observation =
            UsageObservation::from_value(collected.payloads[0].clone()).expect("wire payload");
        assert_eq!(observation.observed_at, "2026-10-08T12:00:00Z");
        assert_eq!(
            observation.metrics[metrics::TOKENS_INPUT].value.as_deref(),
            Some("42")
        );
        assert_eq!(
            observation.metrics[metrics::TOKENS_INPUT].includes,
            vec![metrics::TOKENS_CACHED_INPUT.to_owned()]
        );
        assert_eq!(
            observation.metrics[metrics::TOKENS_CACHED_INPUT]
                .value
                .as_deref(),
            Some("10")
        );
        assert_eq!(
            observation.metrics[metrics::TOKENS_OUTPUT].value.as_deref(),
            Some("7")
        );
        assert!(!observation.metrics.contains_key(metrics::TOKENS_TOTAL));
    }

    #[test]
    fn absent_counters_stay_absent_and_bad_lines_are_counted() {
        let collected = lines(&[
            r#"{"type":"token_usage_record","payload":{"type":"token_count","info":{"last_token_usage":{}}}}"#,
            "not json",
            r#"{"type":"token_usage_record","payload":{"type":"token_count","info":{"last_token_usage":{"output_tokens":5}}}}"#,
        ]);
        assert_eq!(collected.skipped_lines, 1);
        assert_eq!(collected.payloads.len(), 1);
        let observation =
            UsageObservation::from_value(collected.payloads[0].clone()).expect("wire payload");
        assert!(!observation.metrics.contains_key(metrics::TOKENS_INPUT));
        assert_eq!(
            observation.metrics[metrics::TOKENS_OUTPUT].value.as_deref(),
            Some("5")
        );
    }

    #[test]
    fn the_discriminator_rejects_other_records() {
        let collected = lines(&[
            r#"{"type":"event_msg","payload":{"type":"turn_diff","info":{"last_token_usage":{"input_tokens":9}}}}"#,
            r#"{"payload":{"type":"other","info":{"last_token_usage":{"input_tokens":9}}}}"#,
        ]);
        assert!(collected.payloads.is_empty());
    }

    // The codex rollout keeps its canonical usage envelope in a top-level
    // `token_usage_record` record and mirrors the same `token_count` payload
    // into the `event_msg` stream for the UI. The declared discriminator is
    // the outer `type`; matching `payload.type` instead would settle every
    // turn twice. This fixture mirrors `a4aa-codex`'s `TranscriptUsage`.
    const CODEX_SPEC: TranscriptUsage = TranscriptUsage {
        root: "codex-sessions",
        record: Some(("type", "token_usage_record")),
        container: "payload.info.last_token_usage",
        input: &["input_tokens"],
        cached: &["cached_input_tokens"],
        output: &["output_tokens"],
        total: &[],
        temporality: UsageTemporality::Delta,
    };

    #[test]
    fn codex_rollout_shape_matches_and_event_msg_mirror_is_skipped() {
        let collected = TranscriptSource {
            codec: &NeverCodec,
            usage: CODEX_SPEC,
            config: TranscriptSourceConfig::default(),
        }
        .collect_lines(
            "rollout-1",
            [
                r#"{"type":"session_meta","payload":{"id":"r-1"}}"#,
                r#"{"type":"token_usage_record","timestamp":"2026-10-24T09:30:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":900,"cached_input_tokens":100,"output_tokens":40,"total_tokens":940},"last_token_usage":{"input_tokens":300,"cached_input_tokens":50,"output_tokens":15,"reasoning_output_tokens":4,"total_tokens":319}},"rate_limits":{"primary":{"used_percent":3}}}}"#,
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":900,"cached_input_tokens":100,"output_tokens":40,"total_tokens":940},"last_token_usage":{"input_tokens":300,"cached_input_tokens":50,"output_tokens":15,"reasoning_output_tokens":4,"total_tokens":319}},"rate_limits":{"primary":{"used_percent":3}}}}"#,
            ]
            .iter(),
            "epoch-1",
            "scope-1",
            "2026-10-24T09:30:01Z",
        );
        assert_eq!(collected.payloads.len(), 1);
        let observation =
            UsageObservation::from_value(collected.payloads[0].clone()).expect("wire payload");
        assert_eq!(observation.observed_at, "2026-10-24T09:30:00Z");
        assert_eq!(
            observation.metrics[metrics::TOKENS_INPUT].value.as_deref(),
            Some("300")
        );
        assert_eq!(
            observation.metrics[metrics::TOKENS_CACHED_INPUT]
                .value
                .as_deref(),
            Some("50")
        );
        assert_eq!(
            observation.metrics[metrics::TOKENS_OUTPUT].value.as_deref(),
            Some("15")
        );
    }

    // Container-backed stores (a database row per session, `SessionRef.key`
    // set) are read through the codec's `decode_session`; each Meta record
    // is rewrapped `{subtype, data}` → `{type, payload}` so the spec's raw
    // paths still resolve. The decoder's skipped lines stay counted.
    struct ContainerCodec;
    impl Codec for ContainerCodec {
        fn id(&self) -> &'static str {
            "synthetic-container"
        }
        fn history(&self) -> Vec<acop::HistoryRoot> {
            Vec::new()
        }
        fn session_kinds(&self) -> &'static [&'static str] {
            &[]
        }
        fn capabilities(&self) -> &'static acop::CapabilityMatrix {
            &acop::CapabilityMatrix::READ_ONLY
        }
        fn decode(&self, _path: &Path) -> acop::Result<acop::codec::Decoded> {
            unreachable!("container sessions decode by key")
        }
        fn decode_session(
            &self,
            _session: &acop::codec::SessionRef,
        ) -> acop::Result<acop::codec::Decoded> {
            let mut conversation = acop::Conversation::new("row-1");
            conversation.records = vec![
                acop::Record {
                    id: None,
                    parent: None,
                    ts: Some("2026-10-24T09:30:00Z".to_owned()),
                    ordinal: 0,
                    body: acop::Body::Meta {
                        subtype: "session_meta".to_owned(),
                        data: json!({"id": "row-1"}),
                    },
                },
                acop::Record {
                    id: None,
                    parent: None,
                    ts: Some("2026-10-24T09:31:00Z".to_owned()),
                    ordinal: 1,
                    body: acop::Body::Meta {
                        subtype: "token_usage_record".to_owned(),
                        data: json!({
                            "type": "token_count",
                            "info": {
                                "last_token_usage": {
                                    "input_tokens": 20,
                                    "cached_input_tokens": 4,
                                    "output_tokens": 3
                                }
                            }
                        }),
                    },
                },
            ];
            Ok(acop::codec::Decoded {
                conversation,
                record_lines: vec![0, 1],
                line_count: 2,
                skipped: vec![acop::codec::Skipped {
                    line: 2,
                    native_type: None,
                    reason: "corrupt".to_owned(),
                }],
            })
        }
        fn encode(&self, _conversation: &acop::Conversation) -> acop::Result<acop::codec::Encoded> {
            unreachable!("read-only")
        }
        fn store_path(
            &self,
            _home: &Path,
            _conversation: &acop::Conversation,
        ) -> acop::Result<std::path::PathBuf> {
            unreachable!("read-only")
        }
        fn redact_line(&self, _line: &Value, _pattern: &str) -> Option<Value> {
            unreachable!("read-only")
        }
    }

    #[test]
    fn container_sessions_decode_by_key_and_count_decoder_skips() {
        let entry = acop::SessionEntry {
            session: acop::codec::SessionRef {
                id: "row-1".to_owned(),
                path: std::path::PathBuf::from("store.db"),
                key: Some("composerData:1".to_owned()),
                parent: None,
            },
            kind: "codex-sessions",
        };
        let collected = TranscriptSource {
            codec: &ContainerCodec,
            usage: CODEX_SPEC,
            config: TranscriptSourceConfig::default(),
        }
        .collect(&entry, "epoch-1", "scope-1", "2026-10-24T09:31:01Z")
        .expect("container collect");
        assert_eq!(collected.skipped_lines, 1);
        assert_eq!(collected.payloads.len(), 1);
        let observation =
            UsageObservation::from_value(collected.payloads[0].clone()).expect("wire payload");
        assert_eq!(observation.observed_at, "2026-10-24T09:31:00Z");
        assert_eq!(
            observation.metrics[metrics::TOKENS_INPUT].value.as_deref(),
            Some("20")
        );
        assert_eq!(
            observation.metrics[metrics::TOKENS_OUTPUT].value.as_deref(),
            Some("3")
        );
    }

    #[test]
    fn observation_ids_truncate_on_byte_boundaries() {
        const LIMIT: usize = token_usage_detector::usage::MAX_OBSERVATION_ID_BYTES;
        let session = "会话-".repeat(LIMIT); // multibyte, far over budget
        let id = observation_id(&session, 12);
        assert!(id.len() <= LIMIT, "{} > {LIMIT}", id.len());
        assert!(id.ends_with("#L12"));
        // Deterministic and never splits a codepoint.
        assert_eq!(id, observation_id(&session, 12));
        std::str::from_utf8(id.as_bytes()).expect("valid utf-8 by construction");
    }

    #[test]
    fn an_oversized_line_is_refused_and_the_healthy_tail_still_settles() {
        let usage = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":2,\"output_tokens\":1}}}}\n";
        let huge = format!("{}\n", "x".repeat(usage.len() * 4));
        let (dir, entry) = write_session(
            &[usage, &huge, usage],
            "oversized.jsonl",
            "synthetic-session-store",
        );
        let stats = std::cell::Cell::new(ReadStats::default());
        let payloads: Vec<Value> = source()
            .payload_batches_with(
                &entry,
                "epoch",
                "scope",
                "2026-11-02T00:00:00Z",
                &stats,
                ReadBounds {
                    start: None,
                    max_line_bytes: usage.len() * 2,
                },
            )
            .collect::<acop::Result<Vec<_>>>()
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        let stats = stats.get();
        assert_eq!(stats.oversized_lines, 1, "the pathological line is refused");
        assert_eq!(payloads.len(), 2, "the healthy tail still settles");
        assert_eq!(
            stats.lines_read, 3,
            "the refused line is consumed, not a stop"
        );
        assert!(!stats.rescanned);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A usage record whose serialized line content is exactly `content_bytes`
    /// long, delimiter excluded. The padding lives in a field the spec
    /// ignores, so the record still projects to the same counters.
    fn record_with_content_bytes(content_bytes: usize) -> String {
        let head = "{\"pad\":\"";
        let tail = "\",\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":2,\"output_tokens\":1}}}}";
        let fixed = head.len() + tail.len();
        assert!(
            content_bytes >= fixed,
            "record cannot shrink below its keys"
        );
        format!("{head}{}{tail}", "x".repeat(content_bytes - fixed))
    }

    #[test]
    fn content_exactly_at_the_line_limit_is_not_oversized() {
        let content = record_with_content_bytes(MAX_LINE_BYTES);
        assert_eq!(content.len(), MAX_LINE_BYTES);
        let line = format!("{content}\n");
        let healthy = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":7}}}}\n";
        let (dir, entry) = write_session(
            &[line.as_str(), healthy],
            "at-limit.jsonl",
            "synthetic-session-store",
        );
        let collected = source()
            .collect(&entry, "epoch", "scope", "2026-11-02T00:00:00Z")
            .expect("a record at the limit settles");
        assert_eq!(
            collected.oversized_lines, 0,
            "content at the documented limit, not counting the delimiter, is accepted"
        );
        assert_eq!(collected.skipped_lines, 0);
        assert_eq!(
            collected.payloads.len(),
            2,
            "the at-limit record and the healthy line behind it both settle"
        );
        assert_eq!(collected.payloads[0]["observationId"], "parity#L0");
        assert_eq!(collected.payloads[1]["observationId"], "parity#L1");
        assert_eq!(collected.checkpoint.line_ordinal, 2);
        assert_eq!(
            collected.checkpoint.byte_offset,
            (line.len() + healthy.len()) as u64
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_one_byte_past_the_limit_is_refused_without_swallowing_the_tail() {
        let content = record_with_content_bytes(MAX_LINE_BYTES + 1);
        assert_eq!(content.len(), MAX_LINE_BYTES + 1);
        let line = format!("{content}\n");
        let healthy = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":7}}}}\n";
        let (dir, entry) = write_session(
            &[line.as_str(), healthy],
            "past-limit.jsonl",
            "synthetic-session-store",
        );
        let collected = source()
            .collect(&entry, "epoch", "scope", "2026-11-02T00:00:00Z")
            .expect("the healthy tail settles");
        assert_eq!(
            collected.oversized_lines, 1,
            "content one byte past the limit is drained once"
        );
        assert_eq!(collected.skipped_lines, 0);
        assert_eq!(
            collected.payloads.len(),
            1,
            "the healthy line behind the refused one is not swallowed"
        );
        assert_eq!(
            collected.payloads[0]["observationId"], "parity#L1",
            "the refused line still consumes exactly one ordinal"
        );
        assert_eq!(collected.checkpoint.line_ordinal, 2);
        assert_eq!(
            collected.checkpoint.byte_offset,
            (line.len() + healthy.len()) as u64
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_ceiling_configuration_has_a_documented_default_and_a_validated_bound() {
        assert_eq!(
            TranscriptSourceConfig::default().max_line_bytes(),
            MAX_LINE_BYTES,
            "the documented default is the 8 MiB content ceiling"
        );
        assert_eq!(
            TranscriptSourceConfig::new(MAX_CONFIGURABLE_LINE_BYTES)
                .expect("the configured upper bound is accepted")
                .max_line_bytes(),
            MAX_CONFIGURABLE_LINE_BYTES
        );
        assert_eq!(
            TranscriptSourceConfig::new(0),
            Err(TranscriptSourceConfigError::Zero)
        );
        assert_eq!(
            TranscriptSourceConfig::new(MAX_CONFIGURABLE_LINE_BYTES + 1),
            Err(TranscriptSourceConfigError::AboveCeiling)
        );

        let configured = TranscriptSourceConfig::new(MAX_LINE_BYTES + 1).expect("within the bound");
        let source = TranscriptSource::of_with_config(&NeverCodec, configured)
            .expect("the codec declares a transcript spec");
        assert_eq!(source.config(), configured);
    }

    #[test]
    fn a_configured_ceiling_accepts_a_record_larger_than_the_default() {
        let content = record_with_content_bytes(MAX_LINE_BYTES + 1);
        let line = format!("{content}\n");
        let healthy = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":7}}}}\n";
        let (dir, entry) = write_session(
            &[line.as_str(), healthy],
            "configured-limit.jsonl",
            "synthetic-session-store",
        );

        let default = source()
            .collect(&entry, "epoch", "scope", "2026-11-02T00:00:00Z")
            .expect("the healthy tail settles under the default");
        assert_eq!(default.oversized_lines, 1);
        assert_eq!(default.payloads.len(), 1);

        let config = TranscriptSourceConfig::new(MAX_LINE_BYTES + 1)
            .expect("one byte over the default is inside the validated bound");
        let configured = TranscriptSource::of_with_config(&NeverCodec, config)
            .expect("the codec declares a transcript spec");
        let accepted = configured
            .collect(&entry, "epoch", "scope", "2026-11-02T00:00:00Z")
            .expect("a configured ceiling reads the larger record");
        assert_eq!(
            accepted.oversized_lines, 0,
            "the configured ceiling accommodates the larger legitimate record"
        );
        assert_eq!(accepted.payloads.len(), 2);
        assert_eq!(accepted.payloads[0]["observationId"], "parity#L0");
        assert_eq!(
            accepted.checkpoint.byte_offset,
            (line.len() + healthy.len()) as u64
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resumed_read_seeks_past_the_settled_prefix() {
        let first = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":1}}}}\n";
        let second = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":2}}}}\n";
        let third = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":3}}}}\n";
        let (dir, entry) =
            write_session(&[first, second], "resume.jsonl", "synthetic-session-store");
        let source = source();
        let collected = source
            .collect(&entry, "epoch", "scope", "2026-11-02T00:00:00Z")
            .expect("first read");
        assert_eq!(collected.payloads.len(), 2);
        assert_eq!(collected.checkpoint.line_ordinal, 2);
        assert!(collected.checkpoint.byte_offset > 0);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&entry.session.path)
            .unwrap()
            .write_all(third.as_bytes())
            .unwrap();
        let resumed = source
            .collect_from(
                &entry,
                "epoch",
                "scope",
                "2026-11-02T00:00:00Z",
                Some(&collected.checkpoint),
            )
            .expect("resumed read");
        assert!(!resumed.rescanned, "an append leaves the prefix intact");
        assert_eq!(resumed.payloads.len(), 1, "only the tail is re-read");
        assert_eq!(resumed.payloads[0]["observationId"], "parity#L2");
        assert_eq!(resumed.checkpoint.line_ordinal, 3);
        assert_eq!(
            resumed.checkpoint.byte_offset,
            collected.checkpoint.byte_offset + third.len() as u64
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_prefix_reports_a_rescan_from_the_start() {
        let first = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":1}}}}\n";
        let second = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":2}}}}\n";
        let third = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":3}}}}\n";
        // The padding makes the settled prefix far larger than any window a
        // sampled check would look at, so an edit at byte zero is only seen
        // by hashing the whole consumed prefix.
        let padding = format!("{}\n", " ".repeat(8192));
        let (dir, entry) = write_session(
            &[&padding, first, second],
            "rewritten.jsonl",
            "synthetic-session-store",
        );
        let source = source();
        let collected = source
            .collect(&entry, "epoch", "scope", "2026-11-02T00:00:00Z")
            .expect("first read");
        assert_eq!(collected.payloads.len(), 2);
        assert!(
            collected.checkpoint.byte_offset > 8192,
            "the fixture must exceed the old 4 KiB window"
        );
        // Same length, different content, and outside the final window: a
        // byte-count or sampled check misses it, the full prefix digest does
        // not. A record is appended too, so the rescan must replay the
        // prefix and settle the tail in one read.
        let mut rewritten = padding.as_bytes().to_vec();
        rewritten[..128].fill(b'x');
        rewritten.extend_from_slice(first.as_bytes());
        rewritten.extend_from_slice(second.as_bytes());
        rewritten.extend_from_slice(third.as_bytes());
        assert_eq!(
            rewritten.len() as u64,
            collected.checkpoint.byte_offset + third.len() as u64
        );
        std::fs::write(&entry.session.path, rewritten).unwrap();
        let rescanned = source
            .collect_from(
                &entry,
                "epoch",
                "scope",
                "2026-11-02T00:00:00Z",
                Some(&collected.checkpoint),
            )
            .expect("rescan");
        assert!(rescanned.rescanned, "a rewritten prefix is a rescan");
        assert_eq!(
            rescanned.payloads.len(),
            3,
            "the edited prefix is replayed and the appended tail settles"
        );
        assert_eq!(
            rescanned.skipped_lines, 1,
            "the rewritten padding line is now malformed"
        );
        assert_eq!(rescanned.payloads[0]["observationId"], "parity#L1");
        assert_eq!(rescanned.checkpoint.line_ordinal, 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_last_line_without_a_newline_is_complete() {
        let usage = "{\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":4}}}}";
        let (dir, entry) = write_session(&[usage], "unterminated.jsonl", "synthetic-session-store");
        let collected = source()
            .collect(&entry, "epoch", "scope", "2026-11-02T00:00:00Z")
            .expect("read");
        assert_eq!(collected.payloads.len(), 1);
        assert_eq!(collected.oversized_lines, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_session(
        lines: &[&str],
        name: &str,
        kind: &'static str,
    ) -> (std::path::PathBuf, SessionEntry) {
        let dir = std::env::temp_dir()
            .join(format!("acop-usage-src-{}", std::process::id()))
            .join(name.trim_end_matches(".jsonl"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, lines.concat()).unwrap();
        (
            dir,
            SessionEntry {
                session: acop::codec::SessionRef {
                    id: "parity".to_owned(),
                    path,
                    key: None,
                    parent: None,
                },
                kind,
            },
        )
    }

    #[test]
    fn streamed_ids_match_collect_lines_regardless_of_record_shape() {
        // Meta and mirror lines interleave with usage records; the settled
        // identity is the line's own position — the same ids
        // `collect_lines` names them.
        let session_lines = [
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"p\"}}\n",
            "{\"type\":\"token_usage_record\",\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":1}}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{}}}}\n",
            "{\"type\":\"token_usage_record\",\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":2}}}}\n",
        ];
        let (dir, entry) = write_session(&session_lines, "parity.jsonl", "codex-sessions");
        let codex = TranscriptSource {
            codec: &NeverCodec,
            usage: CODEX_SPEC,
            config: TranscriptSourceConfig::default(),
        };
        let collected = codex.collect_lines(
            "parity",
            session_lines.iter().map(|line| line.trim_end()),
            "epoch",
            "scope",
            "2026-11-02T00:00:00Z",
        );
        let expected: Vec<String> = collected
            .payloads
            .iter()
            .map(|payload| payload["observationId"].as_str().unwrap().to_owned())
            .collect();
        let stats = std::cell::Cell::new(ReadStats::default());
        let streamed: Vec<String> = codex
            .payload_batches_with(
                &entry,
                "epoch",
                "scope",
                "2026-11-02T00:00:00Z",
                &stats,
                ReadBounds {
                    start: None,
                    max_line_bytes: usize::MAX,
                },
            )
            .collect::<acop::Result<Vec<_>>>()
            .unwrap()
            .into_iter()
            .flatten()
            .map(|payload| payload["observationId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(streamed, expected);
        assert_eq!(streamed, vec!["parity#L1", "parity#L3"]);
        assert_eq!(stats.get().oversized_lines, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
