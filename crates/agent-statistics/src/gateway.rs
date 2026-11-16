//! Private, bounded request counters for traffic actually handled by the
//! local LLM Gateway. This is intentionally separate from agent token usage.

use anyhow::{Result, bail};
use collection_store::fs::{atomic_write_private_text_bounded, read_private_text_bounded};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use time::OffsetDateTime;

const SCHEMA: &str = "metera.llm-gateway-usage.v1";
const MAX_USAGE_BYTES: usize = 512 * 1024;
const MAX_DAYS: usize = 90;
pub(crate) const MAX_MODELS_PER_DAY: usize = 64;
const MAX_MODEL_BYTES: usize = 128;

/// The default cadence: one write attempt per thirty seconds of counted
/// requests. The write is still atomic (temp file, fsync, rename); only its
/// cadence changes from every request to at most once per interval.
///
/// A crash can lose at most this window of request counters. The counters are
/// operational traffic figures, not the metering ledger, so the bound is the
/// same durability trade a bounded batch always makes.
pub const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(30);

/// The shortest cadence a host may configure. Below one second the atomic
/// replace costs more than the batching saves and a failed write would retry
/// almost continuously.
pub const MIN_FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// The longest cadence a host may configure. One hour bounds the counter loss
/// a process crash can cause while still allowing a low-traffic deployment to
/// write far less often than the default.
pub const MAX_FLUSH_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The recorder's named configuration.
///
/// The flush cadence is the only knob: it trades write frequency against the
/// window of request counters a crash can lose. `Default` is
/// [`DEFAULT_FLUSH_INTERVAL`] (30 seconds); [`Self::new`] validates the value
/// between [`MIN_FLUSH_INTERVAL`] and [`MAX_FLUSH_INTERVAL`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GatewayUsageConfig {
    flush_interval: Duration,
}

impl Default for GatewayUsageConfig {
    fn default() -> Self {
        Self {
            flush_interval: DEFAULT_FLUSH_INTERVAL,
        }
    }
}

impl GatewayUsageConfig {
    /// A configuration with an explicit flush cadence.
    pub fn new(flush_interval: Duration) -> Result<Self> {
        if flush_interval < MIN_FLUSH_INTERVAL {
            bail!(
                "the gateway usage flush interval must be at least {} seconds",
                MIN_FLUSH_INTERVAL.as_secs()
            );
        }
        if flush_interval > MAX_FLUSH_INTERVAL {
            bail!(
                "the gateway usage flush interval must not exceed {} seconds",
                MAX_FLUSH_INTERVAL.as_secs()
            );
        }
        Ok(Self { flush_interval })
    }

    /// The configured cadence.
    pub fn flush_interval(&self) -> Duration {
        self.flush_interval
    }
}

/// One retained day of request counters. Constructed only by the recorder;
/// read by the snapshot and the metrics exposition.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageDay {
    pub(crate) agents: BTreeMap<String, u64>,
    pub(crate) models: BTreeMap<String, u64>,
}

/// The retained request-counter document: per day, the requests the gateway
/// handled per calling agent and per model.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageDocument {
    pub(crate) schema_version: String,
    pub(crate) days: BTreeMap<String, UsageDay>,
    /// Monotonic counter revision. It is process state, not part of the
    /// retained wire document: a reader comparing two documents uses this
    /// integer instead of serializing the whole document to fingerprint it.
    #[serde(skip)]
    pub(crate) revision: u64,
}

impl Default for UsageDocument {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA.to_owned(),
            days: BTreeMap::new(),
            revision: 0,
        }
    }
}

impl UsageDocument {
    /// The revision this document was read at. `0` means the document was
    /// deserialized rather than taken from a live recorder, so a caller must
    /// not use it as a cache key.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Attach a revision, for tests and hosts that keep their own counter
    /// revision. Production documents take the recorder's revision.
    #[cfg(test)]
    pub(crate) fn with_revision(mut self, revision: u64) -> Self {
        self.revision = revision;
        self
    }
}

/// The mutable state behind the recorder's lock: the document, whether it
/// differs from the file, when the last write attempt happened (successful
/// or not), and a monotonic revision the metrics exposition can compare as
/// an integer.
struct RecorderState {
    document: UsageDocument,
    dirty: bool,
    last_attempt: Instant,
    revision: u64,
}

pub struct GatewayUsageRecorder {
    path: PathBuf,
    /// The shortest gap between two write attempts. A failed attempt waits a
    /// full interval before the next one, so a persistent write failure never
    /// turns every counted request into a serialization/fsync/rename retry.
    flush_interval: Duration,
    state: Mutex<RecorderState>,
}

