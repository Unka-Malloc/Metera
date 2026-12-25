//! Unidirectional, dependency-free read probes for cross-layer observability.
//!
//! Silverboom components above Metera — A4AA, Nomosica, Telostate, Fairliny
//! and hosts like them — often need one small observability surface without
//! linking to one another's implementation crates. This module is that seam:
//! a component supplies a [`ReadOnlyProbe`], the collector binds the probe to
//! the host-known component and instance identity, and every pull returns an
//! immutable [`ProbeCollection`]. The trait has no write, flush, repair or
//! cursor-advance method. Metera never opens an upstream business-state store
//! through this API and never sends a mutation back across the layer boundary;
//! the probe implementation is the component's own read-only adapter.
//!
//! The same collection renders as Prometheus/OpenMetrics text for a host's
//! read-only `/metrics` route. Exact decimal text is preserved end to end —
//! no binary floating point enters token or balance accounting. Unknown or
//! absent measurements stay absent rather than becoming zero.

use crate::export;
use crate::gateway::UsageDocument;
use crate::journal::{FactPage, MAX_FACT_PAGE, MeteringFact};
use crate::resource::{TargetCandidate, TargetMatcher, filtered_process_snapshots};
use crate::source_host::UsageSourceHost;
use crate::usage_ledger::LedgerResult;
use serde::{Deserialize, Serialize, de};
use std::collections::BTreeSet;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use token_usage_detector::names::is_namespaced;
use token_usage_detector::usage::ExactNumber;

/// The wire version of the serialized probe collection.
pub const PROBE_SCHEMA_VERSION: u64 = 1;

/// The most component probes one collector pulls. A process-wide observability
/// surface is a bounded summary, never a fan-out unbounded by configuration.
pub const MAX_PROBES: usize = 64;

/// The most token or balance series one component reading may carry. Broader
/// detail belongs in the component's own ledger, not in a scrape summary.
pub const MAX_READING_SERIES: usize = 128;

/// The longest component, instance or label-carried identity accepted.
pub const MAX_IDENTITY_BYTES: usize = 128;

/// An exact decimal in a probe reading.
///
/// JSON string form is canonical because JSON itself does not promise decimal
/// precision. Integer JSON numbers are accepted at the boundary for ergonomic
/// producers; fractional numbers are not, because deserializing them through a
/// binary floating-point representation would already have lost the input.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ProbeNumber(ExactNumber);

impl ProbeNumber {
    /// Parse exact decimal text using the same bounded decimal rule Metera's
    /// ledger uses.
    pub fn parse(text: &str) -> Option<Self> {
        ExactNumber::parse(text).map(Self)
    }

    /// One non-negative integer.
    pub fn integer(value: u64) -> Self {
        ExactNumber::parse(&value.to_string())
            .map(Self)
            .expect("u64 decimal text is inside the exact-number bound")
    }

    /// Whether the number is negative.
    pub const fn is_negative(self) -> bool {
        self.0.is_negative()
    }

    /// Exact decimal text with no exponent and no rounding.
    pub fn to_canonical_string(self) -> String {
        self.0.to_canonical_string()
    }
}

impl fmt::Display for ProbeNumber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_canonical_string())
    }
}

impl Serialize for ProbeNumber {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_canonical_string())
    }
}

impl<'de> Deserialize<'de> for ProbeNumber {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = ProbeNumber;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("exact decimal text or an integer")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                ProbeNumber::parse(value).ok_or_else(|| E::custom("invalid exact decimal"))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                self.visit_str(&value)
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(ProbeNumber::integer(value))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                ProbeNumber::parse(&value.to_string())
                    .ok_or_else(|| E::custom("invalid exact decimal"))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// One cumulative token counter reading. `kind` is normally `input`, `output`,
/// `cached_input` or `total`; a provider-native leaf is allowed so an upstream
/// adapter does not have to rename the counter it read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TokenCounter {
    pub kind: String,
    pub value: ProbeNumber,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl TokenCounter {
    pub fn new(kind: impl Into<String>, value: ProbeNumber) -> Self {
        Self {
            kind: kind.into(),
            value,
            model: None,
            source: None,
            scope: None,
        }
    }
}

/// One point-in-time remaining-balance or quota reading.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BalanceGauge {
    /// Namespaced metric identity, for example `balance.example/credit.remaining`.
    pub metric: String,
    pub value: ProbeNumber,
    /// The producer's own unit (`USD`, `tokens`, `percent`, ...), verbatim.
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// Process resource measurements. Counter fields are cumulative since process
/// start; gauge fields are point-in-time samples. Unsupported platform data
/// stays absent rather than reading as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessResources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_seconds_total: Option<ProbeNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_fds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_read_bytes_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_write_bytes_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_seconds: Option<ProbeNumber>,
}

/// The immutable measurements one probe pull returns. Identity is deliberately
/// absent: the collector binds component and instance from host configuration,
/// so a payload cannot attach itself to another component.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProbeReading {
    /// RFC3339 instant at which the upstream adapter took the reading. When
    /// absent the collector's own pull instant is the observability timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    #[serde(default)]
    pub tokens: Vec<TokenCounter>,
    #[serde(default)]
    pub balances: Vec<BalanceGauge>,
    #[serde(default)]
    pub process: ProcessResources,
}

