use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt::{Display, Formatter};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const WORKFLOW_LEDGER_SCHEMA_VERSION: i64 = 2;
pub const WORKFLOW_LEDGER_FILE_NAME: &str = "graph-usage-ledger-v2.sqlite3";
pub const WORKFLOW_LEDGER_REPORT_SCHEMA: &str = "acativa.graph-usage-report.v2";
pub const WORKFLOW_LEDGER_RESULT_KIND: &str = "graph-run-usage";
pub const WORKFLOW_LEDGER_MAX_RUNS: usize = 256;

const OPEN_ATTEMPTS: u32 = 50;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

const STORE_PRAGMAS: &str = r#"
PRAGMA busy_timeout = 5000;
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
"#;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerError {
    pub code: String,
    pub stage: String,
    pub retryable: bool,
    pub recovery: String,
}

impl LedgerError {
    pub fn storage() -> Self {
        Self {
            code: "usage_ledger_store_unavailable".to_owned(),
            stage: "graph-usage-ledger".to_owned(),
            retryable: true,
            recovery: "retry_after_store_recovers".to_owned(),
        }
    }

    pub fn refused(stage: &'static str, code: &'static str) -> Self {
        Self {
            code: code.to_owned(),
            stage: stage.to_owned(),
            retryable: false,
            recovery: "correct_request_and_retry".to_owned(),
        }
    }

    fn invalid(code: &'static str) -> Self {
        Self::refused("graph-usage-ledger", code)
    }
}

impl Display for LedgerError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.code)
    }
}

impl std::error::Error for LedgerError {}

pub type LedgerResult<T> = Result<T, LedgerError>;

pub struct Ledger {
    pub connection: Connection,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Accuracy {
    Exact,
    Estimated,
    #[default]
    Unknown,
}

impl Accuracy {
    fn decode(value: &str) -> LedgerResult<Self> {
        match value {
            "exact" => Ok(Self::Exact),
            "estimated" => Ok(Self::Estimated),
            "unknown" => Ok(Self::Unknown),
            _ => Err(LedgerError::invalid("usage_ledger_storage_invalid")),
        }
    }