impl GatewayUsageRecorder {
    /// A recorder with the default [`GatewayUsageConfig`].
    pub fn open(path: PathBuf) -> Result<Self> {
        Self::open_with_config(path, GatewayUsageConfig::default())
    }

    /// A recorder whose flush cadence comes from the host's configuration.
    pub fn open_with_config(path: PathBuf, config: GatewayUsageConfig) -> Result<Self> {
        Self::with_interval(path, config.flush_interval())
    }

    fn with_interval(path: PathBuf, flush_interval: Duration) -> Result<Self> {
        let document = read_private_text_bounded(&path, MAX_USAGE_BYTES)?
            .and_then(|text| serde_json::from_str::<UsageDocument>(&text).ok())
            .filter(|document| document.schema_version == SCHEMA)
            .unwrap_or_default();
        Ok(Self {
            path,
            flush_interval,
            state: Mutex::new(RecorderState {
                document,
                dirty: false,
                last_attempt: Instant::now(),
                // The document read (or empty) is revision 1, so a scrape
                // that cached it cannot reuse that key after the first
                // counted request increments to 2.
                revision: 1,
            }),
        })
    }

    /// A recorder whose first counted request is already due for a write.
    /// Tests need the failed-write branch without waiting a real interval.
    #[cfg(test)]
    fn open_due(path: PathBuf, flush_interval: Duration) -> Result<Self> {
        let recorder = Self::with_interval(path, flush_interval)?;
        {
            let mut state = recorder
                .state
                .lock()
                .expect("a fresh recorder lock is uncontended");
            state.last_attempt = Instant::now()
                .checked_sub(flush_interval)
                .expect("the test host has been up for the test interval");
        }
        Ok(recorder)
    }

    /// Count one request, reading the model out of the raw request body.
    ///
    /// Kept for callers that hold the body; the gateway itself should pass
    /// the model it already parsed to [`Self::record_model`] so the body is
    /// never parsed a second time on the hot path.
    pub fn record(&self, path: &str, user_agent: Option<&str>, body: &[u8]) {
        let Some(agent) = gateway_agent(path, user_agent) else {
            return;
        };
        let Some(model) = gateway_model(body) else {
            return;
        };
        self.count(agent, &model);
    }

    /// Count one request whose model the gateway already parsed.
    ///
    /// The model is validated against the same bound as a body-derived one:
    /// a caller cannot widen the retained document by passing arbitrary text.
    pub fn record_model(&self, path: &str, user_agent: Option<&str>, model: &str) {
        let Some(agent) = gateway_agent(path, user_agent) else {
            return;
        };
        let Some(model) = bounded_model(model) else {
            return;
        };
        self.count(agent, &model);
    }

    fn count(&self, agent: &'static str, model: &str) {
        let day = OffsetDateTime::now_utc().date().to_string();
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let usage = state.document.days.entry(day).or_default();
        increment(&mut usage.agents, agent);
        if usage.models.contains_key(model) || usage.models.len() < MAX_MODELS_PER_DAY {
            increment(&mut usage.models, model);
        } else {
            increment(&mut usage.models, "Other");
        }
        while state.document.days.len() > MAX_DAYS {
            let Some(oldest) = state.document.days.keys().next().cloned() else {
                break;
            };
            state.document.days.remove(&oldest);
        }
        state.dirty = true;
        state.revision = state.revision.wrapping_add(1);
        if state.last_attempt.elapsed() >= self.flush_interval {
            let _ = write_if_dirty(&self.path, &mut state, Instant::now());
        }
    }

    /// Write the in-memory document now if it changed. Idempotent: a clean
    /// recorder does no I/O. Also called from `Drop` so a process that exits
    /// between intervals does not lose the counters it accepted.
    pub fn flush(&self) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("gateway usage recorder state is unavailable"))?;
        write_if_dirty(&self.path, &mut state, Instant::now())
    }

    /// The monotonic revision of the in-memory document. It changes exactly
    /// when a counter changes, so a scrape can compare this integer instead
    /// of serializing the whole document to fingerprint it.
    pub fn revision(&self) -> u64 {
        self.state
            .lock()
            .map(|state| state.revision)
            .unwrap_or_default()
    }

    /// A consistent copy of the retained document, for read-only projections
    /// such as the metrics exposition. The copy carries the counter revision
    /// it was taken at.
    pub fn document(&self) -> UsageDocument {
        self.state
            .lock()
            .map(|state| {
                let mut document = state.document.clone();
                document.revision = state.revision;
                document
            })
            .unwrap_or_default()
    }

    pub fn snapshot(&self) -> Value {
        let Ok(state) = self.state.lock() else {
            return json!({"ok": false, "schemaVersion": SCHEMA, "days": []});
        };
        json!({
            "ok": true,
            "schemaVersion": SCHEMA,
            "days": state.document.days.iter().map(|(date, usage)| json!({
                "date": date,
                "agents": usage.agents,
                "models": usage.models,
            })).collect::<Vec<_>>(),
        })
    }
}