/// A bounded probe failure. Error detail is for the host's diagnostics; the
/// metrics surface publishes only health, never error text as a label.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProbeError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl ProbeError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: bounded_error_text(code.into(), 64),
            message: bounded_error_text(message.into(), 240),
            retryable: true,
        }
    }

    pub fn permanent(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            retryable: false,
            ..Self::new(code, message)
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::permanent("probe_reading_invalid", message)
    }
}

fn bounded_error_text(text: String, cap: usize) -> String {
    text.chars()
        .filter(|character| !character.is_control())
        .take(cap)
        .collect()
}

impl fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.code)
    }
}

impl std::error::Error for ProbeError {}

/// The read-only port an upstream component implements.
///
/// Implementations must only read already-materialized business or runtime
/// state. They must not write, compact, repair, flush, rotate, delete or move
/// a cursor in that state as a consequence of observation. Metera keeps the
/// dependency direction one way by knowing nothing about the implementation —
/// and the method set gives the collector no reverse mutation operation to
/// invoke.
pub trait ReadOnlyProbe: Send + Sync {
    fn read(&self) -> Result<ProbeReading, ProbeError>;
}

impl<F> ReadOnlyProbe for F
where
    F: Fn() -> Result<ProbeReading, ProbeError> + Send + Sync,
{
    fn read(&self) -> Result<ProbeReading, ProbeError> {
        self()
    }
}

impl<T> ReadOnlyProbe for Arc<T>
where
    T: ReadOnlyProbe + ?Sized,
{
    fn read(&self) -> Result<ProbeReading, ProbeError> {
        (**self).read()
    }
}

/// A fixed reading, useful for tests and for an upstream adapter that already
/// materialized a snapshot elsewhere.
#[derive(Clone, Debug)]
pub struct StaticProbe {
    reading: ProbeReading,
}

impl StaticProbe {
    pub fn new(reading: ProbeReading) -> Self {
        Self { reading }
    }
}

impl ReadOnlyProbe for StaticProbe {
    fn read(&self) -> Result<ProbeReading, ProbeError> {
        Ok(self.reading.clone())
    }
}

/// Process resource probe backed by Metera's platform read-only process
/// enumeration. `current` reports this process; `targets` aggregates the
/// caller-selected target set. No process control API is used: enumeration is
/// sampling only, never signal, stop, restart or write.
#[derive(Clone, Debug)]
pub struct ProcessProbe {
    targets: Option<Vec<TargetCandidate>>,
}

impl ProcessProbe {
    /// Sample the current process, including CPU time where the platform
    /// exposes it.
    pub fn current() -> Self {
        Self { targets: None }
    }

    /// Aggregate processes matching an explicit target catalog. This is the
    /// read-only form of [`crate::resource::scan`], without its JSON report.
    pub fn targets(targets: impl IntoIterator<Item = TargetCandidate>) -> Self {
        Self {
            targets: Some(targets.into_iter().collect()),
        }
    }
}

impl ReadOnlyProbe for ProcessProbe {
    fn read(&self) -> Result<ProbeReading, ProbeError> {
        let process = match &self.targets {
            None => {
                let pid = i64::from(std::process::id());
                let snapshots = filtered_process_snapshots(|candidate, _| candidate == pid);
                let mut resources = resources_from_snapshots(&snapshots);
                resources.cpu_seconds_total = current_cpu_seconds_total();
                resources.threads = current_thread_count();
                resources.open_fds = current_open_fd_count();
                resources
            }
            Some(targets) => {
                let matcher = TargetMatcher::new(targets.clone());
                let snapshots = filtered_process_snapshots(|_, name| matcher.matches(name));
                let grouped = matcher.group(snapshots);
                let processes = grouped
                    .iter()
                    .flat_map(|agent| agent.processes.clone())
                    .collect::<Vec<_>>();
                resources_from_snapshots(&processes)
            }
        };
        Ok(ProbeReading {
            process,
            ..ProbeReading::default()
        })
    }
}

fn resources_from_snapshots(snapshots: &[crate::resource::ProcessSnapshot]) -> ProcessResources {
    let resident = snapshots
        .iter()
        .map(|process| process.rss_bytes)
        .fold(0u64, u64::saturating_add);
    ProcessResources {
        resident_memory_bytes: (resident > 0).then_some(resident),
        disk_read_bytes_total: sum_optional(snapshots.iter().map(|p| p.disk_read_bytes)),
        disk_write_bytes_total: sum_optional(snapshots.iter().map(|p| p.disk_write_bytes)),
        ..ProcessResources::default()
    }
}

fn sum_optional(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut sum = 0u64;
    let mut saw = false;
    for value in values {
        // A partially missing counter is not a partial truth: the aggregate is
        // absent until every selected process exposes the same counter.
        sum = sum.saturating_add(value?);
        saw = true;
    }
    saw.then_some(sum)
}

#[cfg(unix)]
fn current_cpu_seconds_total() -> Option<ProbeNumber> {
    // SAFETY: getrusage writes one process-owned rusage structure and performs
    // no mutation of the process being observed.
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return None;
    }
    let user = timeval_micros(usage.ru_utime);
    let system = timeval_micros(usage.ru_stime);
    let total = user.checked_add(system)?;
    ProbeNumber::parse(&format!("{}.{:06}", total / 1_000_000, total % 1_000_000))
}

#[cfg(not(unix))]
fn current_cpu_seconds_total() -> Option<ProbeNumber> {
    None
}

