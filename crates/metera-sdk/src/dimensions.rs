//! Open-label dimension aggregation for usage, idle density and trace
//! completeness.
//!
//! The runtime above Metera owns what a label means. This module never names
//! a trigger, an outcome, a phase or any other business dimension: a sample
//! carries a map of bounded, low-cardinality labels and the kernel groups by
//! exactly those keys. Two hosts can therefore count `trigger_kind=wake` and
//! `outcome=empty` without a Metera release, and a runtime that uses different
//! keys is not second class.
//!
//! Three rules keep the aggregation honest:
//!
//! - **A sample counts once.** `sample_id` is a host-issued identity; a
//!   duplicate is counted as a duplicate and never folds twice.
//! - **Unknown is not zero.** A token counter or trace expectation the sample
//!   does not carry stays absent from the sum; an idle classification the host
//!   did not issue stays unclassified rather than becoming "active".
//! - **Metadata values never leave.** Associating metadata is switchable, but
//!   only presence and key names are aggregated. Payload values are dropped at
//!   the boundary, so a scrape cannot leak what the host chose not to expose.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The most samples one aggregation accepts; a larger batch is refused rather
/// than turned into an unbounded scan.
pub const MAX_DIMENSION_SAMPLES: usize = 10_000;

/// The most labels one sample may carry.
pub const MAX_DIMENSION_LABELS: usize = 16;

/// The longest label key.
pub const MAX_LABEL_KEY_BYTES: usize = 64;

/// The longest label value.
pub const MAX_LABEL_VALUE_BYTES: usize = 128;

/// The longest sample/trace/turn identity.
pub const MAX_DIMENSION_ID_BYTES: usize = 160;

/// The most groups one result emits; past it the result truncates with a flag
/// so a high-cardinality host cannot grow a scrape without bound.
pub const MAX_DIMENSION_GROUPS: usize = 256;

/// The most metadata entries one sample may associate.
pub const MAX_METADATA_ENTRIES: usize = 16;

/// The longest metadata key admitted for association.
pub const MAX_METADATA_KEY_BYTES: usize = 64;

/// The longest metadata value admitted. It is validated for size but never
/// copied into the result.
pub const MAX_METADATA_VALUE_BYTES: usize = 256;

/// The most trace hops one sample may claim.
pub const MAX_TRACE_HOPS: u32 = 1_000_000;

/// One usage/activity sample the host classified under open labels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DimensionSample {
    /// Host-issued identity: one sample counts once.
    pub sample_id: String,
    /// Open labels. Keys are chosen by the runtime; Metera never assigns one.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Consumed counters for this sample, when the host knows them.
    #[serde(default)]
    pub tokens: DimensionTokens,
    /// The host's activity classification: `Some(false)` is an idle sample,
    /// `Some(true)` an active one, and `None` is unclassified — neither.
    #[serde(default)]
    pub active: Option<bool>,
    /// Trace attribution completeness the host measured for this sample.
    #[serde(default)]
    pub trace: Option<TraceCompleteness>,
    /// Host-associated, already-redacted metadata. Values are never emitted.
    #[serde(default)]
    pub metadata: Option<BTreeMap<String, String>>,
}

/// The consumed counters one sample carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DimensionTokens {
    #[serde(default)]
    pub input: Option<u64>,
    #[serde(default)]
    pub cached_input: Option<u64>,
    #[serde(default)]
    pub output: Option<u64>,
    #[serde(default)]
    pub total: Option<u64>,
}

/// The hops a traced chain expected and the hops the host observed for one
/// sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TraceCompleteness {
    pub expected_hops: u32,
    pub observed_hops: u32,
}

/// The request one aggregation folds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DimensionAggregationRequest {
    pub samples: Vec<DimensionSample>,
    /// Whether metadata association is in force. When false, sample metadata
    /// is ignored entirely; when true, only presence and key names are
    /// aggregated. Values never cross the boundary in either case.
    #[serde(default)]
    pub associate_metadata: bool,
}

/// An exact ratio, never a float: the caller decides how to display it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ratio {
    pub numerator: u64,
    pub denominator: u64,
    /// The ratio in thousandths, floor-rounded, for a coarse display.
    pub per_mille: u64,
}

