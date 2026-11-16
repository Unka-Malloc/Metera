//! Trace and turn attribution aggregation.
//!
//! The same logical call can be observed at several route hops: a client, a
//! gateway, an agent runtime, a provider adapter. Each hop may report the
//! tokens or the cost of that one call, and a retry or a fan-out transport may
//! deliver the same hop's report more than once. The host binds every report to
//! a logical measurement; this module folds those reports into one
//! [`TraceAttributionSummary`] without ever summing one measurement twice.
//!
//! The rules are structural:
//!
//! - A **measurement** is the deduplication unit. Reports with the same
//!   `measurementRef` are observations of one call, so their numbers are chosen
//!   once, not added. Different measurements are different calls and do add up.
//! - A **trace** owns measurements, and a **turn** owns them inside a trace. A
//!   measurement cannot move between traces or turns; a conflicting ownership
//!   claim is refused rather than silently merged.
//! - A **hop** is provenance. Every distinct hop that observed a measurement is
//!   retained in the summary even when its numbers are the duplicate of another
//!   hop's report.
//! - A **conflict** is reported, never hidden. Two hops that disagree about one
//!   measurement keep the stronger claim (reported over estimated) and record
//!   the rejected value, so a consumer can audit the fold.
//! - Unknown stays unknown. A reading with no number contributes no zero; it is
//!   counted as an unknown reading instead.
//!
//! The module is the shared implementation behind native hosts and the
//! `attribution.aggregate` WebAssembly kernel operation, so a non-Rust host and
//! a Rust host fold the same records to the same bytes.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use token_usage_detector::names::is_namespaced;
use token_usage_detector::usage::{ExactNumber, Quality};

/// The summary contract a consumer parses.
pub const TRACE_ATTRIBUTION_SCHEMA: &str = "metera.trace-attribution.v1";

/// The most reports one aggregation request may carry.
pub const MAX_TRACE_ATTRIBUTION_RECORDS: usize = 2048;

/// The longest trace, turn, measurement, hop or source identity accepted.
pub const MAX_TRACE_ATTRIBUTION_ID_BYTES: usize = 160;

/// The longest unit string accepted.
pub const MAX_TRACE_ATTRIBUTION_UNIT_BYTES: usize = 32;

/// Why a trace-attribution report set was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttributionError {
    /// The request carries more reports than one fold may inspect.
    TooManyRecords,
    /// A report, identity, number or unit is not in the published shape.
    InvalidRecord,
    /// One measurement is claimed by more than one trace or turn.
    MeasurementConflict,
    /// One metric is reported in more than one unit.
    UnitConflict,
    /// Exact decimal addition left the representable range.
    Overflow,
}

impl AttributionError {
    /// The stable refusal code hosts and the kernel report.
    pub const fn code(self) -> &'static str {
        match self {
            Self::TooManyRecords => "attribution_too_large",
            Self::InvalidRecord => "attribution_invalid",
            Self::MeasurementConflict => "attribution_measurement_conflict",
            Self::UnitConflict => "attribution_unit_conflict",
            Self::Overflow => "attribution_overflow",
        }
    }
}

impl fmt::Display for AttributionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for AttributionError {}

/// The host-issued trace, turn and hop a report belongs to.
///
/// These are binding facts, not payload facts: a source reports what it
/// observed, and the host names the trace, the turn and the route hop.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TraceBinding {
    pub trace_id: String,
    pub turn_id: String,
    /// A namespaced route hop, such as `gateway.example`.
    pub hop: String,
}

impl TraceBinding {
    pub fn new(
        trace_id: impl Into<String>,
        turn_id: impl Into<String>,
        hop: impl Into<String>,
    ) -> Result<Self, AttributionError> {
        let binding = Self {
            trace_id: trace_id.into(),
            turn_id: turn_id.into(),
            hop: hop.into(),
        };
        binding.validate()?;
        Ok(binding)
    }

    pub fn validate(&self) -> Result<(), AttributionError> {
        validate_identity(&self.trace_id)?;
        validate_identity(&self.turn_id)?;
        if !is_namespaced(&self.hop) {
            return Err(AttributionError::InvalidRecord);
        }
        Ok(())
    }
}