impl Drop for GatewayUsageRecorder {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// Serialize and atomically replace the document when it is dirty.
///
/// The attempt is charged to the cadence before the I/O starts: whether
/// serialization, temporary-file creation, fsync or rename fails, the next
/// automatic attempt waits for the interval instead of replaying the failed
/// write on every counted request. A failed write keeps the dirty flag, so
/// that later attempt (or `Drop`) still persists the counters instead of
/// silently dropping them.
fn write_if_dirty(path: &Path, state: &mut RecorderState, attempted_at: Instant) -> Result<()> {
    if !state.dirty {
        return Ok(());
    }
    state.last_attempt = attempted_at;
    let encoded = serde_json::to_string(&state.document)?;
    atomic_write_private_text_bounded(path, &encoded, MAX_USAGE_BYTES)?;
    state.dirty = false;
    Ok(())
}

pub fn read_usage(path: &Path) -> Result<Value> {
    Ok(GatewayUsageRecorder::open(path.to_path_buf())?.snapshot())
}

fn increment(values: &mut BTreeMap<String, u64>, key: &str) {
    let count = values.entry(key.to_owned()).or_default();
    *count = count.saturating_add(1);
}

fn gateway_agent(path: &str, user_agent: Option<&str>) -> Option<&'static str> {
    let agent = user_agent.unwrap_or_default().to_ascii_lowercase();
    if path == "/v1/messages" || agent.contains("claude") {
        return Some("claude-code");
    }
    if matches!(path, "/v1/responses" | "/v1/chat/completions") {
        return Some("codex");
    }
    None
}

fn gateway_model(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let raw = value.get("model")?.as_str()?.trim();
    bounded_model(raw)
}

