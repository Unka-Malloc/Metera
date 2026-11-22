pub use acop_usage_core::{InputAccounting, ReportedTokens};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::Value;
use std::collections::BTreeMap;

/// Resolve the wire position a renamed name field occupies. Payloads
/// serialized under the published `metera.kernel.v1` vocabulary carried the
/// counter, allocation and day names under positions the current schema no
/// longer claims, so a stored v1 value arrives with exactly one field the
/// schema does not recognize holding that name. Anything else keeps the
/// strict shape: extras alongside the declared name, several unrecognized
/// fields and non-string stand-ins are all refusals.
pub(crate) fn legacy_name<E: serde::de::Error>(
    name: Option<String>,
    rest: BTreeMap<String, Value>,
    expected: &'static [&'static str],
) -> Result<Option<String>, E> {
    match (name, rest.len()) {
        (Some(name), 0) => Ok(Some(name)),
        (None, 0) => Ok(None),
        (None, 1) => match rest.into_iter().next() {
            Some((_, Value::String(name))) => Ok(Some(name)),
            Some((_, Value::Null)) => Ok(None),
            Some((field, _)) => Err(E::unknown_field(&field, expected)),
            None => unreachable!(),
        },
        _ => Err(E::unknown_field(
            rest.keys().next().map_or("", String::as_str),
            expected,
        )),
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Counts {
    pub prompt: Option<u64>,
    pub cached: Option<u64>,
    pub completion: Option<u64>,
    pub total: Option<u64>,
    pub requests: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelCounts {
    pub model: Option<String>,
    pub counts: Counts,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageCounter {
    pub id: String,
    pub reported: ReportedTokens,
    pub counts: Counts,
    pub models: Vec<ModelCounts>,
}

impl<'de> Deserialize<'de> for UsageCounter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            id: Option<String>,
            reported: ReportedTokens,
            counts: Counts,
            models: Vec<ModelCounts>,
            #[serde(flatten)]
            rest: BTreeMap<String, Value>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let id = legacy_name(wire.id, wire.rest, &["id", "reported", "counts", "models"])?
            .ok_or_else(|| D::Error::missing_field("id"))?;
        Ok(Self {
            id,
            reported: wire.reported,
            counts: wire.counts,
            models: wire.models,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageAllocation {
    pub counter_id: String,
    pub model: Option<String>,
    pub counts: Counts,
    pub first_seen: f64,
    pub last_seen: f64,
    pub time_inferred: bool,
}

impl<'de> Deserialize<'de> for UsageAllocation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            counter_id: Option<String>,
            model: Option<String>,
            counts: Counts,
            first_seen: f64,
            last_seen: f64,
            time_inferred: bool,
            #[serde(flatten)]
            rest: BTreeMap<String, Value>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let counter_id = legacy_name(
            wire.counter_id,
            wire.rest,
            &[
                "counterId",
                "model",
                "counts",
                "firstSeen",
                "lastSeen",
                "timeInferred",
            ],
        )?
        .ok_or_else(|| D::Error::missing_field("counterId"))?;
        Ok(Self {
            counter_id,
            model: wire.model,
            counts: wire.counts,
            first_seen: wire.first_seen,
            last_seen: wire.last_seen,
            time_inferred: wire.time_inferred,
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UsageIssue {
    UnknownMetric,
    UnknownCoverage,
    ConflictingCounters,
    IncompleteAttribution,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionUsage {
    pub id: String,
    pub input_accounting: InputAccounting,
    pub started_at: f64,
    pub last_activity_at: f64,
    pub counts: Counts,
    pub models: Vec<ModelCounts>,
    pub counters: Vec<UsageCounter>,
    pub allocations: Vec<UsageAllocation>,
    pub allocation_complete: bool,
    pub issues: Vec<UsageIssue>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageCursor {
    pub id: String,
    pub input_accounting: InputAccounting,
    pub counts: Counts,
    pub models: Vec<ModelCounts>,
    pub counters: Vec<UsageCounter>,
    pub allocation_complete: bool,
    pub issues: Vec<UsageIssue>,
}

impl From<&SessionUsage> for UsageCursor {
    fn from(session: &SessionUsage) -> Self {
        Self {
            id: session.id.clone(),
            input_accounting: session.input_accounting,
            counts: session.counts,
            models: session.models.clone(),
            counters: session.counters.clone(),
            allocation_complete: session.allocation_complete,
            issues: session.issues.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdvanceInput {
    pub previous: Option<UsageCursor>,
    pub current: UsageCursor,
    pub count_initial: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdvanceKind {
    Baseline,
    Delta,
    Reset,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageAdvance {
    pub kind: AdvanceKind,
    pub delta: Option<Counts>,
    pub models: Vec<ModelCounts>,
    pub counters: Vec<CounterAdvance>,
    pub attribution_gap: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CounterAdvance {
    pub id: String,
    pub delta: Counts,
    pub models: Vec<ModelCounts>,
    pub attribution_gap: bool,
}

impl<'de> Deserialize<'de> for CounterAdvance {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            id: Option<String>,
            delta: Counts,
            models: Vec<ModelCounts>,
            attribution_gap: bool,
            #[serde(flatten)]
            rest: BTreeMap<String, Value>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let id = legacy_name(
            wire.id,
            wire.rest,
            &["id", "delta", "models", "attributionGap"],
        )?
        .ok_or_else(|| D::Error::missing_field("id"))?;
        Ok(Self {
            id,
            delta: wire.delta,
            models: wire.models,
            attribution_gap: wire.attribution_gap,
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StoreUsageFailure {
    CounterOverflow,
    IncompleteReading,
    InconsistentReading,
    SeriesMismatch,
}

impl std::fmt::Display for StoreUsageFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::CounterOverflow => "usage_counter_overflow",
            Self::IncompleteReading => "usage_reading_incomplete",
            Self::InconsistentReading => "usage_reading_inconsistent",
            Self::SeriesMismatch => "usage_series_mismatch",
        })
    }
}

impl std::error::Error for StoreUsageFailure {}