/// One hop's report of one logical measurement.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TraceAttributionRecord {
    /// The trace the measurement belongs to.
    pub trace_id: String,
    /// The turn inside that trace.
    pub turn_id: String,
    /// The host-issued logical measurement. Every hop reporting one call uses
    /// the same reference; this is the deduplication key.
    pub measurement_ref: String,
    /// The route hop that observed the measurement.
    pub hop: String,
    /// The host-bound source behind that hop, when the host names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    /// When the hop observed the measurement.
    pub observed_at: String,
    /// Token counters the hop reported. At least one reading is required,
    /// unless the report carries a cost reading.
    #[serde(default)]
    pub tokens: Vec<AttributedToken>,
    /// The cost this hop attributed to the measurement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<AttributedCost>,
}

impl TraceAttributionRecord {
    /// Structural validation: bounded identities, a namespaced hop, one
    /// reading per metric, exact non-negative token numbers, and an amount
    /// present exactly when the quality claims one.
    pub fn validate(&self) -> Result<(), AttributionError> {
        validate_identity(&self.trace_id)?;
        validate_identity(&self.turn_id)?;
        validate_identity(&self.measurement_ref)?;
        if !is_namespaced(&self.hop) {
            return Err(AttributionError::InvalidRecord);
        }
        if let Some(source_ref) = &self.source_ref {
            validate_identity(source_ref)?;
        }
        if self.observed_at.trim().is_empty() || self.observed_at.trim() != self.observed_at {
            return Err(AttributionError::InvalidRecord);
        }
        if self.tokens.is_empty() && self.cost.is_none() {
            return Err(AttributionError::InvalidRecord);
        }
        let mut metrics = BTreeSet::new();
        for token in &self.tokens {
            if !is_namespaced(&token.metric) || !metrics.insert(token.metric.as_str()) {
                return Err(AttributionError::InvalidRecord);
            }
            validate_unit(&token.unit)?;
            validate_reading(token.value.as_deref(), token.quality, false)?;
        }
        if let Some(cost) = &self.cost {
            validate_currency(&cost.currency)?;
            validate_reading(cost.amount.as_deref(), cost.quality, true)?;
        }
        Ok(())
    }
}

/// One token counter reported by one hop.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributedToken {
    /// The namespaced metric, such as `metera.tokens.total`.
    pub metric: String,
    /// Exact decimal text, or absent when the quality is `unknown`.
    #[serde(default)]
    pub value: Option<String>,
    /// The unit the counter is expressed in, normally `tokens`.
    pub unit: String,
    pub quality: Quality,
}

/// One cost reported by one hop.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributedCost {
    /// Exact decimal text, or absent when the quality is `unknown`.
    #[serde(default)]
    pub amount: Option<String>,
    /// ISO 4217, three uppercase letters.
    pub currency: String,
    pub quality: Quality,
}

/// A token total in the folded summary.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenTotal {
    pub metric: String,
    pub unit: String,
    pub value: String,
    pub quality: Quality,
}

/// A cost total in the folded summary.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CostTotal {
    pub currency: String,
    pub amount: String,
    pub quality: Quality,
}

/// The counts and values shared by a trace, a turn and the whole summary.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributionTotals {
    /// Token totals, one per metric.
    pub tokens: Vec<TokenTotal>,
    /// Cost totals, one per currency.
    pub cost: Vec<CostTotal>,
    /// Distinct logical measurements folded here.
    pub measurement_count: u64,
    /// Reports inspected, including duplicates.
    pub report_count: u64,
    /// Reports that repeated an already counted measurement.
    pub duplicate_reports: u64,
    /// Field disagreements between reports of one measurement.
    pub conflict_count: u64,
    /// Token or cost readings that carried no number.
    pub unknown_readings: u64,
    /// Measurements that carried at least one exact cost amount.
    pub costed_measurement_count: u64,
    /// Measurements that carried no exact cost amount.
    pub unpriced_measurement_count: u64,
}