    fn encode(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Estimated => "estimated",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Counters {
    prompt: u64,
    cached: u64,
    completion: u64,
    total: u64,
    accuracy: Accuracy,
}

impl Counters {
    fn validate_stored(self) -> LedgerResult<Self> {
        let total = self
            .prompt
            .checked_add(self.completion)
            .ok_or_else(|| LedgerError::invalid("usage_ledger_counter_overflow"))?;
        if self.cached > self.prompt || self.total != total {
            return Err(LedgerError::invalid("usage_ledger_storage_invalid"));
        }
        Ok(self)
    }

    fn checked_sum(self, other: Self) -> LedgerResult<Self> {
        let prompt = add_counters(self.prompt, other.prompt)?;
        let cached = add_counters(self.cached, other.cached)?;
        let completion = add_counters(self.completion, other.completion)?;
        let total = add_counters(prompt, completion)?;
        Ok(Self {
            prompt,
            cached,
            completion,
            total,
            accuracy: Accuracy::Unknown,
        })
    }

    fn value(self) -> Value {
        json!({
            "promptTokens": self.prompt,
            "cachedInputTokens": self.cached,
            "completionTokens": self.completion,
            "totalTokens": self.total,
        })
    }

    fn totals_value(self, exact_count: u64, estimated_count: u64) -> Value {
        json!({
            "promptTokens": self.prompt,
            "cachedInputTokens": self.cached,
            "completionTokens": self.completion,
            "totalTokens": self.total,
            "exactCount": exact_count,
            "estimatedCount": estimated_count,
        })
    }
}

fn add_counters(left: u64, right: u64) -> LedgerResult<u64> {
    left.checked_add(right)
        .ok_or_else(|| LedgerError::invalid("usage_ledger_counter_overflow"))
}

#[derive(Debug)]
struct RunRow {
    id: String,
    revision: String,
    conversation: Option<String>,
    assistant_membership: Option<String>,
    status: String,
}

#[derive(Debug)]
struct CommandRow {
    id: String,
    state: String,
    membership: Option<String>,
    kind: String,
    status: String,
    attempt: u64,
    agent: Option<String>,
    model: Option<String>,
    counters: Counters,
}

impl CommandRow {
    fn value(&self) -> Value {
        json!({
            "commandId": self.id,
            "stateId": self.state,
            "membershipId": self.membership,
            "kind": self.kind,
            "status": self.status,
            "attempt": self.attempt,
            "agentId": self.agent,
            "model": self.model,
            "accuracy": self.counters.accuracy.encode(),
            "usage": self.counters.value(),
        })
    }
}

#[derive(Debug)]
struct PoolRow {
    id: String,
    limit: Option<u64>,
    observed_used: Option<u64>,
    observed_remaining: Option<u64>,
    actual: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct OpenReservationTotals {
    reserved: u64,
    count: u64,
    unknown: u64,
}

#[derive(Debug)]
struct ReservationRow {
    invocation: String,
    budget: String,
    run: Option<String>,
    command: Option<String>,
    estimate_accuracy: Accuracy,
    estimated: Option<u64>,
    reserved: u64,
    state: String,
    settlement_status: Option<String>,
    counters: Option<Counters>,
    overage: u64,
}

impl ReservationRow {
    fn value(&self) -> Value {
        json!({
            "invocationId": self.invocation,
            "budgetId": self.budget,
            "runId": self.run,
            "commandId": self.command,
            "state": self.state,
            "estimateAccuracy": self.estimate_accuracy.encode(),
            "estimatedTokens": self.estimated,
            "reservedTokens": self.reserved,
            "settlementStatus": self.settlement_status,
            "usage": self.counters.map(Counters::value),
            "overageTokens": self.overage,
        })
    }
}

pub fn workflow_report(params: &Value) -> LedgerResult<Value> {
    let ledger = open_ledger(params)?;
    let run_filter = optional_text(params, "runId")?;
    let Some(schema_version) = graph_schema_version(&ledger.connection)? else {
        return Ok(empty_workflow_report());
    };
    if schema_version != WORKFLOW_LEDGER_SCHEMA_VERSION {
        return Err(LedgerError::invalid("usage_ledger_schema_unsupported"));
    }
    let admission = admission_projection(&ledger.connection, run_filter.as_deref())?;
    let runs = read_runs(&ledger.connection, run_filter.as_deref())?;

    let mut rendered_runs = Vec::with_capacity(runs.len());
    let mut overall = Counters::default();
    let mut exact_count = 0_u64;
    let mut estimated_count = 0_u64;

    for run in runs {
        let commands = read_commands(&ledger.connection, &run.id)?;
        let mut run_total = Counters::default();
        let mut run_exact = 0_u64;
        let mut run_estimated = 0_u64;
        let mut rendered_commands = Vec::with_capacity(commands.len());
        for command in commands {
            run_total = run_total.checked_sum(command.counters)?;
            if command.counters.total > 0 {
                match command.counters.accuracy {
                    Accuracy::Exact => run_exact = add_counters(run_exact, 1)?,
                    Accuracy::Estimated => run_estimated = add_counters(run_estimated, 1)?,
                    Accuracy::Unknown => {}
                }
            }
            rendered_commands.push(command.value());
        }
        overall = overall.checked_sum(run_total)?;
        exact_count = add_counters(exact_count, run_exact)?;
        estimated_count = add_counters(estimated_count, run_estimated)?;
        rendered_runs.push(json!({
            "runId": run.id,
            "revisionDigest": run.revision,
            "conversationId": run.conversation,
            "assistantMembershipId": run.assistant_membership,
            "status": run.status,
            "totals": run_total.totals_value(run_exact, run_estimated),
            "commands": rendered_commands,
        }));
    }

    Ok(json!({
        "ok": true,
        "schemaVersion": WORKFLOW_LEDGER_REPORT_SCHEMA,
        "ledgerSchemaVersion": WORKFLOW_LEDGER_SCHEMA_VERSION,
        "resultKind": WORKFLOW_LEDGER_RESULT_KIND,
        "summary": overall.totals_value(exact_count, estimated_count),
        "admission": admission,
        "runs": rendered_runs,
    }))
}

fn empty_workflow_report() -> Value {
    json!({
        "ok": true,
        "schemaVersion": WORKFLOW_LEDGER_REPORT_SCHEMA,
        "ledgerSchemaVersion": WORKFLOW_LEDGER_SCHEMA_VERSION,
        "resultKind": WORKFLOW_LEDGER_RESULT_KIND,
        "summary": Counters::default().totals_value(0, 0),
        "admission": {
            "schemaVersion": 1,
            "status": "unknown",
            "stopsNewDispatch": false,
            "keepsInFlight": false,
            "inFlightCount": 0,
            "unknownInFlightCount": 0,
            "pools": [],
            "reservations": [],
        },
        "runs": [],
    })
}

fn graph_schema_version(connection: &Connection) -> LedgerResult<Option<i64>> {
    if !table_exists(connection, "graph_usage_schema")? {
        return Ok(None);
    }
    connection
        .query_row(
            "SELECT version FROM graph_usage_schema WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .map(Some)
        .map_err(|_| LedgerError::storage())
}

fn table_exists(connection: &Connection, table: &str) -> LedgerResult<bool> {
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |row| row.get(0),
        )
        .map_err(|_| LedgerError::storage())?;
    Ok(count > 0)
}

fn read_runs(connection: &Connection, run_filter: Option<&str>) -> LedgerResult<Vec<RunRow>> {
    let mut statement = connection
        .prepare(
            "SELECT run_id, revision_digest, conversation_id,
                    assistant_membership_id, status
             FROM graph_runs
             WHERE (?1 IS NULL OR run_id = ?1)
             ORDER BY updated_at_ms DESC, run_id DESC
             LIMIT ?2",
        )
        .map_err(|_| LedgerError::storage())?;
    let rows = statement
        .query_map(
            params![run_filter, WORKFLOW_LEDGER_MAX_RUNS as i64],
            |row| {
                Ok(RunRow {
                    id: row.get(0)?,
                    revision: row.get(1)?,
                    conversation: row.get(2)?,
                    assistant_membership: row.get(3)?,
                    status: row.get(4)?,
                })
            },
        )
        .map_err(|_| LedgerError::storage())?;
    collect_rows(rows)
}

fn read_commands(connection: &Connection, run_id: &str) -> LedgerResult<Vec<CommandRow>> {
    let mut statement = connection
        .prepare(
            "SELECT command_id, state_id, membership_id, kind, status, attempt,
                    agent_id, model, accuracy, prompt_tokens,
                    cached_input_tokens, completion_tokens, total_tokens
             FROM graph_commands
             WHERE run_id = ?1
             ORDER BY command_id",
        )
        .map_err(|_| LedgerError::storage())?;
    let rows = statement
        .query_map(params![run_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, i64>(12)?,
            ))
        })
        .map_err(|_| LedgerError::storage())?;

    let mut commands = Vec::new();
    for row in rows {
        let raw = row.map_err(|_| LedgerError::storage())?;
        commands.push(CommandRow {
            id: raw.0,
            state: raw.1,
            membership: raw.2,
            kind: raw.3,
            status: raw.4,
            attempt: stored_counter(raw.5)?,
            agent: raw.6,
            model: raw.7,
            counters: Counters {
                accuracy: Accuracy::decode(&raw.8)?,
                prompt: stored_counter(raw.9)?,
                cached: stored_counter(raw.10)?,
                completion: stored_counter(raw.11)?,
                total: stored_counter(raw.12)?,
            }
            .validate_stored()?,
        });
    }
    Ok(commands)
}

fn admission_projection(connection: &Connection, run_filter: Option<&str>) -> LedgerResult<Value> {
    let pools = read_pools(connection)?;
    let mut rendered_pools = Vec::with_capacity(pools.len());
    let mut any_exhausted = false;
    for pool in pools {
        let open = open_reservation_totals(connection, &pool.id)?;
        let available = remaining_budget(&pool, open);
        any_exhausted |= available == Some(0);
        rendered_pools.push(pool_value(&pool, open, available));
    }

    let reservation_rows = read_reservations(connection, run_filter)?;
    let rendered_reservations = reservation_rows
        .iter()
        .map(ReservationRow::value)
        .collect::<Vec<_>>();
    let in_flight = rendered_reservations
        .iter()
        .filter(|row| {
            matches!(
                row.get("state").and_then(Value::as_str),
                Some("reserved" | "unknown")
            )
        })
        .count();
    let unknown = rendered_reservations
        .iter()
        .filter(|row| row.get("state").and_then(Value::as_str) == Some("unknown"))
        .count();

    let mut projection = json!({
        "schemaVersion": 1,
        "status": if any_exhausted {
            "waiting-budget"
        } else if rendered_pools.is_empty() {
            "unknown"
        } else {
            "ready"
        },
        "stopsNewDispatch": any_exhausted,
        "keepsInFlight": any_exhausted || in_flight > 0,
        "inFlightCount": in_flight,
        "unknownInFlightCount": unknown,
        "pools": rendered_pools,
        "reservations": rendered_reservations,
    });
    if any_exhausted {
        projection["prompt"] = json!({
            "code": "budget_adjustment_required",
            "recovery": "adjust_budget_and_resume",
        });
    }
    Ok(projection)
}

fn pool_value(pool: &PoolRow, open: OpenReservationTotals, available: Option<u64>) -> Value {
    json!({
        "budgetId": pool.id,
        "limitTokens": pool.limit,
        "observedUsedTokens": pool.observed_used,
        "observedRemainingTokens": pool.observed_remaining,
        "actualTokens": pool.actual,
        "reservedTokens": open.reserved,
        "inFlightCount": open.count,
        "unknownInFlightCount": open.unknown,
        "availableTokens": available,
        "status": match available {
            Some(0) => "exhausted",
            Some(_) => "available",
            None => "unknown",
        },
    })
}

fn read_pools(connection: &Connection) -> LedgerResult<Vec<PoolRow>> {
    let mut statement = connection
        .prepare(
            "SELECT budget_id, limit_tokens, observed_used_tokens,
                    observed_remaining_tokens, actual_tokens
             FROM graph_usage_budget_pools
             ORDER BY budget_id",
        )
        .map_err(|_| LedgerError::storage())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .map_err(|_| LedgerError::storage())?;

    let mut pools = Vec::new();
    for row in rows {
        let raw = row.map_err(|_| LedgerError::storage())?;
        pools.push(PoolRow {
            id: raw.0,
            limit: stored_optional_counter(raw.1)?,
            observed_used: stored_optional_counter(raw.2)?,
            observed_remaining: stored_optional_counter(raw.3)?,
            actual: stored_counter(raw.4)?,
        });
    }
    Ok(pools)
}

fn open_reservation_totals(
    connection: &Connection,
    budget_id: &str,
) -> LedgerResult<OpenReservationTotals> {
    let (reserved, count, unknown) = connection
        .query_row(
            "SELECT COALESCE(SUM(reserved_tokens), 0), COUNT(*),
                    COALESCE(SUM(state = 'unknown'), 0)
             FROM graph_usage_reservations
             WHERE budget_id = ?1 AND state IN ('reserved', 'unknown')",
            params![budget_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .map_err(|_| LedgerError::storage())?;
    Ok(OpenReservationTotals {
        reserved: stored_counter(reserved)?,
        count: stored_counter(count)?,
        unknown: stored_counter(unknown)?,
    })
}

fn remaining_budget(pool: &PoolRow, open: OpenReservationTotals) -> Option<u64> {
    let mut candidates = Vec::with_capacity(2);
    if let Some(limit) = pool.limit {
        let consumed = pool.observed_used.unwrap_or(0).max(pool.actual);
        candidates.push(limit.saturating_sub(consumed));
    }
    if let Some(remaining) = pool.observed_remaining {
        candidates.push(remaining.saturating_sub(pool.actual));
    }
    candidates
        .into_iter()
        .min()
        .map(|available| available.saturating_sub(open.reserved))
}

fn read_reservations(
    connection: &Connection,
    run_filter: Option<&str>,
) -> LedgerResult<Vec<ReservationRow>> {
    let mut statement = connection
        .prepare(
            "SELECT invocation_id, budget_id, run_id, command_id,
                    estimate_accuracy, estimated_tokens, reserved_tokens, state,
                    settlement_status, prompt_tokens, cached_input_tokens,
                    completion_tokens, total_tokens, usage_accuracy, overage_tokens
             FROM graph_usage_reservations
             WHERE (?1 IS NULL OR run_id = ?1)
             ORDER BY updated_at_ms DESC, invocation_id DESC",
        )
        .map_err(|_| LedgerError::storage())?;
    let rows = statement
        .query_map(params![run_filter], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, Option<i64>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, i64>(14)?,
            ))
        })
        .map_err(|_| LedgerError::storage())?;