#[cfg(unix)]
fn timeval_micros(value: libc::timeval) -> i128 {
    i128::from(value.tv_sec) * 1_000_000 + i128::from(value.tv_usec)
}

#[cfg(target_os = "linux")]
fn current_thread_count() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:")?.trim().parse::<u64>().ok())
}

#[cfg(target_os = "macos")]
fn current_thread_count() -> Option<u64> {
    // SAFETY: the task-info buffer matches the requested flavor and remains
    // valid for the duration of the read-only query.
    let mut info = unsafe { std::mem::zeroed::<libc::proc_taskinfo>() };
    let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast::<libc::c_void>(),
            size,
        )
    };
    (written == size && info.pti_threadnum > 0).then_some(info.pti_threadnum as u64)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn current_thread_count() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn current_open_fd_count() -> Option<u64> {
    let entries = std::fs::read_dir("/proc/self/fd").ok()?;
    Some(entries.count() as u64)
}

#[cfg(target_os = "macos")]
fn current_open_fd_count() -> Option<u64> {
    // SAFETY: proc_bsdinfo is plain integer data and the buffer layout and
    // size match the requested BSD-info flavor.
    let mut info = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast::<libc::c_void>(),
            size,
        )
    };
    (written == size).then_some(u64::from(info.pbi_nfiles))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn current_open_fd_count() -> Option<u64> {
    None
}

/// One host-bound probe registration.
pub struct ProbeTarget {
    component: String,
    instance: String,
    probe: Arc<dyn ReadOnlyProbe>,
}

impl ProbeTarget {
    /// Bind a probe to the identity the host knows. The reading itself cannot
    /// override this identity, which keeps the cross-layer pull unidirectional.
    pub fn new(
        component: impl Into<String>,
        instance: impl Into<String>,
        probe: impl ReadOnlyProbe + 'static,
    ) -> Result<Self, ProbeError> {
        Self::shared(component, instance, Arc::new(probe))
    }

    /// Bind an already shared probe.
    pub fn shared(
        component: impl Into<String>,
        instance: impl Into<String>,
        probe: Arc<dyn ReadOnlyProbe>,
    ) -> Result<Self, ProbeError> {
        let component = component.into();
        let instance = instance.into();
        validate_identity("component", &component)?;
        validate_identity("instance", &instance)?;
        Ok(Self {
            component,
            instance,
            probe,
        })
    }

    pub fn component(&self) -> &str {
        &self.component
    }

    pub fn instance(&self) -> &str {
        &self.instance
    }
}

fn validate_identity(field: &str, value: &str) -> Result<(), ProbeError> {
    if value.trim().is_empty()
        || value.len() > MAX_IDENTITY_BYTES
        || value.chars().any(char::is_control)
    {
        return Err(ProbeError::permanent(
            "probe_identity_invalid",
            format!("{field} must be non-empty, bounded and printable"),
        ));
    }
    Ok(())
}

/// One probe pull outcome. A failed component reports `ok: false` beside the
/// successful components instead of failing the whole observability surface.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProbeOutcome {
    pub component: String,
    pub instance: String,
    pub ok: bool,
    /// Collector-side pull instant in RFC3339 form.
    pub observed_at: String,
    pub duration_micros: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading: Option<ProbeReading>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProbeError>,
}

/// The immutable result of pulling every registered probe once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProbeCollection {
    pub schema_version: u64,
    pub observed_at: String,
    pub outcomes: Vec<ProbeOutcome>,
}