/// The one model bound both the body path and the pre-parsed path apply.
fn bounded_model(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.len() > MAX_MODEL_BYTES
        || !raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/'))
    {
        return None;
    }
    Some(raw.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorder(label: &str) -> (PathBuf, GatewayUsageRecorder) {
        let root = std::env::temp_dir().join(format!(
            "metera-gateway-usage-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        collection_store::fs::ensure_private_dir(&root).unwrap();
        let path = root.join("usage.json");
        let recorder = GatewayUsageRecorder::open(path.clone()).unwrap();
        (root, recorder)
    }

    #[test]
    fn gateway_request_attribution_is_path_and_model_bounded() {
        assert_eq!(gateway_agent("/v1/messages", None), Some("claude-code"));
        assert_eq!(gateway_agent("/v1/responses", None), Some("codex"));
        assert_eq!(gateway_agent("/v1/chat/completions", None), Some("codex"));
        assert_eq!(gateway_agent("/health", None), None);
        assert_eq!(
            gateway_model(br#"{"model":"deepseek-chat"}"#).as_deref(),
            Some("deepseek-chat")
        );
        assert!(gateway_model(br#"{"model":"bad model"}"#).is_none());
    }

    #[test]
    fn recorder_persists_separate_agent_and_model_request_counts() {
        let (root, recorder) = recorder("counts");
        let path = root.join("usage.json");
        recorder.record(
            "/v1/responses",
            Some("codex-cli"),
            br#"{"model":"kimi-k2"}"#,
        );
        recorder.record(
            "/v1/messages",
            Some("claude-code"),
            br#"{"model":"deepseek-chat"}"#,
        );
        recorder.flush().unwrap();
        let reloaded = read_usage(&path).unwrap();
        let day = &reloaded["days"][0];
        assert_eq!(day["agents"]["codex"], json!(1));
        assert_eq!(day["agents"]["claude-code"], json!(1));
        assert_eq!(day["models"]["kimi-k2"], json!(1));
        assert_eq!(day["models"]["deepseek-chat"], json!(1));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn requests_batch_in_memory_until_flush_and_drop() {
        let (root, recorder) = recorder("batching");
        let path = root.join("usage.json");
        let before = recorder.document();
        assert_eq!(before.revision(), 1, "the opened document has a revision");
        recorder.record_model("/v1/responses", None, "kimi-k2");
        recorder.record_model("/v1/responses", None, "kimi-k2");
        assert!(
            !path.exists(),
            "a fresh recorder does not write on every counted request"
        );
        assert_eq!(recorder.revision(), 3);
        assert_eq!(
            recorder.document().revision(),
            3,
            "the document copy names the revision a scrape can cache"
        );
        recorder.flush().unwrap();
        assert!(path.exists(), "flush writes the batched counters");
        let reloaded = read_usage(&path).unwrap();
        assert_eq!(reloaded["days"][0]["models"]["kimi-k2"], json!(2));

        // A second batch is persisted by Drop, the crash-adjacent fallback.
        recorder.record_model("/v1/messages", None, "deepseek-chat");
        drop(recorder);
        let reloaded = read_usage(&path).unwrap();
        let day = &reloaded["days"][0];
        assert_eq!(day["models"]["kimi-k2"], json!(2));
        assert_eq!(day["models"]["deepseek-chat"], json!(1));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_failed_write_waits_for_the_next_interval_not_the_next_request() {
        let root = std::env::temp_dir().join(format!(
            "metera-gateway-usage-failed-write-{}",
            uuid::Uuid::new_v4()
        ));
        collection_store::fs::ensure_private_dir(&root).unwrap();
        let path = root.join("usage.json");
        let recorder =
            GatewayUsageRecorder::open_due(path.clone(), Duration::from_secs(10)).unwrap();
        // A directory at the leaf makes the atomic replace fail
        // deterministically at its regular-file check.
        std::fs::create_dir(&path).unwrap();

        // The first counted request is due, attempts the write and fails.
        recorder.record_model("/v1/responses", None, "kimi-k2");
        assert!(path.is_dir(), "the failed attempt left the leaf untouched");

        // Remove the obstacle. If a failure re-armed the cadence, the next
        // request would replay serialization/fsync/rename immediately.
        std::fs::remove_dir(&path).unwrap();
        for _ in 0..3 {
            recorder.record_model("/v1/responses", None, "kimi-k2");
        }
        assert!(
            !path.exists(),
            "a failed write must wait for the interval, not retry per request"
        );

        recorder.flush().unwrap();
        assert!(path.is_file(), "the explicit flush persists the batch");
        let reloaded = read_usage(&path).unwrap();
        assert_eq!(reloaded["days"][0]["models"]["kimi-k2"], json!(4));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn pre_parsed_models_are_bounded_like_body_models() {
        let (root, recorder) = recorder("bounds");
        recorder.record_model("/v1/responses", None, "bad model");
        assert_eq!(recorder.revision(), 1, "an invalid model is not counted");
        recorder.record_model("/v1/responses", None, "ok-model");
        assert_eq!(recorder.revision(), 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn flush_cadence_configuration_has_a_default_and_validated_bounds() {
        assert_eq!(
            GatewayUsageConfig::default().flush_interval(),
            DEFAULT_FLUSH_INTERVAL,
            "the default cadence is the documented 30 seconds"
        );
        assert_eq!(
            GatewayUsageConfig::new(MIN_FLUSH_INTERVAL)
                .expect("the lower bound is accepted")
                .flush_interval(),
            MIN_FLUSH_INTERVAL
        );
        assert_eq!(
            GatewayUsageConfig::new(MAX_FLUSH_INTERVAL)
                .expect("the upper bound is accepted")
                .flush_interval(),
            MAX_FLUSH_INTERVAL
        );
        assert!(
            GatewayUsageConfig::new(MIN_FLUSH_INTERVAL - Duration::from_millis(1)).is_err(),
            "a cadence below the lower bound is refused"
        );
        assert!(
            GatewayUsageConfig::new(MAX_FLUSH_INTERVAL + Duration::from_secs(1)).is_err(),
            "a cadence above the upper bound is refused"
        );

        let root = std::env::temp_dir().join(format!(
            "metera-gateway-usage-config-{}",
            uuid::Uuid::new_v4()
        ));
        collection_store::fs::ensure_private_dir(&root).unwrap();
        let config = GatewayUsageConfig::new(Duration::from_secs(5)).expect("within the bounds");
        let recorder =
            GatewayUsageRecorder::open_with_config(root.join("usage.json"), config).unwrap();
        assert_eq!(
            recorder.flush_interval,
            config.flush_interval(),
            "the configured cadence is the value the recorder uses"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