    let mut reservations = Vec::new();
    for row in rows {
        let raw = row.map_err(|_| LedgerError::storage())?;
        let counters = raw
            .12
            .map(|_| {
                Counters {
                    prompt: stored_optional_counter(raw.9)?.unwrap_or(0),
                    cached: stored_optional_counter(raw.10)?.unwrap_or(0),
                    completion: stored_optional_counter(raw.11)?.unwrap_or(0),
                    total: stored_optional_counter(raw.12)?.unwrap_or(0),
                    accuracy: Accuracy::decode(raw.13.as_deref().unwrap_or("unknown"))?,
                }
                .validate_stored()
            })
            .transpose()?;
        reservations.push(ReservationRow {
            invocation: raw.0,
            budget: raw.1,
            run: raw.2,
            command: raw.3,
            estimate_accuracy: Accuracy::decode(&raw.4)?,
            estimated: stored_optional_counter(raw.5)?,
            reserved: stored_counter(raw.6)?,
            state: raw.7,
            settlement_status: raw.8,
            counters,
            overage: stored_counter(raw.14)?,
        });
    }
    Ok(reservations)
}

fn collect_rows<T>(
    rows: rusqlite::MappedRows<'_, impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>>,
) -> LedgerResult<Vec<T>> {
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| LedgerError::storage())
}