impl Ratio {
    fn of(numerator: u64, denominator: u64) -> Option<Self> {
        if denominator == 0 {
            return None;
        }
        Some(Self {
            numerator,
            denominator,
            per_mille: ((numerator as u128) * 1000 / (denominator as u128)) as u64,
        })
    }
}

/// Token totals for one open-label group. `None` means the input overflowed a
/// `u64` and the sum is not representable; `overflowed` says why.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenSums {
    pub input: Option<u64>,
    pub cached_input: Option<u64>,
    pub output: Option<u64>,
    pub total: Option<u64>,
    pub overflowed: bool,
}

/// Idle density for one group: explicit idle samples over the samples the
/// host classified as active or idle. Unclassified samples never move it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdleSummary {
    pub active_samples: u64,
    pub idle_samples: u64,
    pub unclassified_samples: u64,
    /// `None` when the host classified no sample in this group.
    pub density: Option<Ratio>,
}

/// Trace attribution completeness for one group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceSummary {
    pub trace_samples: u64,
    pub complete_samples: u64,
    pub incomplete_samples: u64,
    pub expected_hops: Option<u64>,
    pub observed_hops: Option<u64>,
    /// Observed hops over expected hops across every traced sample; `None`
    /// when no sample expected a hop.
    pub completeness: Option<Ratio>,
}

/// The metadata association a group saw: presence and key names only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataSummary {
    pub metadata_samples: u64,
    pub keys: Vec<String>,
}

/// One open-label group. `labels` is the exact key/value map that grouped the
/// samples, sorted by key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DimensionGroup {
    pub labels: BTreeMap<String, String>,
    pub sample_count: u64,
    /// Samples carrying at least one non-zero token counter.
    pub consumed_samples: u64,
    pub tokens: TokenSums,
    pub idle: IdleSummary,
    pub trace: TraceSummary,
    pub metadata: MetadataSummary,
}

/// The whole aggregation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DimensionAggregation {
    pub sample_count: u64,
    pub duplicate_samples: u64,
    pub conflicting_samples: u64,
    pub groups: Vec<DimensionGroup>,
    /// More distinct label sets existed than [`MAX_DIMENSION_GROUPS`]; the
    /// emitted groups are the first bound many in key order.
    pub truncated: bool,
}

/// A structural refusal from the aggregation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DimensionError {
    code: &'static str,
}

impl DimensionError {
    /// The stable refusal code, suitable for a kernel error envelope.
    pub fn code(&self) -> &'static str {
        self.code
    }
}

impl std::fmt::Display for DimensionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code)
    }
}

impl std::error::Error for DimensionError {}

const INVALID: DimensionError = DimensionError {
    code: "dimensions_invalid",
};
const TOO_LARGE: DimensionError = DimensionError {
    code: "dimensions_too_large",
};

/// Fold the request into open-label groups.
pub fn aggregate(
    request: &DimensionAggregationRequest,
) -> Result<DimensionAggregation, DimensionError> {
    if request.samples.len() > MAX_DIMENSION_SAMPLES {
        return Err(TOO_LARGE);
    }
    let mut seen: BTreeMap<&str, &DimensionSample> = BTreeMap::new();
    let mut groups: BTreeMap<BTreeMap<String, String>, GroupAccumulator> = BTreeMap::new();
    let mut duplicate_samples = 0u64;
    let mut conflicting_samples = 0u64;
    for sample in &request.samples {
        validate_sample(sample, request.associate_metadata)?;
        if let Some(first) = seen.get(sample.sample_id.as_str()) {
            duplicate_samples += 1;
            if *first != sample {
                conflicting_samples += 1;
            }
            continue;
        }
        seen.insert(&sample.sample_id, sample);
        groups
            .entry(sample.labels.clone())
            .or_default()
            .add(sample, request.associate_metadata);
    }
    let truncated = groups.len() > MAX_DIMENSION_GROUPS;
    let groups = groups
        .into_iter()
        .take(MAX_DIMENSION_GROUPS)
        .map(|(labels, accumulator)| accumulator.finish(labels))
        .collect();
    Ok(DimensionAggregation {
        sample_count: request.samples.len() as u64 - duplicate_samples,
        duplicate_samples,
        conflicting_samples,
        groups,
        truncated,
    })
}