/// One measurement whose reports disagreed about one field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttributionConflict {
    pub trace_id: String,
    pub turn_id: String,
    pub measurement_ref: String,
    /// The metric name, or `cost:<currency>` for a cost disagreement.
    pub field: String,
    /// The value the fold kept.
    pub kept: String,
    /// The value the fold rejected.
    pub rejected: String,
    /// The hop that supplied the kept value.
    pub kept_hop: String,
    /// The hop that supplied the rejected value.
    pub rejected_hop: String,
}

/// One turn's folded attribution.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnAttribution {
    pub turn_id: String,
    /// Every distinct route hop that observed a measurement in this turn.
    pub hops: Vec<String>,
    pub totals: AttributionTotals,
}

/// One trace's folded attribution.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TraceAttribution {
    pub trace_id: String,
    /// Every distinct route hop that observed a measurement in this trace.
    pub hops: Vec<String>,
    pub turns: Vec<TurnAttribution>,
    pub totals: AttributionTotals,
}

/// The strongly typed result a native host, a Wasm host or a backend consumes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TraceAttributionSummary {
    pub schema: String,
    /// Every distinct route hop in the whole report set.
    pub hops: Vec<String>,
    pub traces: Vec<TraceAttribution>,
    pub totals: AttributionTotals,
    /// Every field disagreement, in trace/turn/measurement order.
    pub conflicts: Vec<AttributionConflict>,
}

/// Fold trace-attribution reports into their deduplicated summary.
///
/// Reports are ordered canonically before folding, so the result depends on the
/// report set, not on the order a transport delivered it in.
pub fn aggregate(
    reports: &[TraceAttributionRecord],
) -> Result<TraceAttributionSummary, AttributionError> {
    if reports.len() > MAX_TRACE_ATTRIBUTION_RECORDS {
        return Err(AttributionError::TooManyRecords);
    }
    for report in reports {
        report.validate()?;
    }
    validate_measurement_owners(reports)?;
    validate_metric_units(reports)?;

    let mut ordered = reports
        .iter()
        .map(|report| (record_sort_key(report), report))
        .collect::<Vec<_>>();
    ordered.sort_by(|left, right| left.0.cmp(&right.0));

    let mut measurements = BTreeMap::<String, MeasurementAggregate>::new();
    for (_, report) in ordered {
        measurements
            .entry(report.measurement_ref.clone())
            .or_insert_with(|| MeasurementAggregate::new(report))
            .add(report)?;
    }

    let mut summary_totals = TotalsAccumulator::default();
    let mut traces = BTreeMap::<String, TraceAggregate>::new();
    let mut all_hops = BTreeSet::new();
    let mut conflicts = Vec::new();
    for measurement in measurements.values() {
        summary_totals.add_measurement(measurement)?;
        let trace = traces.entry(measurement.trace_id.clone()).or_default();
        trace.add(measurement)?;
        all_hops.extend(measurement.hops.iter().cloned());
        conflicts.extend(measurement.conflicts.iter().cloned());
    }
    conflicts.sort_by(|left, right| {
        (
            &left.trace_id,
            &left.turn_id,
            &left.measurement_ref,
            &left.field,
            &left.kept_hop,
            &left.rejected_hop,
        )
            .cmp(&(
                &right.trace_id,
                &right.turn_id,
                &right.measurement_ref,
                &right.field,
                &right.kept_hop,
                &right.rejected_hop,
            ))
    });

    let traces = traces
        .into_iter()
        .map(|(trace_id, trace)| trace.finish(trace_id))
        .collect::<Vec<_>>();
    Ok(TraceAttributionSummary {
        schema: TRACE_ATTRIBUTION_SCHEMA.to_owned(),
        hops: all_hops.into_iter().collect(),
        traces,
        totals: summary_totals.totals(),
        conflicts,
    })
}

#[derive(Default)]
struct TraceAggregate {
    hops: BTreeSet<String>,
    turns: BTreeMap<String, TurnAggregate>,
    totals: TotalsAccumulator,
}