impl ProbeCollection {
    /// Validate a collection received over the wire. The in-process collector
    /// enforces these bounds as it builds; a deserializer does not, so a host
    /// importing a snapshot calls this before rendering it.
    pub fn validate(&self) -> Result<(), ProbeError> {
        if self.schema_version != PROBE_SCHEMA_VERSION {
            return Err(ProbeError::permanent(
                "probe_schema_unsupported",
                format!("schema version must be {PROBE_SCHEMA_VERSION}"),
            ));
        }
        if self.outcomes.len() > MAX_PROBES {
            return Err(ProbeError::permanent(
                "probe_fanout_invalid",
                format!("at most {MAX_PROBES} outcomes may be reported"),
            ));
        }
        if OffsetDateTime::parse(&self.observed_at, &Rfc3339).is_err() {
            return Err(ProbeError::invalid("collection observedAt must be RFC3339"));
        }
        let mut identities = BTreeSet::new();
        for outcome in &self.outcomes {
            validate_identity("component", &outcome.component)?;
            validate_identity("instance", &outcome.instance)?;
            if !identities.insert((&outcome.component, &outcome.instance)) {
                return Err(ProbeError::permanent(
                    "probe_identity_duplicate",
                    "component and instance identities must be unique",
                ));
            }
            if OffsetDateTime::parse(&outcome.observed_at, &Rfc3339).is_err() {
                return Err(ProbeError::invalid("outcome observedAt must be RFC3339"));
            }
            match (&outcome.reading, &outcome.error) {
                (Some(reading), None) if outcome.ok => validate_reading(reading)?,
                (None, Some(_)) if !outcome.ok => {}
                _ => {
                    return Err(ProbeError::invalid(
                        "an outcome is either ok with a reading or failed with an error",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn successful(&self) -> impl Iterator<Item = &ProbeOutcome> {
        self.outcomes.iter().filter(|outcome| outcome.ok)
    }
}

/// Bounded fan-out over registered read-only probes.
#[derive(Default)]
pub struct ProbeCollector {
    targets: Vec<ProbeTarget>,
}

impl ProbeCollector {
    pub fn new(targets: impl IntoIterator<Item = ProbeTarget>) -> Result<Self, ProbeError> {
        let targets: Vec<_> = targets.into_iter().collect();
        if targets.len() > MAX_PROBES {
            return Err(ProbeError::permanent(
                "probe_fanout_invalid",
                format!("at most {MAX_PROBES} probes may be registered"),
            ));
        }
        let mut identities = BTreeSet::new();
        for target in &targets {
            if !identities.insert((target.component.clone(), target.instance.clone())) {
                return Err(ProbeError::permanent(
                    "probe_identity_duplicate",
                    "component and instance identities must be unique",
                ));
            }
        }
        Ok(Self { targets })
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.targets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// Pull every probe once. Panics and read errors are isolated to their own
    /// outcome: observability must never take down or blank the host because
    /// one upstream adapter failed.
    pub fn collect(&self) -> ProbeCollection {
        let observed_at = rfc3339_now();
        let outcomes = self
            .targets
            .iter()
            .map(|target| {
                let started = Instant::now();
                let pulled = catch_unwind(AssertUnwindSafe(|| target.probe.read()));
                let duration_micros = micros(started.elapsed());
                let (ok, reading, error) = match pulled {
                    Ok(Ok(reading)) => match validate_reading(&reading) {
                        Ok(()) => (true, Some(reading), None),
                        Err(error) => (false, None, Some(error)),
                    },
                    Ok(Err(error)) => (false, None, Some(error)),
                    Err(_) => (
                        false,
                        None,
                        Some(ProbeError::new(
                            "probe_panicked",
                            "the probe panicked without detail crossing the observability boundary",
                        )),
                    ),
                };
                ProbeOutcome {
                    component: target.component.clone(),
                    instance: target.instance.clone(),
                    ok,
                    observed_at: observed_at.clone(),
                    duration_micros,
                    reading,
                    error,
                }
            })
            .collect();
        ProbeCollection {
            schema_version: PROBE_SCHEMA_VERSION,
            observed_at,
            outcomes,
        }
    }
}

fn validate_reading(reading: &ProbeReading) -> Result<(), ProbeError> {
    if let Some(observed_at) = &reading.observed_at
        && OffsetDateTime::parse(observed_at, &Rfc3339).is_err()
    {
        return Err(ProbeError::invalid("observedAt must be RFC3339"));
    }
    if reading.tokens.len() > MAX_READING_SERIES || reading.balances.len() > MAX_READING_SERIES {
        return Err(ProbeError::invalid(format!(
            "at most {MAX_READING_SERIES} series per category may be reported"
        )));
    }
    let mut token_series = BTreeSet::new();
    for token in &reading.tokens {
        if token.kind.trim().is_empty()
            || token.kind.len() > MAX_IDENTITY_BYTES
            || token.kind.chars().any(char::is_control)
            || token.value.is_negative()
        {
            return Err(ProbeError::invalid(
                "token counter kind or value is invalid",
            ));
        }
        for label in [&token.model, &token.source, &token.scope]
            .into_iter()
            .flatten()
        {
            validate_identity("token label", label)?;
        }
        if !token_series.insert((
            token.kind.as_str(),
            token.model.as_deref(),
            token.scope.as_deref(),
            token.source.as_deref(),
        )) {
            return Err(ProbeError::invalid("duplicate token series identity"));
        }
    }
    let mut balance_series = BTreeSet::new();
    for balance in &reading.balances {
        if !is_namespaced(&balance.metric)
            || balance.unit.trim().is_empty()
            || balance.unit.len() > 32
            || balance.unit.chars().any(char::is_control)
        {
            return Err(ProbeError::invalid("balance metric or unit is invalid"));
        }
        if let Some(scope) = &balance.scope {
            validate_identity("balance scope", scope)?;
        }
        if !balance_series.insert((
            balance.metric.as_str(),
            balance.scope.as_deref(),
            balance.unit.as_str(),
        )) {
            return Err(ProbeError::invalid("duplicate balance series identity"));
        }
    }
    if reading
        .process
        .cpu_seconds_total
        .is_some_and(ProbeNumber::is_negative)
        || reading
            .process
            .uptime_seconds
            .is_some_and(ProbeNumber::is_negative)
    {
        return Err(ProbeError::invalid("process counters must not be negative"));
    }
    Ok(())
}

fn rfc3339_now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

/// Render one pulled collection as Prometheus/OpenMetrics text.
///
/// The projection is deterministic for a given collection and bounded at the
/// same series ceiling as Metera's journal exposition. Failed probes publish
/// health (`metera_probe_up`) but no invented token, balance or resource zero.
pub fn exposition(collection: &ProbeCollection) -> String {
    let mut out = String::new();
    let mut truncated = false;

    truncated |= write_family(
        &mut out,
        "metera_probe_up",
        "Whether the most recent read-only probe pull succeeded.",
        "gauge",
        &collection.outcomes,
        |outcome| {
            Some((
                identity_labels(outcome),
                if outcome.ok {
                    "1".to_owned()
                } else {
                    "0".to_owned()
                },
            ))
        },
    );
    truncated |= write_family(
        &mut out,
        "metera_probe_duration_seconds",
        "Duration of the most recent read-only probe pull in seconds.",
        "gauge",
        &collection.outcomes,
        |outcome| {
            Some((
                identity_labels(outcome),
                format!(
                    "{}.{:06}",
                    outcome.duration_micros / 1_000_000,
                    outcome.duration_micros % 1_000_000
                ),
            ))
        },
    );

    let token_rows = collection
        .successful()
        .filter_map(|outcome| outcome.reading.as_ref().map(|reading| (outcome, reading)))
        .flat_map(|(outcome, reading)| reading.tokens.iter().map(move |token| (outcome, token)))
        .collect::<Vec<_>>();
    truncated |= write_family(
        &mut out,
        "metera_upstream_tokens_total",
        "Cumulative token counters read through unidirectional upstream probes.",
        "counter",
        &token_rows,
        |(outcome, token)| {
            let mut labels = identity_labels(outcome);
            push_label(&mut labels, "kind", &token.kind);
            if let Some(model) = &token.model {
                push_label(&mut labels, "model", model);
            }
            if let Some(scope) = &token.scope {
                push_label(&mut labels, "scope", scope);
            }
            if let Some(source) = &token.source {
                push_label(&mut labels, "source", source);
            }
            Some((labels, token.value.to_canonical_string()))
        },
    );

    let balance_rows = collection
        .successful()
        .filter_map(|outcome| outcome.reading.as_ref().map(|reading| (outcome, reading)))
        .flat_map(|(outcome, reading)| {
            reading
                .balances
                .iter()
                .map(move |balance| (outcome, balance))
        })
        .collect::<Vec<_>>();
    truncated |= write_family(
        &mut out,
        "metera_upstream_balance_remaining",
        "Latest remaining credit or quota readings read through unidirectional upstream probes.",
        "gauge",
        &balance_rows,
        |(outcome, balance)| {
            let mut labels = identity_labels(outcome);
            push_label(&mut labels, "metric", &balance.metric);
            if let Some(scope) = &balance.scope {
                push_label(&mut labels, "scope", scope);
            }
            push_label(&mut labels, "unit", &balance.unit);
            Some((labels, balance.value.to_canonical_string()))
        },
    );

    let process_rows = collection
        .successful()
        .filter_map(|outcome| outcome.reading.as_ref().map(|reading| (outcome, reading)))
        .collect::<Vec<_>>();
    truncated |= write_process_family(
        &mut out,
        &process_rows,
        "metera_upstream_process_cpu_seconds_total",
        "Total user and system CPU time read through upstream process probes.",
        "counter",
        |resources| {
            resources
                .cpu_seconds_total
                .map(|value| value.to_canonical_string())
        },
    );
    truncated |= write_process_family(
        &mut out,
        &process_rows,
        "metera_upstream_process_resident_memory_bytes",
        "Resident memory in bytes read through upstream process probes.",
        "gauge",
        |resources| {
            resources
                .resident_memory_bytes
                .map(|value| value.to_string())
        },
    );
    truncated |= write_process_family(
        &mut out,
        &process_rows,
        "metera_upstream_process_virtual_memory_bytes",
        "Virtual memory in bytes read through upstream process probes.",
        "gauge",
        |resources| {
            resources
                .virtual_memory_bytes
                .map(|value| value.to_string())
        },
    );
    truncated |= write_process_family(
        &mut out,
        &process_rows,
        "metera_upstream_process_threads",
        "Thread count read through upstream process probes.",
        "gauge",
        |resources| resources.threads.map(|value| value.to_string()),
    );
    truncated |= write_process_family(
        &mut out,
        &process_rows,
        "metera_upstream_process_open_fds",
        "Open file-descriptor count read through upstream process probes.",
        "gauge",
        |resources| resources.open_fds.map(|value| value.to_string()),
    );
    truncated |= write_process_family(
        &mut out,
        &process_rows,
        "metera_upstream_process_disk_read_bytes_total",
        "Cumulative disk bytes read by upstream probed processes.",
        "counter",
        |resources| {
            resources
                .disk_read_bytes_total
                .map(|value| value.to_string())
        },
    );
    truncated |= write_process_family(
        &mut out,
        &process_rows,
        "metera_upstream_process_disk_write_bytes_total",
        "Cumulative disk bytes written by upstream probed processes.",
        "counter",
        |resources| {
            resources
                .disk_write_bytes_total
                .map(|value| value.to_string())
        },
    );
    truncated |= write_process_family(
        &mut out,
        &process_rows,
        "metera_upstream_process_uptime_seconds",
        "Process uptime read through upstream process probes.",
        "gauge",
        |resources| {
            resources
                .uptime_seconds
                .map(|value| value.to_canonical_string())
        },
    );

    if truncated {
        export::header(
            &mut out,
            "metera_probe_export_truncated",
            "Whether a probe exposition family reached its bounded series limit.",
            "gauge",
        );
        export::series(&mut out, "metera_probe_export_truncated", &[], "1");
    }
    out.push_str("# EOF\n");
    out
}

fn identity_labels(outcome: &ProbeOutcome) -> Vec<(String, String)> {
    vec![
        ("component".to_owned(), outcome.component.clone()),
        ("instance".to_owned(), outcome.instance.clone()),
    ]
}

fn push_label(labels: &mut Vec<(String, String)>, key: &str, value: &str) {
    labels.push((key.to_owned(), value.to_owned()));
}

fn write_family<T>(
    out: &mut String,
    name: &str,
    help: &str,
    kind: &str,
    rows: &[T],
    project: impl Fn(&T) -> Option<(Vec<(String, String)>, String)>,
) -> bool {
    let mut family = String::new();
    let mut written = 0usize;
    let mut truncated = false;
    for row in rows {
        if written >= export::MAX_EXPORTED_SERIES {
            truncated = true;
            break;
        }
        let Some((labels, value)) = project(row) else {
            continue;
        };
        let refs = labels
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect::<Vec<_>>();
        export::series(&mut family, name, &refs, &value);
        written += 1;
    }
    if written > 0 {
        export::header(out, name, help, kind);
        out.push_str(&family);
    }
    truncated
}

fn write_process_family(
    out: &mut String,
    rows: &[(&ProbeOutcome, &ProbeReading)],
    name: &str,
    help: &str,
    kind: &str,
    value: impl Fn(&ProcessResources) -> Option<String>,
) -> bool {
    write_family(out, name, help, kind, rows, |(outcome, reading)| {
        value(&reading.process).map(|number| (identity_labels(outcome), number))
    })
}

/// Remove the OpenMetrics terminator so two generated sections can form one
/// scrape document. Inputs produced by this crate always end in `# EOF`.
fn without_terminator(text: &str) -> &str {
    text.strip_suffix("# EOF\n").unwrap_or(text)
}

/// Merge two generated OpenMetrics sections under one final terminator.
pub fn merge_expositions(first: &str, second: &str) -> String {
    let mut merged = without_terminator(first).to_owned();
    merged.push_str(without_terminator(second));
    merged.push_str("# EOF\n");
    merged
}

/// Render Metera's journal/gateway exposition plus one pull of the upstream
/// probes. Both inputs are read-only projections: no settlement, cursor,
/// retraction or upstream mutation method is invoked.
pub fn render_with_probes(
    host: &UsageSourceHost,
    gateway: Option<&UsageDocument>,
    probes: &ProbeCollector,
) -> LedgerResult<String> {
    let metera = export::render(host, gateway)?;
    let upstream = exposition(&probes.collect());
    Ok(merge_expositions(&metera, &upstream))
}

/// Pure variant of [`render_with_probes`] for hosts that already materialized
/// their fact page and probe collection.
pub fn exposition_with_probes(
    facts: &[MeteringFact],
    gateway: Option<&UsageDocument>,
    collection: &ProbeCollection,
) -> String {
    merge_expositions(&export::exposition(facts, gateway), &exposition(collection))
}

/// A fact source narrowed to paging reads. Unlike [`crate::journal::MeteringFactPort`], this
/// port has no record, batch-settle or retract method: code generic over it
/// cannot express a reverse write while projecting a snapshot.
pub trait ReadOnlyFactSource {
    fn read_fact_page(&self, cursor: Option<&str>, limit: usize) -> LedgerResult<FactPage>;
}

impl ReadOnlyFactSource for UsageSourceHost {
    fn read_fact_page(&self, cursor: Option<&str>, limit: usize) -> LedgerResult<FactPage> {
        self.read(cursor, limit)
    }
}

/// Page one fact source through its read-only port. The helper owns no cursor
/// settlement and accepts no owner or retraction parameter, so observation has
/// no reverse write to invoke.
pub fn read_facts_read_only(
    source: &impl ReadOnlyFactSource,
    mut visit: impl FnMut(&MeteringFact),
) -> LedgerResult<()> {
    let mut cursor = None;
    loop {
        let page = source.read_fact_page(cursor.as_deref(), MAX_FACT_PAGE)?;
        for fact in &page.facts {
            visit(fact);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{MeteringFact, SettlementEligibility};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use token_usage_detector::usage::Quality;

    fn number(text: &str) -> ProbeNumber {
        ProbeNumber::parse(text).expect("exact test number")
    }

    fn token_reading() -> ProbeReading {
        let mut total = TokenCounter::new("total", number("168"));
        total.model = Some("model-a".to_owned());
        total.scope = Some("scope-a".to_owned());
        ProbeReading {
            observed_at: Some("2026-12-25T12:00:00Z".to_owned()),
            tokens: vec![TokenCounter::new("input", number("120")), total],
            balances: vec![BalanceGauge {
                metric: "balance.example/credit.remaining".to_owned(),
                value: number("4.25"),
                unit: "USD".to_owned(),
                scope: Some("account:example".to_owned()),
            }],
            process: ProcessResources {
                cpu_seconds_total: Some(number("12.5")),
                resident_memory_bytes: Some(4096),
                threads: Some(3),
                disk_read_bytes_total: Some(512),
                disk_write_bytes_total: Some(1024),
                ..ProcessResources::default()
            },
        }
    }

    fn collector_with_static() -> ProbeCollector {
        ProbeCollector::new([ProbeTarget::new(
            "a4aa",
            "agent-1",
            StaticProbe::new(token_reading()),
        )
        .expect("target")])
        .expect("collector")
    }

    #[test]
    fn probe_exposition_carries_token_balance_and_process_counters() {
        let text = exposition(&collector_with_static().collect());
        for expected in [
            "metera_probe_up{component=\"a4aa\",instance=\"agent-1\"} 1",
            "metera_upstream_tokens_total{component=\"a4aa\",instance=\"agent-1\",kind=\"input\"} 120",
            "metera_upstream_tokens_total{component=\"a4aa\",instance=\"agent-1\",kind=\"total\",model=\"model-a\",scope=\"scope-a\"} 168",
            "metera_upstream_balance_remaining{component=\"a4aa\",instance=\"agent-1\",metric=\"balance.example/credit.remaining\",scope=\"account:example\",unit=\"USD\"} 4.25",
            "metera_upstream_process_cpu_seconds_total{component=\"a4aa\",instance=\"agent-1\"} 12.5",
            "metera_upstream_process_resident_memory_bytes{component=\"a4aa\",instance=\"agent-1\"} 4096",
            "metera_upstream_process_threads{component=\"a4aa\",instance=\"agent-1\"} 3",
            "metera_upstream_process_disk_read_bytes_total{component=\"a4aa\",instance=\"agent-1\"} 512",
            "metera_upstream_process_disk_write_bytes_total{component=\"a4aa\",instance=\"agent-1\"} 1024",
        ] {
            assert!(text.contains(expected), "missing {expected} in:\n{text}");
        }
        assert!(text.ends_with("# EOF\n"));
    }

    #[test]
    fn failed_probe_reports_down_without_inventing_measurements() {
        let collector = ProbeCollector::new([
            ProbeTarget::new("nomosica", "runtime-1", || {
                Err(ProbeError::new("upstream_unavailable", "private detail"))
            })
            .expect("target"),
            ProbeTarget::new("fairliny", "gateway-1", StaticProbe::new(token_reading()))
                .expect("target"),
        ])
        .expect("collector");
        let collection = collector.collect();
        let text = exposition(&collection);
        assert!(text.contains("metera_probe_up{component=\"nomosica\",instance=\"runtime-1\"} 0"));
        assert!(text.contains("metera_probe_up{component=\"fairliny\",instance=\"gateway-1\"} 1"));
        assert!(
            !text.contains("private detail"),
            "error detail is not a label: {text}"
        );
        assert_eq!(
            text.matches("metera_upstream_tokens_total{component=\"nomosica\"")
                .count(),
            0,
            "a failed probe emits no invented zero: {text}"
        );
    }

    #[test]
    fn collector_reads_but_cannot_call_back_into_upstream_state() {
        // The upstream-owned fixture is represented by immutable bytes. The
        // probe reads them into a counter; after collection the bytes and the
        // upstream logical write count are unchanged because the port exposes
        // no mutation method for Metera to call.
        let upstream_bytes = b"tokens=7".to_vec();
        let upstream_writes = AtomicUsize::new(0);
        let bytes = upstream_bytes.clone();
        let collector =
            ProbeCollector::new([ProbeTarget::new("telostate", "state-1", move || {
                let value = bytes
                    .strip_prefix(b"tokens=")
                    .and_then(|digits| std::str::from_utf8(digits).ok())
                    .unwrap_or("0");
                Ok(ProbeReading {
                    tokens: vec![TokenCounter::new(
                        "total",
                        ProbeNumber::parse(value).expect("fixture number"),
                    )],
                    ..ProbeReading::default()
                })
            })
            .expect("target")])
            .expect("collector");
        let collection = collector.collect();
        assert_eq!(upstream_bytes, b"tokens=7");
        assert_eq!(upstream_writes.load(Ordering::SeqCst), 0);
        assert_eq!(
            collection.outcomes[0]
                .reading
                .as_ref()
                .expect("reading")
                .tokens[0]
                .value,
            number("7")
        );
    }

    #[test]
    fn invalid_readings_and_duplicate_identities_fail_closed() {
        let mut bad = token_reading();
        bad.tokens[0].kind = "\n".to_owned();
        let collector =
            ProbeCollector::new([
                ProbeTarget::new("a4aa", "one", StaticProbe::new(bad)).expect("target")
            ])
            .expect("collector");
        let collection = collector.collect();
        assert!(!collection.outcomes[0].ok);
        assert_eq!(
            collection.outcomes[0].error.as_ref().expect("error").code,
            "probe_reading_invalid"
        );

        let duplicate = ProbeReading {
            tokens: vec![
                TokenCounter::new("input", number("1")),
                TokenCounter::new("input", number("2")),
            ],
            ..ProbeReading::default()
        };
        let collector =
            ProbeCollector::new([
                ProbeTarget::new("a4aa", "one", StaticProbe::new(duplicate)).expect("target")
            ])
            .expect("collector");
        let outcome = &collector.collect().outcomes[0];
        assert!(!outcome.ok);
        assert!(
            outcome
                .error
                .as_ref()
                .expect("error")
                .message
                .contains("duplicate token")
        );

        assert!(
            ProbeCollector::new([
                ProbeTarget::new("a4aa", "one", StaticProbe::default()).expect("target"),
                ProbeTarget::new("a4aa", "one", StaticProbe::default()).expect("target"),
            ])
            .is_err()
        );
        assert!(ProbeTarget::new("", "one", StaticProbe::default()).is_err());
    }

    impl Default for StaticProbe {
        fn default() -> Self {
            Self::new(ProbeReading::default())
        }
    }

    #[test]
    fn merged_exposition_has_one_terminator_and_preserves_metera_families() {
        let fact = MeteringFact {
            fact_id: "scope#reading:2026-12-25:model-a#metera.tokens.input".to_owned(),
            scope_ref: "scope".to_owned(),
            metric: "metera.tokens.input".to_owned(),
            value: Some("9".to_owned()),
            unit: "tokens".to_owned(),
            quality: Quality::Reported,
            eligibility: SettlementEligibility::SettlementEligible,
            source_ref: "native:a4aa".to_owned(),
            observed_at: "2026-12-25T00:00:00Z".to_owned(),
        };
        let text = exposition_with_probes(&[fact], None, &collector_with_static().collect());
        assert_eq!(text.matches("# EOF\n").count(), 1);
        assert!(text.contains(
            "metera_usage_tokens{kind=\"input\",model=\"model-a\",source=\"native:a4aa\"} 9"
        ));
        assert!(text.contains("metera_upstream_process_cpu_seconds_total"));
    }

    #[test]
    fn current_process_probe_exports_live_resource_counters() {
        let collector =
            ProbeCollector::new([
                ProbeTarget::new("metera", "current", ProcessProbe::current()).expect("target"),
            ])
            .expect("collector");
        let text = exposition(&collector.collect());
        assert!(
            text.contains("metera_upstream_process_resident_memory_bytes{component=\"metera\",instance=\"current\"}"),
            "live RSS is exported: {text}"
        );
        #[cfg(unix)]
        assert!(
            text.contains("metera_upstream_process_cpu_seconds_total{component=\"metera\",instance=\"current\"}"),
            "live CPU time is exported on unix: {text}"
        );
    }

    #[test]
    fn render_with_probes_reads_the_journal_without_retiring_rows() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "metera-probe-readonly-{nonce}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("root");
        let mut host =
            UsageSourceHost::open(&json!({"stateRoot": root.to_string_lossy()})).expect("host");
        host.record_all(
            "native:a4aa",
            vec![MeteringFact {
                fact_id: "scope#reading:2026-12-25:model-a#metera.tokens.input".to_owned(),
                scope_ref: "scope".to_owned(),
                metric: "metera.tokens.input".to_owned(),
                value: Some("9".to_owned()),
                unit: "tokens".to_owned(),
                quality: Quality::Reported,
                eligibility: SettlementEligibility::SettlementEligible,
                source_ref: "native:a4aa".to_owned(),
                observed_at: "2026-12-25T00:00:00Z".to_owned(),
            }],
        )
        .expect("fact");

        // Age the row behind the exporter's back. The scrape must filter it out
        // of the served projection but must not turn observation into cleanup.
        let connection = rusqlite::Connection::open(host.ledger_path()).expect("sqlite");
        connection
            .execute("UPDATE usage_source_facts SET updated_at_ms=1", [])
            .expect("age fixture");
        let count = |table: &str| -> i64 {
            connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count")
        };
        let before = [
            count("usage_source_facts"),
            count("usage_source_events"),
            count("usage_source_cursors"),
        ];
        let text = render_with_probes(&host, None, &collector_with_static()).expect("render");
        assert!(
            !text.contains("metera_usage_tokens{kind=\"input\",model=\"model-a\""),
            "expired rows are filtered from the served projection: {text}"
        );
        assert!(
            text.contains("metera_upstream_tokens_total{component=\"a4aa\""),
            "the upstream read-only probe still renders: {text}"
        );
        let after = [
            count("usage_source_facts"),
            count("usage_source_events"),
            count("usage_source_cursors"),
        ];
        assert_eq!(after, before, "the scrape did not mutate journal tables");
        let updated_at: i64 = connection
            .query_row("SELECT updated_at_ms FROM usage_source_facts", [], |row| {
                row.get(0)
            })
            .expect("fixture timestamp");
        assert_eq!(updated_at, 1, "the scrape did not rewrite the aged row");
        drop(connection);
        drop(host);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn current_process_probe_reads_real_resource_counters() {
        let reading = ProcessProbe::current().read().expect("process read");
        assert!(
            reading
                .process
                .resident_memory_bytes
                .is_some_and(|bytes| bytes > 0),
            "the current process has resident memory: {reading:?}"
        );
        #[cfg(unix)]
        assert!(
            reading.process.cpu_seconds_total.is_some(),
            "unix exposes CPU time: {reading:?}"
        );
    }

    #[test]
    fn serialized_collection_is_versioned_component_bound_and_validated() {
        let collection = collector_with_static().collect();
        let wire = serde_json::to_value(&collection).expect("serialize");
        assert_eq!(wire["schemaVersion"], json!(PROBE_SCHEMA_VERSION));
        assert_eq!(wire["outcomes"][0]["component"], json!("a4aa"));
        assert_eq!(
            wire["outcomes"][0]["reading"]["tokens"][0]["value"],
            json!("120")
        );
        let decoded: ProbeCollection = serde_json::from_value(wire).expect("decode");
        decoded.validate().expect("valid wire collection");
        assert_eq!(decoded, collection);

        let mut wrong_version = serde_json::to_value(&collection).expect("serialize");
        wrong_version["schemaVersion"] = json!(999);
        let decoded: ProbeCollection =
            serde_json::from_value(wrong_version).expect("structural decode");
        assert_eq!(
            decoded.validate().expect_err("version refused").code,
            "probe_schema_unsupported"
        );
    }
}