fn validate_sample(
    sample: &DimensionSample,
    associate_metadata: bool,
) -> Result<(), DimensionError> {
    valid_id(&sample.sample_id)?;
    if sample.labels.len() > MAX_DIMENSION_LABELS {
        return Err(TOO_LARGE);
    }
    for (key, value) in &sample.labels {
        if key.is_empty()
            || key.len() > MAX_LABEL_KEY_BYTES
            || value.len() > MAX_LABEL_VALUE_BYTES
            || key.chars().chain(value.chars()).any(char::is_control)
        {
            return Err(INVALID);
        }
    }
    if let Some(trace) = sample.trace
        && (trace.expected_hops > MAX_TRACE_HOPS || trace.observed_hops > MAX_TRACE_HOPS)
    {
        return Err(TOO_LARGE);
    }
    if associate_metadata && let Some(metadata) = &sample.metadata {
        if metadata.len() > MAX_METADATA_ENTRIES {
            return Err(TOO_LARGE);
        }
        for (key, value) in metadata {
            if key.is_empty()
                || key.len() > MAX_METADATA_KEY_BYTES
                || value.len() > MAX_METADATA_VALUE_BYTES
            {
                return Err(INVALID);
            }
        }
    }
    Ok(())
}

fn valid_id(value: &str) -> Result<(), DimensionError> {
    if value.is_empty()
        || value.len() > MAX_DIMENSION_ID_BYTES
        || value.chars().any(char::is_control)
    {
        return Err(INVALID);
    }
    Ok(())
}

#[derive(Default)]
struct GroupAccumulator {
    sample_count: u64,
    consumed_samples: u64,
    input: u128,
    cached_input: u128,
    output: u128,
    total: u128,
    input_seen: bool,
    cached_input_seen: bool,
    output_seen: bool,
    total_seen: bool,
    overflowed: bool,
    active_samples: u64,
    idle_samples: u64,
    unclassified_samples: u64,
    trace_samples: u64,
    complete_samples: u64,
    incomplete_samples: u64,
    expected_hops: u128,
    observed_hops: u128,
    expected_seen: bool,
    observed_seen: bool,
    metadata_samples: u64,
    metadata_keys: BTreeSet<String>,
}

impl GroupAccumulator {
    fn add(&mut self, sample: &DimensionSample, associate_metadata: bool) {
        self.sample_count += 1;
        let tokens = sample.tokens;
        let consumed = [
            tokens.input,
            tokens.cached_input,
            tokens.output,
            tokens.total,
        ]
        .into_iter()
        .flatten()
        .any(|count| count > 0);
        if consumed {
            self.consumed_samples += 1;
        }
        add_count(&mut self.input, &mut self.input_seen, tokens.input);
        add_count(
            &mut self.cached_input,
            &mut self.cached_input_seen,
            tokens.cached_input,
        );
        add_count(&mut self.output, &mut self.output_seen, tokens.output);
        add_count(&mut self.total, &mut self.total_seen, tokens.total);
        match sample.active {
            Some(true) => self.active_samples += 1,
            Some(false) => self.idle_samples += 1,
            None => self.unclassified_samples += 1,
        }
        if let Some(trace) = sample.trace {
            self.trace_samples += 1;
            if trace.expected_hops > 0 && trace.observed_hops >= trace.expected_hops {
                self.complete_samples += 1;
            } else {
                self.incomplete_samples += 1;
            }
            add_count(
                &mut self.expected_hops,
                &mut self.expected_seen,
                Some(trace.expected_hops as u64),
            );
            add_count(
                &mut self.observed_hops,
                &mut self.observed_seen,
                Some(trace.observed_hops as u64),
            );
        }
        if associate_metadata && let Some(metadata) = &sample.metadata {
            self.metadata_samples += 1;
            self.metadata_keys.extend(metadata.keys().cloned());
        }
    }

