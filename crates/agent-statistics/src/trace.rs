//! Trace and turn attribution persistence.
//!
//! The folding rule lives in [`metera_sdk::attribution`] so a Rust host and the
//! WebAssembly kernel reach the same summary. This module is the native host's
//! storage edge: it records one report per `(trace, turn, measurement, hop,
//! source)` key through [`collection_store::CollectionStore`], so a retried
//! delivery replaces its own report instead of growing the collection, and it
//! folds whatever is retained into the strongly typed
//! [`TraceAttributionSummary`] consumers read.
//!
//! This is a library surface with no product or presentation knowledge. Who
//! opens a trace, where a hop runs and how a backend renders the summary are
//! the caller's facts; the host supplies the binding, and the payload never
//! names its own trace.

use crate::persistence::client_state_store;
use anyhow::{Context, Result, anyhow};
use collection_store::CollectionStore;
use serde_json::Value;
use std::path::Path;
use token_usage_detector::binding::BoundObservation;

pub use metera_sdk::attribution::{
    AttributedCost, AttributedToken, AttributionConflict, AttributionError, AttributionTotals,
    CostTotal, MAX_TRACE_ATTRIBUTION_ID_BYTES, MAX_TRACE_ATTRIBUTION_RECORDS,
    MAX_TRACE_ATTRIBUTION_UNIT_BYTES, TRACE_ATTRIBUTION_SCHEMA, TokenTotal, TraceAttribution,
    TraceAttributionRecord, TraceAttributionSummary, TraceBinding, TurnAttribution, aggregate,
};

/// The collection that retains trace-attribution reports.
pub const TRACE_ATTRIBUTION_COLLECTION: &str = "agent-trace-attribution";

/// How many reports one retained collection keeps. The collection's 16 MiB
/// byte bound is the hard limit; this count bound keeps the fold's work
/// predictable.
pub const MAX_RETAINED_TRACE_ATTRIBUTION_REPORTS: usize = MAX_TRACE_ATTRIBUTION_RECORDS;

/// The native host's collection-backed trace-attribution store.
#[derive(Clone, Debug)]
pub struct TraceAttributionStore {
    store: CollectionStore,
}

impl TraceAttributionStore {
    /// Open the store over an already-opened collection store.
    pub fn new(store: CollectionStore) -> Self {
        Self { store }
    }

    /// Open the store over the data home the scan parameters resolve to.
    pub fn open(params: &Value) -> Result<Self> {
        Ok(Self::new(client_state_store(params)?))
    }

    /// The collection store this projection writes through.
    pub fn store(&self) -> &CollectionStore {
        &self.store
    }

    /// The collection root this store owns.
    pub fn root(&self) -> &Path {
        self.store.root()
    }

    /// Record one report. A retry of the same report replaces its stored copy.
    pub fn record(&self, report: &TraceAttributionRecord) -> Result<()> {
        self.record_all(std::slice::from_ref(report)).map(|_| ())
    }

    /// Record a batch of reports in one bounded write.
    pub fn record_all(&self, reports: &[TraceAttributionRecord]) -> Result<usize> {
        if reports.len() > MAX_TRACE_ATTRIBUTION_RECORDS {
            return Err(AttributionError::TooManyRecords.into());
        }
        for report in reports {
            report
                .validate()
                .context("trace attribution report is invalid")?;
        }
        if reports.is_empty() {
            return Ok(0);
        }
        let items = reports
            .iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("trace attribution report could not be encoded")?;
        self.store
            .write_collection_upserting_items(
                TRACE_ATTRIBUTION_COLLECTION,
                serde_json::json!({
                    "attributionSchema": TRACE_ATTRIBUTION_SCHEMA,
                    "items": items
                }),
                MAX_RETAINED_TRACE_ATTRIBUTION_REPORTS,
                report_key,
            )
            .context("trace attribution reports could not be saved")?;
        Ok(reports.len())
    }

    /// Read every retained report, oldest first.
    pub fn records(&self) -> Result<Vec<TraceAttributionRecord>> {
        let mut document = self
            .store
            .read_collection(TRACE_ATTRIBUTION_COLLECTION)
            .context("trace attribution reports could not be read")?;
        let items = document
            .get_mut("items")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        if items.is_empty() {
            return Ok(Vec::new());
        }
        if document.get("attributionSchema").and_then(Value::as_str)
            != Some(TRACE_ATTRIBUTION_SCHEMA)
        {
            return Err(anyhow!(
                "trace attribution collection requires startup migration"
            ));
        }
        items
            .into_iter()
            .map(|item| {
                let report: TraceAttributionRecord = serde_json::from_value(item)
                    .context("trace attribution report is malformed")?;
                report
                    .validate()
                    .context("trace attribution report is malformed")?;
                Ok(report)
            })
            .collect()
    }

    /// Fold the retained reports into the deduplicated trace/turn summary.
    pub fn summary(&self) -> Result<TraceAttributionSummary> {
        let reports = self.records()?;
        Ok(aggregate(&reports)?)
    }

    /// Record one host-bound observation under a trace binding.
    ///
    /// The host's measurement reference is the deduplication key when it has
    /// one. A host that has not issued a cross-hop measurement still gets a
    /// stable per-observation reference, so replay of that observation folds
    /// once even though two different hops are not merged.
    pub fn record_observation(
        &self,
        binding: &TraceBinding,
        observation: &BoundObservation,
    ) -> Result<()> {
        self.record(&attribution_record(binding, observation)?)
    }
}