fn stored_counter(value: i64) -> LedgerResult<u64> {
    u64::try_from(value).map_err(|_| LedgerError::invalid("usage_ledger_storage_invalid"))
}

fn stored_optional_counter(value: Option<i64>) -> LedgerResult<Option<u64>> {
    value.map(stored_counter).transpose()
}

fn optional_text(params: &Value, key: &str) -> LedgerResult<Option<String>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty()
                || trimmed.len() > 256
                || trimmed.chars().any(|character| character.is_control())
            {
                return Err(LedgerError::invalid("usage_ledger_request_invalid"));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(LedgerError::invalid("usage_ledger_request_invalid")),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingGraphObligation {
    pub scope_ref: String,
    pub state: String,
}

pub fn pending_graph_obligations(
    connection: &Connection,
) -> LedgerResult<Vec<PendingGraphObligation>> {
    if !table_exists(connection, "graph_usage_reservations")? {
        return Ok(Vec::new());
    }
    match graph_schema_version(connection)? {
        Some(version) if version == WORKFLOW_LEDGER_SCHEMA_VERSION => {}
        Some(_) => return Err(LedgerError::invalid("usage_ledger_schema_unsupported")),
        None => return Err(LedgerError::invalid("usage_ledger_storage_invalid")),
    }

    let mut statement = connection
        .prepare(
            "SELECT DISTINCT COALESCE(run_id, invocation_id), state
             FROM graph_usage_reservations
             WHERE state IN ('reserved', 'unknown')
             ORDER BY 1, 2",
        )
        .map_err(|_| LedgerError::storage())?;
    let rows = statement
        .query_map([], |row| {
            Ok(PendingGraphObligation {
                scope_ref: row.get(0)?,
                state: row.get(1)?,
            })
        })
        .map_err(|_| LedgerError::storage())?;
    collect_rows(rows)
}

pub fn open_ledger(params: &Value) -> LedgerResult<Ledger> {
    let state_root = params
        .get("stateRoot")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .ok_or_else(LedgerError::storage)?;
    make_private_directory(&state_root)?;
    let ledger_directory = state_root.join("agent-usage");
    make_private_directory(&ledger_directory)?;
    let database = ledger_directory.join(WORKFLOW_LEDGER_FILE_NAME);

    let mut attempt = 0_u32;
    let connection = loop {
        let opened = Connection::open(&database)
            .and_then(|connection| connection.execute_batch(STORE_PRAGMAS).map(|_| connection));
        match opened {
            Ok(connection) => break connection,
            Err(error) if attempt < OPEN_ATTEMPTS && sqlite_busy(&error) => {
                attempt += 1;
                std::thread::sleep(OPEN_RETRY_DELAY);
            }
            Err(_) => return Err(LedgerError::storage()),
        }
    };

    Ok(Ledger { connection })
}

fn make_private_directory(path: &Path) -> LedgerResult<()> {
    fs::create_dir_all(path).map_err(|_| LedgerError::storage())?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| LedgerError::storage())?;
    Ok(())
}