    fn finish(self, labels: BTreeMap<String, String>) -> DimensionGroup {
        let overflowed = self.overflowed
            || [self.input, self.cached_input, self.output, self.total]
                .into_iter()
                .any(|sum| sum > u64::MAX as u128);
        let output = |sum: u128, seen: bool| seen.then(|| u64::try_from(sum).ok()).flatten();
        DimensionGroup {
            labels,
            sample_count: self.sample_count,
            consumed_samples: self.consumed_samples,
            tokens: TokenSums {
                input: output(self.input, self.input_seen),
                cached_input: output(self.cached_input, self.cached_input_seen),
                output: output(self.output, self.output_seen),
                total: output(self.total, self.total_seen),
                overflowed,
            },
            idle: IdleSummary {
                active_samples: self.active_samples,
                idle_samples: self.idle_samples,
                unclassified_samples: self.unclassified_samples,
                density: Ratio::of(self.idle_samples, self.active_samples + self.idle_samples),
            },
            trace: TraceSummary {
                trace_samples: self.trace_samples,
                complete_samples: self.complete_samples,
                incomplete_samples: self.incomplete_samples,
                expected_hops: output(self.expected_hops, self.expected_seen),
                observed_hops: output(self.observed_hops, self.observed_seen),
                completeness: Ratio::of(
                    u64::try_from(self.observed_hops).unwrap_or(u64::MAX),
                    u64::try_from(self.expected_hops).unwrap_or(u64::MAX),
                ),
            },
            metadata: MetadataSummary {
                metadata_samples: self.metadata_samples,
                keys: self.metadata_keys.into_iter().collect(),
            },
        }
    }
}