impl TraceAggregate {
    fn add(&mut self, measurement: &MeasurementAggregate) -> Result<(), AttributionError> {
        self.hops.extend(measurement.hops.iter().cloned());
        self.totals.add_measurement(measurement)?;
        self.turns
            .entry(measurement.turn_id.clone())
            .or_default()
            .add(measurement)?;
        Ok(())
    }

    fn finish(self, trace_id: String) -> TraceAttribution {
        TraceAttribution {
            trace_id,
            hops: self.hops.into_iter().collect(),
            turns: self
                .turns
                .into_iter()
                .map(|(turn_id, turn)| TurnAttribution {
                    turn_id,
                    hops: turn.hops.into_iter().collect(),
                    totals: turn.totals.totals(),
                })
                .collect(),
            totals: self.totals.totals(),
        }
    }
}

#[derive(Default)]
struct TurnAggregate {
    hops: BTreeSet<String>,
    totals: TotalsAccumulator,
}

impl TurnAggregate {
    fn add(&mut self, measurement: &MeasurementAggregate) -> Result<(), AttributionError> {
        self.hops.extend(measurement.hops.iter().cloned());
        self.totals.add_measurement(measurement)
    }
}

#[derive(Clone, Debug)]
struct FieldChoice {
    value: String,
    unit: String,
    quality: Quality,
    hop: String,
}

struct MeasurementAggregate {
    trace_id: String,
    turn_id: String,
    hops: BTreeSet<String>,
    tokens: BTreeMap<String, FieldChoice>,
    cost: BTreeMap<String, FieldChoice>,
    reports: u64,
    unknown_readings: u64,
    conflicts: Vec<AttributionConflict>,
}

impl MeasurementAggregate {
    fn new(report: &TraceAttributionRecord) -> Self {
        Self {
            trace_id: report.trace_id.clone(),
            turn_id: report.turn_id.clone(),
            hops: BTreeSet::new(),
            tokens: BTreeMap::new(),
            cost: BTreeMap::new(),
            reports: 0,
            unknown_readings: 0,
            conflicts: Vec::new(),
        }
    }

