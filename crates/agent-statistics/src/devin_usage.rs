//! Incremental, local-only Devin session usage. The source database is never
//! modified or hashed: only its row-id high-water mark and daily totals are
//! needed between scans.

use crate::contract::{DailyUsageSummary, HistoryUsageSummary, UNATTRIBUTED_MODEL};
use crate::persistence::client_state_store;
use crate::window::UsageWindow;
use anyhow::{Result, anyhow};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Rows, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

const SOURCE: &str = "devin-sessions-sqlite";
const SYNC_ERROR: &str = "devin_usage_sync_failed";
const SIDECAR: &str = "devin-usage-cache.sqlite3";
const BATCH: usize = 2_000;
// Cover the maximum report depth (90 local days), with timezone slack.
const COLD_START_SECONDS: i64 = 95 * 86_400;

/// Use `homeDir` when supplied; the embedding caller owns default home resolution.
pub fn summarize_devin(
    scan_params: &Value,
    default_home: impl FnOnce() -> PathBuf,
    window: &UsageWindow,
    warnings: &mut Vec<Value>,
) -> Result<HistoryUsageSummary> {
    let home = scan_params["homeDir"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(default_home);
    summarize_devin_sessions_db(
        scan_params,
        &home.join(".local/share/devin/cli/sessions.db"),
        window,
        warnings,
    )
}

/// Read an explicitly located session store. A missing store is unavailable,
/// not a measured zero. No SQLite error (which can include paths or data)
/// crosses the public boundary.
pub fn summarize_devin_sessions_db(
    scan_params: &Value,
    sessions_db: &Path,
    window: &UsageWindow,
    warnings: &mut Vec<Value>,
) -> Result<HistoryUsageSummary> {
    let run = || -> Result<HistoryUsageSummary> {
        match fs::metadata(sessions_db) {
            Ok(meta) if meta.is_file() => (),
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {
                return Ok(HistoryUsageSummary {
                    source: Some("native-usage-source-unavailable"),
                    ..Default::default()
                });
            }
        }
        let state = client_state_store(scan_params)?;
        let mut source = Connection::open_with_flags(
            sessions_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        source.busy_timeout(Duration::from_secs(1))?;
        let mut cache = Connection::open_with_flags(
            // The validated state directory may have platform symlinks in
            // its ancestors. NOFOLLOW must still protect the sidecar itself.
            fs::canonicalize(state.root())?.join(SIDECAR),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        cache.busy_timeout(Duration::from_secs(1))?;
        cache.execute_batch(
            "CREATE TABLE IF NOT EXISTS devin_usage_watermark(last_row_id INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS devin_usage_daily(
                 day TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER NOT NULL,
                 cached_input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
                 message_count INTEGER NOT NULL, PRIMARY KEY(day, model));
             CREATE TABLE IF NOT EXISTS devin_usage_binding(source_key BLOB NOT NULL, timezone TEXT NOT NULL);",
        )?;
        // Bind the sidecar to one source and day projection; never hash store
        // contents or persist the home path. Changing either requires a rebuild.
        let source_key = Sha256::digest(
            fs::canonicalize(sessions_db)?
                .as_os_str()
                .as_encoded_bytes(),
        );
        sync(&mut source, &mut cache, source_key.as_ref(), window)
    };
    run().map_err(|_| {
        warnings.push(json!({"code": SYNC_ERROR, "agentId": "devin"}));
        anyhow!(SYNC_ERROR)
    })
}

// The source indexes are on sessions.last_activity_at, message_nodes.session_id,
// and the integer primary key message_nodes.row_id. A cold scan visits recent
// sessions, not all history; thereafter we only walk new row IDs.
const METRICS: &str = "n.row_id, n.created_at,
    json_extract(n.chat_message, '$.metadata.generation_model'),
    json_extract(n.chat_message, '$.metadata.metrics.input_tokens'),
    json_extract(n.chat_message, '$.metadata.metrics.cache_read_tokens'),
    json_extract(n.chat_message, '$.metadata.metrics.cache_creation_tokens'),
    json_extract(n.chat_message, '$.metadata.metrics.output_tokens')";

fn sync(
    source: &mut Connection,
    cache: &mut Connection,
    source_key: &[u8],
    window: &UsageWindow,
) -> Result<HistoryUsageSummary> {
    let timezone = window.cache_timezone_key();
    let mut horizon = None;
    loop {
        // Lock before reading the watermark. Concurrent readers can never
        // apply the same delta twice. MAX and metric reads share a source
        // snapshot so a concurrent append cannot enter both cold and tail.
        let tx = cache.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let snapshot = source.transaction()?;
        let max: i64 = snapshot.query_row(
            "SELECT COALESCE(MAX(row_id), 0) FROM message_nodes",
            [],
            |r| r.get(0),
        )?;
        let cursor: Option<i64> = tx
            .query_row(
                "SELECT w.last_row_id FROM devin_usage_watermark w JOIN devin_usage_binding b
             ON w.rowid = 1 AND b.rowid = 1 WHERE b.source_key = ?1 AND b.timezone = ?2",
                params![source_key, timezone],
                |r| r.get(0),
            )
            .optional()?;
        let end = *horizon.get_or_insert(max);
        let next = match cursor {
            Some(cursor) if max >= cursor => {
                if cursor >= end.min(max) {
                    return aggregate(&tx, window);
                }
                let sql = format!(
                    "SELECT {METRICS} FROM message_nodes n WHERE n.row_id > ?1 AND n.row_id <= ?2 ORDER BY n.row_id LIMIT ?3"
                );
                let mut stmt = snapshot.prepare_cached(&sql)?;
                roll_up(&tx, stmt.query(params![cursor, end, BATCH as i64])?, window)?
                    .ok_or_else(|| anyhow!(SYNC_ERROR))?
            }
            _ => {
                // Includes truncation/replacement, a projection change, and a
                // legacy sidecar without a binding. Only derived data is reset.
                tx.execute_batch("DELETE FROM devin_usage_daily; DELETE FROM devin_usage_watermark; DELETE FROM devin_usage_binding;")?;
                tx.execute(
                    "INSERT INTO devin_usage_binding(rowid,source_key,timezone) VALUES(1,?1,?2)",
                    params![source_key, timezone],
                )?;
                let sql = format!(
                    "SELECT {METRICS} FROM sessions s CROSS JOIN message_nodes n
                    WHERE s.last_activity_at >= ?1 AND n.session_id = s.id"
                );
                let mut stmt = snapshot.prepare_cached(&sql)?;
                roll_up(
                    &tx,
                    stmt.query([window.now.unix_timestamp() - COLD_START_SECONDS])?,
                    window,
                )?;
                max
            }
        };
        snapshot.commit()?;
        tx.execute(
            "INSERT INTO devin_usage_watermark(rowid,last_row_id) VALUES(1,?1)
                    ON CONFLICT(rowid) DO UPDATE SET last_row_id=excluded.last_row_id",
            [next],
        )?;
        if next >= end.min(max) {
            let summary = aggregate(&tx, window)?;
            tx.commit()?;
            return Ok(summary);
        }
        tx.commit()?;
    }
}

#[derive(Default)]
struct Counts {
    input: u64,
    cached: u64,
    output: u64,
    messages: u64,
}

/// Stream rows; even rows without metrics advance the cursor. Coalesce up to
/// one batch before writing so repeated models do not cause per-message SQL writes.
fn roll_up(tx: &Connection, mut rows: Rows<'_>, window: &UsageWindow) -> Result<Option<i64>> {
    let mut totals = BTreeMap::<(String, String), Counts>::new();
    let mut last = None;
    let mut n = 0;
    while let Some(row) = rows.next()? {
        last = Some(row.get(0)?);
        let tokens = |col| -> rusqlite::Result<u64> {
            Ok(row.get::<_, Option<i64>>(col)?.unwrap_or(0).max(0) as u64)
        };
        let input = tokens(3)?;
        let cached = tokens(4)?.saturating_add(tokens(5)?);
        let output = tokens(6)?;
        if (input | cached | output) != 0
            && let Some(day) = row
                .get::<_, Option<i64>>(1)?
                .and_then(|at| window.date_key(&at.to_string()))
        {
            let model = row
                .get::<_, Option<String>>(2)?
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| UNATTRIBUTED_MODEL.into());
            let counts = totals.entry((day, model)).or_default();
            counts.input = counts.input.saturating_add(input);
            counts.cached = counts.cached.saturating_add(cached);
            counts.output = counts.output.saturating_add(output);
            counts.messages += 1;
        }
        n += 1;
        if n == BATCH {
            flush(tx, std::mem::take(&mut totals))?;
            n = 0;
        }
    }
    flush(tx, totals)?;
    Ok(last)
}

fn flush(tx: &Connection, totals: BTreeMap<(String, String), Counts>) -> Result<()> {
    if totals.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO devin_usage_daily(day,model,input_tokens,cached_input_tokens,output_tokens,message_count)
         VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(day,model) DO UPDATE SET
         input_tokens=input_tokens+excluded.input_tokens, cached_input_tokens=cached_input_tokens+excluded.cached_input_tokens,
         output_tokens=output_tokens+excluded.output_tokens, message_count=message_count+excluded.message_count")?;
    for ((day, model), c) in totals {
        stmt.execute(params![day, model, c.input, c.cached, c.output, c.messages])?;
    }
    Ok(())
}

fn aggregate(cache: &Connection, window: &UsageWindow) -> Result<HistoryUsageSummary> {
    let mut statement = cache.prepare("SELECT day,model,input_tokens,cached_input_tokens,output_tokens,message_count FROM devin_usage_daily
        WHERE day BETWEEN ?1 AND ?2 ORDER BY day,model")?;
    let mut rows = statement.query(params![window.start, window.end])?;
    let mut days = BTreeMap::<String, DailyUsageSummary>::new();
    while let Some(row) = rows.next()? {
        let input: u64 = row.get(2)?;
        let cached: u64 = row.get(3)?;
        let output: u64 = row.get(4)?;
        let messages: u64 = row.get(5)?;
        let total = input.saturating_add(cached).saturating_add(output);
        let day = days.entry(row.get(0)?).or_default();
        // The source reports uncached input and cache tokens separately.
        // ModelTokenUsageSummary represents cached tokens as a subset of prompt.
        day.prompt_tokens = day.prompt_tokens.saturating_add(input);
        day.cached_input_tokens = day.cached_input_tokens.saturating_add(cached);
        day.completion_tokens = day.completion_tokens.saturating_add(output);
        day.total_tokens = day.total_tokens.saturating_add(total);
        day.message_count = day.message_count.saturating_add(messages);
        day.explicit_records = day.explicit_records.saturating_add(messages);
        day.add_model_usage_with_variant(
            row.get(1)?,
            Default::default(),
            input.saturating_add(cached),
            cached,
            output,
            total,
        );
    }
    let mut summary = HistoryUsageSummary {
        source: Some(SOURCE),
        ..Default::default()
    };
    for (day, totals) in days {
        summary.adopt_daily_summary(day, totals);
    }
    Ok(summary)
}

#[cfg(test)]
mod tests;