fn sqlite_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if inner.code == rusqlite::ErrorCode::DatabaseBusy
    )
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn root(label: &str) -> PathBuf {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "metera-usage-ledger-{label}-{}-{nonce}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn params(root: &Path) -> Value {
        json!({"stateRoot": root.to_string_lossy()})
    }

    fn create_graph_schema(connection: &Connection) {
        connection
            .execute_batch(
                "CREATE TABLE graph_usage_schema(
                    singleton INTEGER PRIMARY KEY CHECK(singleton=1), version INTEGER NOT NULL
                 );
                 INSERT INTO graph_usage_schema(singleton,version) VALUES(1,2);
                 CREATE TABLE graph_runs(
                    run_id TEXT PRIMARY KEY, revision_digest TEXT NOT NULL,
                    conversation_id TEXT, assistant_membership_id TEXT,
                    status TEXT NOT NULL, created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE graph_commands(
                    command_id TEXT PRIMARY KEY, run_id TEXT NOT NULL,
                    state_id TEXT NOT NULL, membership_id TEXT, kind TEXT NOT NULL,
                    status TEXT NOT NULL, attempt INTEGER NOT NULL, agent_id TEXT,
                    model TEXT, accuracy TEXT NOT NULL, prompt_tokens INTEGER NOT NULL,
                    cached_input_tokens INTEGER NOT NULL, completion_tokens INTEGER NOT NULL,
                    total_tokens INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE graph_usage_budget_pools(
                    budget_id TEXT PRIMARY KEY, limit_tokens INTEGER,
                    observed_used_tokens INTEGER, observed_remaining_tokens INTEGER,
                    actual_tokens INTEGER NOT NULL DEFAULT 0, updated_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE graph_usage_reservations(
                    invocation_id TEXT PRIMARY KEY, budget_id TEXT NOT NULL,
                    run_id TEXT, command_id TEXT, estimate_accuracy TEXT NOT NULL,
                    estimated_tokens INTEGER, reserved_tokens INTEGER NOT NULL,
                    state TEXT NOT NULL, settlement_status TEXT, prompt_tokens INTEGER,
                    cached_input_tokens INTEGER, completion_tokens INTEGER,
                    total_tokens INTEGER, usage_accuracy TEXT,
                    overage_tokens INTEGER NOT NULL DEFAULT 0,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
                 );",
            )
            .expect("graph fixture schema");
    }

    fn seed_run(connection: &Connection, run_id: &str, status: &str) {
        let now = now_ms();
        connection
            .execute(
                "INSERT INTO graph_runs(
                    run_id, revision_digest, conversation_id,
                    assistant_membership_id, status, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![
                    run_id,
                    format!("revision:{run_id}"),
                    "conversation:test",
                    "membership:assistant",
                    status,
                    now
                ],
            )
            .expect("run");
    }

    fn seed_command(
        connection: &Connection,
        run_id: &str,
        command_id: &str,
        usage: (u64, u64, u64, u64),
    ) {
        connection
            .execute(
                "INSERT INTO graph_commands(
                    command_id, run_id, state_id, membership_id, kind, status,
                    attempt, agent_id, model, accuracy, prompt_tokens,
                    cached_input_tokens, completion_tokens, total_tokens, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    command_id,
                    run_id,
                    "state:actor",
                    "membership:worker",
                    "actor",
                    "succeeded",
                    1,
                    "codex",
                    "gpt-model",
                    "exact",
                    usage.0,
                    usage.1,
                    usage.2,
                    usage.3,
                    now_ms()
                ],
            )
            .expect("command");
    }

    fn seed_pool(connection: &Connection, budget_id: &str, limit: i64, used: i64) {
        connection
            .execute(
                "INSERT INTO graph_usage_budget_pools(
                    budget_id, limit_tokens, observed_used_tokens,
                    observed_remaining_tokens, actual_tokens, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 0, ?5)",
                params![budget_id, limit, used, limit - used, now_ms()],
            )
            .expect("pool");
    }

    fn seed_reservation(
        connection: &Connection,
        invocation_id: &str,
        budget_id: &str,
        run_id: Option<&str>,
        state: &str,
        reserved: i64,
    ) {
        connection
            .execute(
                "INSERT INTO graph_usage_reservations(
                    invocation_id, budget_id, run_id, command_id, estimate_accuracy,
                    estimated_tokens, reserved_tokens, state, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'estimated', ?5, ?5, ?6, ?7, ?7)",
                params![
                    invocation_id,
                    budget_id,
                    run_id,
                    invocation_id,
                    reserved,
                    state,
                    now_ms()
                ],
            )
            .expect("reservation");
    }

    #[test]
    fn an_empty_store_projects_a_current_empty_report() {
        let root = root("empty");
        let report = workflow_report(&params(&root)).expect("report");
        assert_eq!(report["schemaVersion"], WORKFLOW_LEDGER_REPORT_SCHEMA);
        assert_eq!(
            report["ledgerSchemaVersion"],
            WORKFLOW_LEDGER_SCHEMA_VERSION
        );
        assert_eq!(report["resultKind"], WORKFLOW_LEDGER_RESULT_KIND);
        assert_eq!(report["summary"]["totalTokens"], 0);
        assert_eq!(report["admission"]["status"], "unknown");
        assert_eq!(report["runs"].as_array().expect("runs").len(), 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stored_command_counters_project_without_payload_text() {
        let root = root("report");
        let ledger = open_ledger(&params(&root)).expect("ledger");
        create_graph_schema(&ledger.connection);
        seed_run(&ledger.connection, "run:one", "completed");
        seed_command(&ledger.connection, "run:one", "command:one", (11, 3, 5, 16));

        let report = workflow_report(&params(&root)).expect("report");
        assert_eq!(report["summary"]["promptTokens"], 11);
        assert_eq!(report["summary"]["cachedInputTokens"], 3);
        assert_eq!(report["summary"]["completionTokens"], 5);
        assert_eq!(report["summary"]["totalTokens"], 16);
        assert_eq!(report["summary"]["exactCount"], 1);
        assert_eq!(report["runs"][0]["commands"][0]["commandId"], "command:one");
        assert!(
            report["runs"][0]["commands"][0]["usage"]
                .get("prompt")
                .is_none()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn open_reservations_are_pending_obligations_and_reduce_available_budget() {
        let root = root("pending");
        let ledger = open_ledger(&params(&root)).expect("ledger");
        create_graph_schema(&ledger.connection);
        seed_pool(&ledger.connection, "pool:one", 10, 2);
        seed_reservation(
            &ledger.connection,
            "invocation:one",
            "pool:one",
            Some("run:one"),
            "reserved",
            5,
        );

        let report = workflow_report(&params(&root)).expect("report");
        assert_eq!(report["admission"]["pools"][0]["availableTokens"], 3);
        assert_eq!(report["admission"]["inFlightCount"], 1);

        let pending = pending_graph_obligations(&ledger.connection).expect("pending");
        assert_eq!(
            pending,
            vec![PendingGraphObligation {
                scope_ref: "run:one".to_owned(),
                state: "reserved".to_owned(),
            }]
        );

        ledger
            .connection
            .execute(
                "UPDATE graph_usage_reservations SET state = 'unknown' WHERE invocation_id = ?1",
                params!["invocation:one"],
            )
            .expect("unknown");
        let pending = pending_graph_obligations(&ledger.connection).expect("pending");
        assert_eq!(pending[0].state, "unknown");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_exhausted_pool_changes_the_admission_projection() {
        let root = root("exhausted");
        let ledger = open_ledger(&params(&root)).expect("ledger");
        create_graph_schema(&ledger.connection);
        seed_pool(&ledger.connection, "pool:empty", 4, 4);
        let report = workflow_report(&params(&root)).expect("report");
        assert_eq!(report["admission"]["status"], "waiting-budget");
        assert_eq!(report["admission"]["stopsNewDispatch"], true);
        assert_eq!(report["admission"]["pools"][0]["status"], "exhausted");
        let _ = fs::remove_dir_all(root);
    }
}