    fn add(&mut self, report: &TraceAttributionRecord) -> Result<(), AttributionError> {
        self.reports = self.reports.saturating_add(1);
        self.hops.insert(report.hop.clone());
        for token in &report.tokens {
            merge_field(
                &mut self.tokens,
                &token.metric,
                token.value.as_deref(),
                &token.unit,
                token.quality,
                &report.hop,
                (report, &token.metric),
                &mut self.conflicts,
                &mut self.unknown_readings,
            )?;
        }
        if let Some(cost) = &report.cost {
            let field = format!("cost:{}", cost.currency);
            merge_field(
                &mut self.cost,
                &cost.currency,
                cost.amount.as_deref(),
                &cost.currency,
                cost.quality,
                &report.hop,
                (report, &field),
                &mut self.conflicts,
                &mut self.unknown_readings,
            )?;
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn merge_field(
    choices: &mut BTreeMap<String, FieldChoice>,
    key: &str,
    value: Option<&str>,
    unit: &str,
    quality: Quality,
    hop: &str,
    (report, field): (&TraceAttributionRecord, &str),
    conflicts: &mut Vec<AttributionConflict>,
    unknown_readings: &mut u64,
) -> Result<(), AttributionError> {
    let Some(value) = value else {
        *unknown_readings = unknown_readings.saturating_add(1);
        return Ok(());
    };
    let number = ExactNumber::parse(value).ok_or(AttributionError::InvalidRecord)?;
    let canonical = number.to_canonical_string();
    match choices.get_mut(key) {
        None => {
            choices.insert(
                key.to_owned(),
                FieldChoice {
                    value: canonical,
                    unit: unit.to_owned(),
                    quality,
                    hop: hop.to_owned(),
                },
            );
        }
        Some(existing) => {
            if existing.unit != unit {
                return Err(AttributionError::UnitConflict);
            }
            let existing_number =
                ExactNumber::parse(&existing.value).ok_or(AttributionError::InvalidRecord)?;
            let equal = existing_number
                .checked_sub(number)
                .is_some_and(|difference| difference.mantissa() == 0);
            if equal {
                if quality_rank(quality) > quality_rank(existing.quality) {
                    existing.quality = quality;
                    existing.hop = hop.to_owned();
                }
                return Ok(());
            }
            let incoming_wins = quality_rank(quality) > quality_rank(existing.quality);
            let (kept, rejected, kept_hop, rejected_hop) = if incoming_wins {
                (
                    canonical.clone(),
                    existing.value.clone(),
                    hop.to_owned(),
                    existing.hop.clone(),
                )
            } else {
                (
                    existing.value.clone(),
                    canonical.clone(),
                    existing.hop.clone(),
                    hop.to_owned(),
                )
            };
            conflicts.push(AttributionConflict {
                trace_id: report.trace_id.clone(),
                turn_id: report.turn_id.clone(),
                measurement_ref: report.measurement_ref.clone(),
                field: field.to_owned(),
                kept,
                rejected,
                kept_hop,
                rejected_hop,
            });
            if incoming_wins {
                *existing = FieldChoice {
                    value: canonical,
                    unit: unit.to_owned(),
                    quality,
                    hop: hop.to_owned(),
                };
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct TotalsAccumulator {
    tokens: BTreeMap<String, (ExactNumber, String, Quality)>,
    cost: BTreeMap<String, (ExactNumber, Quality)>,
    measurement_count: u64,
    report_count: u64,
    duplicate_reports: u64,
    conflict_count: u64,
    unknown_readings: u64,
    costed_measurement_count: u64,
    unpriced_measurement_count: u64,
}

impl TotalsAccumulator {
    fn add_measurement(
        &mut self,
        measurement: &MeasurementAggregate,
    ) -> Result<(), AttributionError> {
        self.measurement_count = self.measurement_count.saturating_add(1);
        self.report_count = self.report_count.saturating_add(measurement.reports);
        self.duplicate_reports = self
            .duplicate_reports
            .saturating_add(measurement.reports.saturating_sub(1));
        self.conflict_count = self
            .conflict_count
            .saturating_add(measurement.conflicts.len() as u64);
        self.unknown_readings = self
            .unknown_readings
            .saturating_add(measurement.unknown_readings);
        if !measurement.cost.is_empty() {
            self.costed_measurement_count = self.costed_measurement_count.saturating_add(1);
        } else {
            self.unpriced_measurement_count = self.unpriced_measurement_count.saturating_add(1);
        }
        for (metric, choice) in &measurement.tokens {
            let number =
                ExactNumber::parse(&choice.value).ok_or(AttributionError::InvalidRecord)?;
            match self.tokens.get_mut(metric) {
                None => {
                    self.tokens.insert(
                        metric.clone(),
                        (number, choice.unit.clone(), choice.quality),
                    );
                }
                Some((total, unit, quality)) => {
                    if *unit != choice.unit {
                        return Err(AttributionError::UnitConflict);
                    }
                    *total = total
                        .checked_add(number)
                        .ok_or(AttributionError::Overflow)?;
                    *quality = weaker(*quality, choice.quality);
                }
            }
        }
        for (currency, choice) in &measurement.cost {
            let number =
                ExactNumber::parse(&choice.value).ok_or(AttributionError::InvalidRecord)?;
            match self.cost.get_mut(currency) {
                None => {
                    self.cost.insert(currency.clone(), (number, choice.quality));
                }
                Some((total, quality)) => {
                    *total = total
                        .checked_add(number)
                        .ok_or(AttributionError::Overflow)?;
                    *quality = weaker(*quality, choice.quality);
                }
            }
        }
        Ok(())
    }

    fn totals(&self) -> AttributionTotals {
        AttributionTotals {
            tokens: self
                .tokens
                .iter()
                .map(|(metric, (total, unit, quality))| TokenTotal {
                    metric: metric.clone(),
                    unit: unit.clone(),
                    value: total.to_canonical_string(),
                    quality: *quality,
                })
                .collect(),
            cost: self
                .cost
                .iter()
                .map(|(currency, (total, quality))| CostTotal {
                    currency: currency.clone(),
                    amount: total.to_canonical_string(),
                    quality: *quality,
                })
                .collect(),
            measurement_count: self.measurement_count,
            report_count: self.report_count,
            duplicate_reports: self.duplicate_reports,
            conflict_count: self.conflict_count,
            unknown_readings: self.unknown_readings,
            costed_measurement_count: self.costed_measurement_count,
            unpriced_measurement_count: self.unpriced_measurement_count,
        }
    }
}

fn validate_measurement_owners(reports: &[TraceAttributionRecord]) -> Result<(), AttributionError> {
    let mut owners = BTreeMap::<&str, (&str, &str)>::new();
    for report in reports {
        match owners.get(report.measurement_ref.as_str()) {
            None => {
                owners.insert(
                    report.measurement_ref.as_str(),
                    (report.trace_id.as_str(), report.turn_id.as_str()),
                );
            }
            Some((trace_id, turn_id))
                if *trace_id == report.trace_id && *turn_id == report.turn_id => {}
            Some(_) => return Err(AttributionError::MeasurementConflict),
        }
    }
    Ok(())
}

fn validate_metric_units(reports: &[TraceAttributionRecord]) -> Result<(), AttributionError> {
    let mut units = BTreeMap::<&str, &str>::new();
    for report in reports {
        for token in &report.tokens {
            match units.get(token.metric.as_str()) {
                None => {
                    units.insert(token.metric.as_str(), token.unit.as_str());
                }
                Some(unit) if *unit == token.unit => {}
                Some(_) => return Err(AttributionError::UnitConflict),
            }
        }
    }
    Ok(())
}

fn record_sort_key(report: &TraceAttributionRecord) -> String {
    let mut key = format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}",
        report.trace_id,
        report.turn_id,
        report.measurement_ref,
        report.hop,
        report.source_ref.as_deref().unwrap_or(""),
        report.observed_at
    );
    let mut tokens = report.tokens.iter().collect::<Vec<_>>();
    tokens.sort_by(|left, right| left.metric.cmp(&right.metric));
    for token in tokens {
        key.push_str(&token.metric);
        key.push('=');
        key.push_str(token.value.as_deref().unwrap_or(""));
        key.push(':');
        key.push_str(&token.unit);
        key.push(':');
        key.push_str(match token.quality {
            Quality::Reported => "reported",
            Quality::Estimated => "estimated",
            Quality::Unknown => "unknown",
        });
        key.push('\u{1f}');
    }
    if let Some(cost) = &report.cost {
        key.push_str("cost=");
        key.push_str(cost.amount.as_deref().unwrap_or(""));
        key.push(':');
        key.push_str(&cost.currency);
        key.push(':');
        key.push_str(match cost.quality {
            Quality::Reported => "reported",
            Quality::Estimated => "estimated",
            Quality::Unknown => "unknown",
        });
    }
    key
}

fn quality_rank(quality: Quality) -> u8 {
    match quality {
        Quality::Reported => 2,
        Quality::Estimated => 1,
        Quality::Unknown => 0,
    }
}

fn weaker(left: Quality, right: Quality) -> Quality {
    if quality_rank(left) <= quality_rank(right) {
        left
    } else {
        right
    }
}

fn validate_identity(value: &str) -> Result<(), AttributionError> {
    if value.is_empty()
        || value.len() > MAX_TRACE_ATTRIBUTION_ID_BYTES
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(AttributionError::InvalidRecord);
    }
    Ok(())
}

fn validate_unit(value: &str) -> Result<(), AttributionError> {
    if value.is_empty()
        || value.len() > MAX_TRACE_ATTRIBUTION_UNIT_BYTES
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(AttributionError::InvalidRecord);
    }
    Ok(())
}

fn validate_currency(value: &str) -> Result<(), AttributionError> {
    if value.len() != 3 || !value.bytes().all(|byte| byte.is_ascii_uppercase()) {
        return Err(AttributionError::InvalidRecord);
    }
    Ok(())
}

fn validate_reading(
    value: Option<&str>,
    quality: Quality,
    allow_negative: bool,
) -> Result<(), AttributionError> {
    if quality.has_value() != value.is_some() {
        return Err(AttributionError::InvalidRecord);
    }
    if let Some(value) = value {
        let number = ExactNumber::parse(value).ok_or(AttributionError::InvalidRecord)?;
        if !allow_negative && number.is_negative() {
            return Err(AttributionError::InvalidRecord);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(metric: &str, value: &str, quality: Quality) -> AttributedToken {
        AttributedToken {
            metric: metric.to_owned(),
            value: Some(value.to_owned()),
            unit: "tokens".to_owned(),
            quality,
        }
    }

    fn report(
        trace: &str,
        turn: &str,
        measurement: &str,
        hop: &str,
        input: &str,
        output: &str,
    ) -> TraceAttributionRecord {
        TraceAttributionRecord {
            trace_id: trace.to_owned(),
            turn_id: turn.to_owned(),
            measurement_ref: measurement.to_owned(),
            hop: hop.to_owned(),
            source_ref: Some(format!("source:{hop}")),
            observed_at: "2026-07-15T12:00:00Z".to_owned(),
            tokens: vec![
                token("metera.tokens.input", input, Quality::Reported),
                token("metera.tokens.output", output, Quality::Reported),
            ],
            cost: Some(AttributedCost {
                amount: Some("0.10".to_owned()),
                currency: "USD".to_owned(),
                quality: Quality::Estimated,
            }),
        }
    }

    #[test]
    fn repeated_hops_of_one_measurement_are_counted_once() {
        let reports = vec![
            report(
                "trace-1",
                "turn-1",
                "measurement-1",
                "metera.client",
                "100",
                "20",
            ),
            report(
                "trace-1",
                "turn-1",
                "measurement-1",
                "gateway.example",
                "100",
                "20",
            ),
            report(
                "trace-1",
                "turn-1",
                "measurement-1",
                "provider.example",
                "100",
                "20",
            ),
        ];
        let summary = aggregate(&reports).unwrap();
        assert_eq!(summary.totals.measurement_count, 1);
        assert_eq!(summary.totals.report_count, 3);
        assert_eq!(summary.totals.duplicate_reports, 2);
        assert_eq!(
            summary.totals.tokens,
            vec![
                TokenTotal {
                    metric: "metera.tokens.input".to_owned(),
                    unit: "tokens".to_owned(),
                    value: "100".to_owned(),
                    quality: Quality::Reported,
                },
                TokenTotal {
                    metric: "metera.tokens.output".to_owned(),
                    unit: "tokens".to_owned(),
                    value: "20".to_owned(),
                    quality: Quality::Reported,
                },
            ]
        );
        assert_eq!(summary.totals.cost[0].amount, "0.10");
        assert_eq!(
            summary.traces[0].hops,
            vec!["gateway.example", "metera.client", "provider.example"]
        );
        assert!(summary.conflicts.is_empty());
    }

    #[test]
    fn complementary_hops_fold_into_one_measurement() {
        let mut client = report(
            "trace-1",
            "turn-1",
            "measurement-1",
            "metera.client",
            "7",
            "3",
        );
        client.cost = None;
        let mut gateway = report(
            "trace-1",
            "turn-1",
            "measurement-1",
            "gateway.example",
            "7",
            "3",
        );
        gateway.tokens.clear();
        let summary = aggregate(&[client, gateway]).unwrap();
        assert_eq!(summary.totals.measurement_count, 1);
        assert_eq!(summary.totals.tokens[0].value, "7");
        assert_eq!(summary.totals.cost[0].amount, "0.10");
        assert_eq!(summary.totals.costed_measurement_count, 1);
        assert_eq!(summary.totals.unpriced_measurement_count, 0);
    }

    #[test]
    fn different_measurements_add_and_roll_up_by_trace_and_turn() {
        let reports = vec![
            report("trace-1", "turn-1", "m-1", "metera.client", "10", "2"),
            report("trace-1", "turn-1", "m-2", "metera.client", "20", "4"),
            report("trace-1", "turn-2", "m-3", "gateway.example", "30", "6"),
        ];
        let summary = aggregate(&reports).unwrap();
        assert_eq!(summary.totals.measurement_count, 3);
        assert_eq!(summary.totals.report_count, 3);
        assert_eq!(summary.totals.duplicate_reports, 0);
        assert_eq!(summary.totals.tokens[0].value, "60");
        assert_eq!(summary.totals.tokens[1].value, "12");
        assert_eq!(summary.traces.len(), 1);
        assert_eq!(summary.traces[0].turns.len(), 2);
        assert_eq!(summary.traces[0].turns[0].totals.tokens[0].value, "30");
        assert_eq!(summary.traces[0].turns[1].totals.tokens[0].value, "30");
    }

    #[test]
    fn a_reported_value_wins_a_disagreement_and_the_rejection_is_recorded() {
        let mut estimated = report("trace-1", "turn-1", "m-1", "metera.client", "10", "2");
        estimated.tokens[0].quality = Quality::Estimated;
        let reported = report("trace-1", "turn-1", "m-1", "gateway.example", "11", "2");
        let summary = aggregate(&[reported, estimated]).unwrap();
        assert_eq!(summary.totals.tokens[0].value, "11");
        assert_eq!(summary.totals.conflict_count, 1);
        assert_eq!(summary.conflicts.len(), 1);
        assert_eq!(summary.conflicts[0].field, "metera.tokens.input");
        assert_eq!(summary.conflicts[0].kept, "11");
        assert_eq!(summary.conflicts[0].rejected, "10");
        assert_eq!(summary.conflicts[0].kept_hop, "gateway.example");
        assert_eq!(summary.conflicts[0].rejected_hop, "metera.client");
    }

    #[test]
    fn one_measurement_cannot_move_between_traces_or_turns() {
        let first = report("trace-1", "turn-1", "m-1", "metera.client", "1", "1");
        let second = report("trace-1", "turn-2", "m-1", "gateway.example", "1", "1");
        assert_eq!(
            aggregate(&[first, second]).unwrap_err(),
            AttributionError::MeasurementConflict
        );
    }

    #[test]
    fn one_metric_cannot_be_reported_in_two_units() {
        let mut first = report("trace-1", "turn-1", "m-1", "metera.client", "1", "1");
        let mut second = report("trace-1", "turn-1", "m-2", "gateway.example", "1", "1");
        first.tokens[0].unit = "tokens".to_owned();
        second.tokens[0].unit = "kibibytes".to_owned();
        assert_eq!(
            aggregate(&[first, second]).unwrap_err(),
            AttributionError::UnitConflict
        );
    }

    #[test]
    fn unknown_readings_are_counted_not_zeroed() {
        let mut unknown = report("trace-1", "turn-1", "m-1", "metera.client", "1", "1");
        unknown.tokens[0].value = None;
        unknown.tokens[0].quality = Quality::Unknown;
        unknown.tokens.remove(1);
        unknown.cost = None;
        let summary = aggregate(&[unknown]).unwrap();
        assert!(summary.totals.tokens.is_empty());
        assert_eq!(summary.totals.unknown_readings, 1);
        assert_eq!(summary.totals.unpriced_measurement_count, 1);
    }

    #[test]
    fn invalid_identity_and_negative_tokens_are_refused() {
        let mut invalid = report("trace-1", "turn-1", "m-1", "metera.client", "1", "1");
        invalid.hop = "notahop".to_owned();
        assert_eq!(
            aggregate(&[invalid]).unwrap_err(),
            AttributionError::InvalidRecord
        );
        let mut negative = report("trace-1", "turn-1", "m-2", "metera.client", "-1", "1");
        negative.cost = None;
        assert_eq!(
            aggregate(&[negative]).unwrap_err(),
            AttributionError::InvalidRecord
        );
    }

    #[test]
    fn summary_round_trips_through_its_wire_shape() {
        let reports = vec![report(
            "trace-1",
            "turn-1",
            "measurement-1",
            "metera.client",
            "1",
            "2",
        )];
        let summary = aggregate(&reports).unwrap();
        let encoded = serde_json::to_value(&summary).unwrap();
        let decoded: TraceAttributionSummary = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, summary);
        assert_eq!(decoded.schema, TRACE_ATTRIBUTION_SCHEMA);
    }
}
