use super::*;
use serde_json::json;
use uuid::Uuid;

const JAN_10: i64 = 1_736_510_400; // 2025-01-10T12:00:00Z
const JAN_11: i64 = JAN_10 + 86_400;

struct Fixture {
    home: PathBuf,
    source: PathBuf,
    params: Value,
    window: UsageWindow,
}

impl Fixture {
    fn new() -> Self {
        let home = std::env::temp_dir().join(format!("devin-usage-test-{}", Uuid::new_v4()));
        let source = home.join(".local/share/devin/cli/sessions.db");
        let params = json!({"homeDir":home, "stateRoot":home.join("state")});
        let window =
            UsageWindow::from_params(&json!({"now":"2025-01-11T23:00:00Z","historyDays":2}));
        Self {
            home,
            source,
            params,
            window,
        }
    }
    fn init(&self) -> Connection {
        fs::create_dir_all(self.source.parent().unwrap()).unwrap();
        let db = Connection::open(&self.source).unwrap();
        db.execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY, last_activity_at INTEGER);
            CREATE INDEX idx_sessions_activity ON sessions(last_activity_at);
            CREATE TABLE message_nodes(row_id INTEGER PRIMARY KEY, session_id TEXT, created_at INTEGER, chat_message TEXT);
            CREATE INDEX idx_message_nodes_session ON message_nodes(session_id);
            INSERT INTO sessions VALUES('s1',1736510400);").unwrap();
        db
    }
    fn run(&self) -> HistoryUsageSummary {
        let mut warnings = vec![];
        let summary = summarize_devin(
            &self.params,
            || panic!("explicit home ignored"),
            &self.window,
            &mut warnings,
        )
        .unwrap();
        assert!(warnings.is_empty());
        summary
    }
    fn cache(&self) -> PathBuf {
        self.home.join("state").join(SIDECAR)
    }
    fn mark(&self) -> (i64, i64) {
        Connection::open(self.cache())
            .unwrap()
            .query_row(
                "SELECT COUNT(*),MAX(last_row_id) FROM devin_usage_watermark",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn insert(db: &Connection, id: i64, at: i64, model: &str, input: i64) {
    let chat = json!({"metadata":{"generation_model":model,"metrics":{
        "input_tokens":input,"output_tokens":5,"cache_read_tokens":2,"cache_creation_tokens":1}}});
    db.execute(
        "INSERT INTO message_nodes VALUES(?1,'s1',?2,?3)",
        params![id, at, chat.to_string()],
    )
    .unwrap();
}

#[test]
fn incremental_sync_advances_single_watermark_across_batches_and_replays() {
    let f = Fixture::new();
    let db = f.init();
    insert(&db, 1, JAN_10, "model-a", 100);
    assert_eq!(f.run().explicit_total_tokens, 108);
    assert_eq!(f.mark(), (1, 1));
    // More than a batch, including rows without metrics. Read neither old
    // message JSON nor the whole store on subsequent scans.
    db.execute_batch(
        "UPDATE message_nodes SET chat_message='not parsed again' WHERE row_id=1;
        WITH RECURSIVE ids(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM ids WHERE i<2002)
        INSERT INTO message_nodes SELECT i,'s1',1736510400,'{}' FROM ids;",
    )
    .unwrap();
    insert(&db, 2003, JAN_11, "model-b", 10);
    for _ in 0..2 {
        let summary = f.run();
        assert_eq!(summary.explicit_total_tokens, 126);
        assert_eq!(summary.message_count, 2);
        assert_eq!(f.mark(), (1, 2003));
    }
    db.execute("INSERT INTO message_nodes VALUES(2004,'s1',0,NULL)", [])
        .unwrap();
    assert_eq!(f.run().explicit_total_tokens, 126);
    assert_eq!(f.mark(), (1, 2004));
}

#[test]
fn window_keeps_days_models_and_cache_tokens_separate() {
    let f = Fixture::new();
    let db = f.init();
    insert(&db, 1, JAN_10, "model-a", 100);
    insert(&db, 2, JAN_10 * 1000, "model-b", 20);
    insert(&db, 3, JAN_11, "model-a", 10);
    insert(&db, 4, JAN_10 - 86_400, "model-a", 500);
    // A cold scan must not even parse nodes of inactive sessions.
    db.execute_batch(
        "INSERT INTO sessions VALUES('inactive',0);
        INSERT INTO message_nodes VALUES(5,'inactive',0,'not read');",
    )
    .unwrap();
    let summary = f.run();
    assert_eq!(summary.source, Some(SOURCE));
    assert_eq!(summary.daily_usage.len(), 2);
    assert_eq!(
        (
            summary.explicit_total_tokens,
            summary.explicit_prompt_tokens,
            summary.explicit_cached_input_tokens,
            summary.explicit_completion_tokens
        ),
        (154, 130, 9, 15)
    );
    assert_eq!(summary.explicit_records, 3);
    let day = &summary.daily_usage["2025-01-10"];
    assert_eq!(day.message_count, 2);
    assert_eq!(day.total_tokens, 136);
    let model = day.model_usage["model-a"];
    assert_eq!(
        (
            model.prompt_tokens,
            model.cached_input_tokens,
            model.total_tokens
        ),
        (103, 3, 108)
    );
    assert_eq!(
        summary.daily_usage["2025-01-11"].model_usage["model-a"].total_tokens,
        18
    );
    let report = summary.to_json();
    assert_eq!(report["dailyUsage"][0]["modelUsage"]["model-b"], 28);
}

#[test]
fn truncation_rebuilds_and_then_resumes_from_new_cursor() {
    let f = Fixture::new();
    let db = f.init();
    insert(&db, 42, JAN_10, "old-model", 500);
    assert_eq!(f.run().total_tokens(), 508);
    db.execute("DELETE FROM message_nodes", []).unwrap();
    insert(&db, 1, JAN_11, "new-model", 5);
    let summary = f.run();
    assert_eq!(summary.total_tokens(), 13);
    assert_eq!(summary.daily_usage.len(), 1);
    assert_eq!(f.mark(), (1, 1));
    db.execute("DELETE FROM message_nodes", []).unwrap();
    assert_eq!(f.run().message_count, 0);
    assert_eq!(f.mark(), (1, 0));
    insert(&db, 1, JAN_10, "new-model", 2);
    assert_eq!(f.run().total_tokens(), 10);
}

#[test]
fn missing_store_is_unavailable_and_does_not_create_state() {
    let f = Fixture::new();
    let mut warnings = vec![];
    let summary = summarize_devin(
        &json!({"stateRoot":f.home.join("state")}),
        || f.home.clone(),
        &f.window,
        &mut warnings,
    )
    .unwrap();
    assert_eq!(summary.source, Some("native-usage-source-unavailable"));
    assert!(warnings.is_empty());
    assert!(!f.home.exists());
}

#[test]
fn sync_failure_is_path_free_and_uncommitted_delta_is_retried() {
    let f = Fixture::new();
    let db = f.init();
    insert(&db, 1, JAN_10, "model-a", 5);
    assert_eq!(f.run().total_tokens(), 13);
    insert(&db, 2, JAN_10, "model-a", 5);
    db.execute(
        "INSERT INTO message_nodes VALUES(3,'s1',0,'private malformed payload')",
        [],
    )
    .unwrap();
    let mut warnings = vec![];
    let error =
        summarize_devin_sessions_db(&f.params, &f.source, &f.window, &mut warnings).unwrap_err();
    assert_eq!(format!("{error:#}"), SYNC_ERROR);
    assert_eq!(warnings, [json!({"code":SYNC_ERROR,"agentId":"devin"})]);
    assert_eq!(f.mark(), (1, 1));
    db.execute("DELETE FROM message_nodes WHERE row_id=3", [])
        .unwrap();
    assert_eq!(f.run().total_tokens(), 26);
}

#[test]
fn changing_home_or_day_projection_invalidates_derived_totals() {
    let mut f = Fixture::new();
    insert(&f.init(), 4, JAN_10 + 11 * 3600, "model-a", 2);
    assert!(f.run().daily_usage.contains_key("2025-01-10"));
    f.window = UsageWindow::from_params(
        &json!({"now":"2025-01-11T20:00:00Z","historyDays":2,"timezoneOffsetMinutes":120}),
    );
    assert!(f.run().daily_usage.contains_key("2025-01-11"));
    let other = Fixture::new();
    insert(&other.init(), 4, JAN_10, "model-b", 10);
    f.params["homeDir"] = json!(other.home);
    assert_eq!(f.run().total_tokens(), 18);
}