/// Build one attribution report from a host-bound observation.
pub fn attribution_record(
    binding: &TraceBinding,
    observation: &BoundObservation,
) -> Result<TraceAttributionRecord> {
    binding.validate()?;
    let measurement_ref = match observation.measurement_ref.as_deref() {
        Some(reference) if !reference.trim().is_empty() => reference.to_owned(),
        _ => format!(
            "observation:{}#{}",
            observation.source_ref(),
            observation.observation.observation_id
        ),
    };
    let tokens = observation
        .observation
        .metrics
        .iter()
        .map(|(metric, reading)| AttributedToken {
            metric: metric.clone(),
            value: reading.value.clone(),
            unit: reading.unit.clone(),
            quality: reading.quality,
        })
        .collect::<Vec<_>>();
    let cost = observation
        .observation
        .cost
        .as_ref()
        .map(|cost| AttributedCost {
            amount: cost.amount.clone(),
            currency: cost.currency.clone(),
            quality: cost.quality,
        });
    let report = TraceAttributionRecord {
        trace_id: binding.trace_id.clone(),
        turn_id: binding.turn_id.clone(),
        measurement_ref,
        hop: binding.hop.clone(),
        source_ref: Some(observation.source_ref().to_owned()),
        observed_at: observation.observation.observed_at.clone(),
        tokens,
        cost,
    };
    report.validate()?;
    Ok(report)
}

/// Record reports for these parameters through their data home.
pub fn record_trace_attribution(
    params: &Value,
    reports: &[TraceAttributionRecord],
) -> Result<usize> {
    TraceAttributionStore::open(params)?.record_all(reports)
}

/// Read the retained reports for these parameters.
pub fn stored_trace_attribution(params: &Value) -> Result<Vec<TraceAttributionRecord>> {
    TraceAttributionStore::open(params)?.records()
}

/// Read and fold the retained reports for these parameters.
pub fn trace_attribution_summary(params: &Value) -> Result<TraceAttributionSummary> {
    TraceAttributionStore::open(params)?.summary()
}

/// The stable upsert key of one hop's report. Identities are validated to
/// contain no control characters, so the unit separator cannot be forged by a
/// report field.
fn report_key(item: &Value) -> Option<String> {
    let trace = item.get("traceId")?.as_str()?;
    let turn = item.get("turnId")?.as_str()?;
    let measurement = item.get("measurementRef")?.as_str()?;
    let hop = item.get("hop")?.as_str()?;
    let source = item.get("sourceRef").and_then(Value::as_str).unwrap_or("");
    Some(format!(
        "{trace}\u{1f}{turn}\u{1f}{measurement}\u{1f}{hop}\u{1f}{source}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root() -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "agent-trace-attribution-{}-{nonce}-{sequence}",
            std::process::id()
        ))
    }

    fn report(measurement: &str, hop: &str, input: &str) -> TraceAttributionRecord {
        TraceAttributionRecord {
            trace_id: "trace-1".to_owned(),
            turn_id: "turn-1".to_owned(),
            measurement_ref: measurement.to_owned(),
            hop: hop.to_owned(),
            source_ref: Some(format!("source:{hop}")),
            observed_at: "2026-07-15T12:00:00Z".to_owned(),
            tokens: vec![AttributedToken {
                metric: "metera.tokens.input".to_owned(),
                value: Some(input.to_owned()),
                unit: "tokens".to_owned(),
                quality: token_usage_detector::usage::Quality::Reported,
            }],
            cost: Some(AttributedCost {
                amount: Some("0.01".to_owned()),
                currency: "USD".to_owned(),
                quality: token_usage_detector::usage::Quality::Reported,
            }),
        }
    }

    #[test]
    fn a_replayed_report_replaces_its_stored_copy() {
        let root = temp_root();
        let store = TraceAttributionStore::new(CollectionStore::new(root.clone()).unwrap());
        store.record(&report("m-1", "metera.client", "10")).unwrap();
        store.record(&report("m-1", "metera.client", "10")).unwrap();
        assert_eq!(store.records().unwrap().len(), 1);
        store.record(&report("m-1", "metera.client", "11")).unwrap();
        let records = store.records().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tokens[0].value.as_deref(), Some("11"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multi_hop_reports_fold_to_one_measurement() {
        let root = temp_root();
        let store = TraceAttributionStore::new(CollectionStore::new(root.clone()).unwrap());
        store
            .record_all(&[
                report("m-1", "metera.client", "10"),
                report("m-1", "gateway.example", "10"),
                report("m-1", "provider.example", "10"),
                report("m-2", "metera.client", "20"),
            ])
            .unwrap();
        let summary = store.summary().unwrap();
        assert_eq!(summary.totals.measurement_count, 2);
        assert_eq!(summary.totals.report_count, 4);
        assert_eq!(summary.totals.duplicate_reports, 2);
        assert_eq!(summary.totals.tokens[0].value, "30");
        assert_eq!(summary.totals.cost[0].amount, "0.02");
        assert_eq!(
            summary.hops,
            vec!["gateway.example", "metera.client", "provider.example"]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stored_collection_is_typed_and_rejects_a_foreign_schema() {
        let root = temp_root();
        let store = TraceAttributionStore::new(CollectionStore::new(root.clone()).unwrap());
        store.record(&report("m-1", "metera.client", "10")).unwrap();
        let document = store
            .store()
            .read_collection(TRACE_ATTRIBUTION_COLLECTION)
            .unwrap();
        assert_eq!(
            document["attributionSchema"].as_str(),
            Some(TRACE_ATTRIBUTION_SCHEMA)
        );
        assert_eq!(document["items"][0]["traceId"], "trace-1");
        assert_eq!(document["items"][0]["measurementRef"], "m-1");

        let mut foreign = document;
        foreign["attributionSchema"] = json!("other.schema.v1");
        store
            .store()
            .write_collection(TRACE_ATTRIBUTION_COLLECTION, foreign)
            .unwrap();
        let error = store.records().unwrap_err();
        assert!(error.to_string().contains("startup migration"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
