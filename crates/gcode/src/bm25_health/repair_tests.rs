//! Cases for the BM25 repair port, after src/gobby/code_index/bm25_health.py:42-139 and
//! :216-245. The `serial_db` cases share the gcode test database and the repair lock.

use std::collections::BTreeMap;
use std::time::Duration;

use super::repair::{
    DEFAULT_LOCK_POLL, ReindexError, RepairOptions, lock_timeout_error, reindex_statement, repair,
    settle, with_status_error,
};
use super::{Bm25Health, REPAIR_COMMAND, REQUIRED_INDEXES, index_health, unavailable};

const MISSING_TEXT: &str = "required BM25 index is missing; run PostgreSQL setup/migrations";

fn status(indexes: Vec<super::Bm25IndexHealth>) -> Bm25Health {
    Bm25Health {
        healthy: indexes.iter().all(|index| index.state == "healthy"),
        repair_command: REPAIR_COMMAND.to_string(),
        indexes,
    }
}

fn options(timeout: Duration) -> RepairOptions<'static> {
    RepairOptions {
        timeout,
        lock_poll: DEFAULT_LOCK_POLL,
        fence: None,
    }
}

#[test]
fn reindex_statement_quotes_schema_and_index() {
    assert_eq!(
        reindex_statement("public.code_symbols_search_bm25"),
        r#"REINDEX INDEX "public"."code_symbols_search_bm25""#
    );
    assert_eq!(
        reindex_statement(r#"odd"schema.idx"#),
        r#"REINDEX INDEX "odd""schema"."idx""#
    );
}

#[test]
fn settle_marks_rebuilt_indexes_and_reindex_failures() {
    let after = status(vec![
        index_health("public.a", "healthy", None),
        index_health("public.b", "damaged", Some("still broken".into())),
    ]);
    let damaged = vec!["public.a".to_string(), "public.b".to_string()];
    let errors = BTreeMap::from([("public.b".to_string(), "disk full".to_string())]);

    let settled = settle(after, &damaged, &errors);

    assert!(settled.indexes[0].repaired);
    assert_eq!(settled.indexes[0].state, "healthy");
    assert!(!settled.indexes[1].repaired);
    assert_eq!(settled.indexes[1].state, "error");
    assert_eq!(
        settled.indexes[1].error.as_deref(),
        Some("REINDEX failed: disk full")
    );
    assert!(!settled.healthy);
}

#[test]
fn settle_recomputes_health_from_the_rebuilt_states() {
    let after = status(vec![
        index_health("public.a", "healthy", None),
        index_health("public.b", "healthy", None),
    ]);
    let mut stale = after;
    stale.healthy = false;

    let settled = settle(stale, &["public.a".to_string()], &BTreeMap::new());

    assert!(settled.healthy);
    assert!(settled.indexes[0].repaired);
    assert!(!settled.indexes[1].repaired);
}

#[test]
fn status_error_is_appended_to_unhealthy_indexes_only() {
    let health = status(vec![
        index_health("public.a", "healthy", None),
        index_health("public.b", "missing", Some("gone".into())),
        index_health("public.c", "error", None),
    ]);

    let marked = with_status_error(health, "late");

    assert_eq!(marked.indexes[0].error, None);
    assert_eq!(marked.indexes[1].error.as_deref(), Some("gone; late"));
    assert_eq!(marked.indexes[2].error.as_deref(), Some("late"));
}

#[test]
fn lock_timeout_text_formats_seconds_like_python() {
    assert_eq!(
        lock_timeout_error(Duration::from_secs(900)),
        "timed out waiting for BM25 repair lock after 900s"
    );
    assert_eq!(
        lock_timeout_error(Duration::from_millis(1_500)),
        "timed out waiting for BM25 repair lock after 1.5s"
    );
    assert_eq!(
        lock_timeout_error(Duration::from_nanos(333_333_300)),
        "timed out waiting for BM25 repair lock after 0.333333s"
    );
    assert_eq!(
        lock_timeout_error(Duration::from_micros(10)),
        "timed out waiting for BM25 repair lock after 1e-05s"
    );
    assert_eq!(
        lock_timeout_error(Duration::from_secs(10_000_000_000_000_000)),
        "timed out waiting for BM25 repair lock after 1e+16s"
    );
}

#[test]
fn unavailable_reports_every_required_index_as_error() {
    let health = unavailable("connection refused");

    assert!(!health.healthy);
    assert_eq!(health.repair_command, REPAIR_COMMAND);
    let names = health
        .indexes
        .iter()
        .map(|index| index.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, REQUIRED_INDEXES);
    for index in &health.indexes {
        assert_eq!(index.state, "error");
        assert_eq!(index.error.as_deref(), Some("connection refused"));
        assert!(!index.repaired);
        assert!(index.checks.is_empty());
    }
}

#[test]
fn unreachable_database_reports_the_unavailable_status() {
    let url = "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_gcode_test?connect_timeout=2";

    let health = repair(url, &options(Duration::from_secs(1))).expect("no fence, no refusal");

    assert!(!health.healthy);
    assert_eq!(health.indexes.len(), REQUIRED_INDEXES.len());
    for (index, name) in health.indexes.iter().zip(REQUIRED_INDEXES) {
        assert_eq!(index.name, name);
        assert_eq!(index.state, "error");
        assert!(
            index
                .error
                .as_deref()
                .is_some_and(|error| !error.is_empty())
        );
    }
}

mod serial_db {
    use std::time::{SystemTime, UNIX_EPOCH};

    use gobby_core::write_fence::WriteFence;
    use postgres::Client;

    use super::super::repair::{REPAIR_LOCK_NAME, reindex};
    use super::super::verify;
    use super::*;

    fn database_url() -> String {
        crate::test_env::postgres_test_database_url("BM25 repair")
    }

    fn connect(url: &str) -> Client {
        gobby_core::postgres::connect_readwrite(url).expect("connect to the gcode test database")
    }

    fn try_repair_lock(conn: &mut Client) -> bool {
        let acquired: bool = conn
            .query_one(
                "SELECT pg_try_advisory_lock(hashtextextended($1, 0))",
                &[&REPAIR_LOCK_NAME],
            )
            .expect("try the repair lock")
            .get(0);
        if acquired {
            conn.execute(
                "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
                &[&REPAIR_LOCK_NAME],
            )
            .expect("release the repair lock");
        }
        acquired
    }

    fn hold_repair_lock(url: &str) -> Client {
        let mut holder = connect(url);
        holder
            .execute(
                "SELECT pg_advisory_lock(hashtextextended($1, 0))",
                &[&REPAIR_LOCK_NAME],
            )
            .expect("hold the repair lock");
        holder
    }

    /// An empty schema the repair's connection resolves its index names in, dropped on exit.
    struct EmptySchema {
        url: String,
        name: String,
    }

    impl EmptySchema {
        fn create(url: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let name = format!("gcode_bm25_repair_{}_{nanos}", std::process::id());
            connect(url)
                .batch_execute(&format!("CREATE SCHEMA \"{name}\""))
                .expect("create the empty schema");
            Self {
                url: url.to_string(),
                name,
            }
        }

        /// The test URL with this schema first on the search path.
        fn url(&self) -> String {
            let separator = if self.url.contains('?') { '&' } else { '?' };
            format!(
                "{}{separator}options=-c%20search_path%3D{}",
                self.url, self.name
            )
        }

        fn index_names(&self) -> Vec<String> {
            ["code_symbols_search_bm25", "code_content_search_bm25"]
                .into_iter()
                .map(|index| format!("{}.{index}", self.name))
                .collect()
        }
    }

    impl Drop for EmptySchema {
        fn drop(&mut self) {
            if let Ok(mut conn) = gobby_core::postgres::connect_readwrite(&self.url) {
                let _ =
                    conn.batch_execute(&format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE", self.name));
            }
        }
    }

    fn relfilenode(conn: &mut Client, index: &str) -> u32 {
        conn.query_one(
            "SELECT relfilenode FROM pg_class WHERE oid = to_regclass($1)::oid",
            &[&index],
        )
        .expect("read the index's relfilenode")
        .get(0)
    }

    fn names(health: &Bm25Health) -> Vec<String> {
        health
            .indexes
            .iter()
            .map(|index| index.name.clone())
            .collect()
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn verify_qualifies_required_indexes_with_current_schema() {
        let mut conn = connect(&database_url());
        conn.batch_execute(
            "CREATE TEMP TABLE bm25_schema_witness (id integer); SET search_path TO pg_temp",
        )
        .expect("put the session's temp schema first");
        let schema: String = conn
            .query_one("SELECT current_schema()", &[])
            .expect("read current schema")
            .get(0);

        let health = verify(&mut conn);

        assert_eq!(
            names(&health),
            vec![
                format!("{schema}.code_symbols_search_bm25"),
                format!("{schema}.code_content_search_bm25"),
            ]
        );
        assert!(health.indexes.iter().all(|index| index.state == "missing"));
        assert!(!health.healthy);
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn repair_leaves_healthy_indexes_alone_and_releases_the_lock() {
        let url = database_url();

        let health = repair(&url, &options(Duration::from_secs(30))).expect("no fence");

        assert!(health.healthy, "{health:?}");
        assert_eq!(names(&health), REQUIRED_INDEXES);
        assert!(health.indexes.iter().all(|index| !index.repaired));
        assert!(
            try_repair_lock(&mut connect(&url)),
            "repair released its lock"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn repair_reports_missing_indexes_in_the_connections_schema() {
        let url = database_url();
        let schema = EmptySchema::create(&url);

        let health = repair(&schema.url(), &options(Duration::from_secs(30))).expect("no fence");

        assert_eq!(names(&health), schema.index_names());
        for index in &health.indexes {
            assert_eq!(index.state, "missing");
            assert_eq!(index.error.as_deref(), Some(MISSING_TEXT));
            assert!(!index.repaired);
        }
        assert!(!health.healthy);
        assert!(
            try_repair_lock(&mut connect(&url)),
            "repair released its lock"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn lock_wait_timeout_returns_a_healthy_status_unchanged() {
        let url = database_url();
        let _holder = hold_repair_lock(&url);

        let health = repair(&url, &options(Duration::from_millis(1_500))).expect("no fence");

        assert!(health.healthy, "{health:?}");
        assert_eq!(names(&health), REQUIRED_INDEXES);
        assert!(health.indexes.iter().all(|index| index.error.is_none()));
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn lock_wait_timeout_appends_its_error_to_unhealthy_indexes() {
        let url = database_url();
        let schema = EmptySchema::create(&url);
        let _holder = hold_repair_lock(&url);

        let health =
            repair(&schema.url(), &options(Duration::from_millis(1_500))).expect("no fence");

        assert_eq!(names(&health), schema.index_names());
        for index in &health.indexes {
            assert_eq!(
                index.error.as_deref(),
                Some(
                    "required BM25 index is missing; run PostgreSQL setup/migrations; \
                     timed out waiting for BM25 repair lock after 1.5s"
                )
            );
        }
        assert!(!health.healthy);
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn reindex_refuses_a_stale_fence() {
        let mut conn = connect(&database_url());
        let fence = WriteFence::new("bm25-repair-unseeded-deployment", 1);

        let outcome = reindex(&mut conn, REQUIRED_INDEXES[0], Some(&fence), &|| true);

        assert!(
            matches!(outcome, Err(ReindexError::Stale(_))),
            "{outcome:?}"
        );
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn reindex_reports_the_postgres_refusal_text() {
        let mut conn = connect(&database_url());

        let outcome = reindex(&mut conn, "public.bm25_repair_absent_index", None, &|| true);

        match outcome {
            Err(ReindexError::Failed(text)) => assert_eq!(
                text,
                "relation \"public.bm25_repair_absent_index\" does not exist"
            ),
            other => panic!("expected a PostgreSQL refusal, got {other:?}"),
        }
    }

    #[test]
    #[serial_test::serial(serial_db)]
    fn reindex_rebuilds_a_present_index() {
        let mut conn = connect(&database_url());
        let before = relfilenode(&mut conn, REQUIRED_INDEXES[1]);

        let outcome = reindex(&mut conn, REQUIRED_INDEXES[1], None, &|| true);

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_ne!(
            relfilenode(&mut conn, REQUIRED_INDEXES[1]),
            before,
            "REINDEX wrote a new relfilenode"
        );
    }
}