fn add_count(sum: &mut u128, seen: &mut bool, count: Option<u64>) {
    if let Some(count) = count {
        *seen = true;
        *sum = sum.saturating_add(count as u128);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn sample(id: &str, labels: &[(&str, &str)]) -> DimensionSample {
        DimensionSample {
            sample_id: id.to_owned(),
            labels: labels
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            tokens: DimensionTokens::default(),
            active: None,
            trace: None,
            metadata: None,
        }
    }

    fn request(
        samples: Vec<DimensionSample>,
        associate_metadata: bool,
    ) -> DimensionAggregationRequest {
        DimensionAggregationRequest {
            samples,
            associate_metadata,
        }
    }

    #[test]
    fn groups_by_open_labels_without_naming_a_business_dimension() {
        let mut first = sample("a", &[("trigger_kind", "wake"), ("outcome", "empty")]);
        first.active = Some(false);
        let mut second = sample("b", &[("trigger_kind", "wake"), ("outcome", "empty")]);
        second.active = Some(false);
        let mut third = sample("c", &[("phase", "tool")]);
        third.active = Some(true);
        third.tokens.total = Some(30);
        let aggregation = aggregate(&request(vec![first, second, third], false)).unwrap();
        assert_eq!(aggregation.sample_count, 3);
        assert_eq!(aggregation.groups.len(), 2);
        let empty = &aggregation.groups[0];
        assert_eq!(empty.sample_count, 2);
        assert_eq!(empty.idle.idle_samples, 2);
        assert_eq!(empty.idle.density.unwrap().per_mille, 1000);
        let tool = &aggregation.groups[1];
        assert_eq!(tool.consumed_samples, 1);
        assert_eq!(tool.tokens.total, Some(30));
        assert_eq!(tool.idle.density.unwrap().per_mille, 0);
    }

    #[test]
    fn duplicate_samples_count_once_and_conflicts_are_named() {
        let first = sample("same", &[("outcome", "ok")]);
        let mut conflict = sample("same", &[("outcome", "error")]);
        conflict.active = Some(true);
        let aggregation = aggregate(&request(vec![first, conflict], false)).unwrap();
        assert_eq!(aggregation.sample_count, 1);
        assert_eq!(aggregation.duplicate_samples, 1);
        assert_eq!(aggregation.conflicting_samples, 1);
        assert_eq!(aggregation.groups[0].labels["outcome"], "ok");
    }

    #[test]
    fn trace_completeness_is_exact_and_unclassified_idle_is_not_active() {
        let mut driven = sample("t1", &[("trigger_kind", "timer")]);
        driven.active = Some(true);
        driven.trace = Some(TraceCompleteness {
            expected_hops: 3,
            observed_hops: 2,
        });
        let mut complete = sample("t2", &[("trigger_kind", "timer")]);
        complete.active = Some(false);
        complete.trace = Some(TraceCompleteness {
            expected_hops: 2,
            observed_hops: 3,
        });
        let mut unknown = sample("t3", &[("trigger_kind", "timer")]);
        unknown.trace = Some(TraceCompleteness {
            expected_hops: 2,
            observed_hops: 0,
        });
        let aggregation = aggregate(&request(vec![driven, complete, unknown], false)).unwrap();
        let group = &aggregation.groups[0];
        assert_eq!(group.idle.active_samples, 1);
        assert_eq!(group.idle.idle_samples, 1);
        assert_eq!(group.idle.unclassified_samples, 1);
        assert_eq!(group.idle.density.unwrap().numerator, 1);
        assert_eq!(group.idle.density.unwrap().denominator, 2);
        assert_eq!(group.trace.trace_samples, 3);
        assert_eq!(group.trace.complete_samples, 1);
        assert_eq!(group.trace.incomplete_samples, 2);
        assert_eq!(group.trace.expected_hops, Some(7));
        assert_eq!(group.trace.observed_hops, Some(5));
        assert_eq!(group.trace.completeness.unwrap().per_mille, 714);
    }

    #[test]
    fn metadata_association_is_switchable_and_never_emits_values() {
        let mut associated = sample("m1", &[("outcome", "ok")]);
        associated.metadata = Some(BTreeMap::from([
            ("chain".to_owned(), "private-canary-value".to_owned()),
            ("run".to_owned(), "run-1".to_owned()),
        ]));
        let off = aggregate(&request(vec![associated.clone()], false)).unwrap();
        assert_eq!(off.groups[0].metadata.metadata_samples, 0);
        assert!(off.groups[0].metadata.keys.is_empty());
        let on = aggregate(&request(vec![associated], true)).unwrap();
        assert_eq!(on.groups[0].metadata.metadata_samples, 1);
        assert_eq!(on.groups[0].metadata.keys, vec!["chain", "run"]);
        let wire = serde_json::to_string(&on).unwrap();
        assert!(
            !wire.contains("private-canary-value"),
            "metadata values never reach the result: {wire}"
        );
        assert!(!wire.contains("run-1"));
    }

    #[test]
    fn oversized_or_control_bearing_inputs_are_refused() {
        let mut too_many = sample("x", &[]);
        too_many.labels = (0..=MAX_DIMENSION_LABELS)
            .map(|index| (format!("k{index}"), "v".to_owned()))
            .collect();
        assert_eq!(
            aggregate(&request(vec![too_many], false))
                .unwrap_err()
                .code(),
            "dimensions_too_large"
        );
        let mut control = sample("x", &[]);
        control
            .labels
            .insert("outcome".to_owned(), "bad\nvalue".to_owned());
        assert_eq!(
            aggregate(&request(vec![control], false))
                .unwrap_err()
                .code(),
            "dimensions_invalid"
        );
        let mut huge_metadata = sample("x", &[]);
        huge_metadata.metadata = Some(BTreeMap::from([(
            "k".to_owned(),
            "v".repeat(MAX_METADATA_VALUE_BYTES + 1),
        )]));
        assert_eq!(
            aggregate(&request(vec![huge_metadata], true))
                .unwrap_err()
                .code(),
            "dimensions_invalid"
        );
    }

    #[test]
    fn the_result_is_deterministic_and_serializes_as_camel_case() {
        let mut first = sample("a", &[("outcome", "ok")]);
        first.tokens.input = Some(4);
        first.tokens.output = Some(2);
        first.trace = Some(TraceCompleteness {
            expected_hops: 2,
            observed_hops: 2,
        });
        let aggregation = aggregate(&request(vec![first], false)).unwrap();
        let wire = serde_json::to_value(&aggregation).unwrap();
        assert_eq!(wire["sampleCount"], 1);
        assert_eq!(wire["groups"][0]["tokens"]["input"], 4);
        assert_eq!(wire["groups"][0]["trace"]["completeness"]["perMille"], 1000);
        assert_eq!(
            serde_json::to_string(&aggregation).unwrap(),
            serde_json::to_string(&aggregation).unwrap()
        );
        assert_eq!(json!(wire["groups"][0]["idle"]["density"]), Value::Null);
    }
}
