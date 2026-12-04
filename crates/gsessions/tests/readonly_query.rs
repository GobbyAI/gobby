use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::readonly_guard::{StatementDecision, classify_statement};
use gobby_sessions::readonly_query::query_readonly;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;

const PROJECT: &str = "50000000-0000-4000-8000-000000000074";

fn with_fixture(test: impl AsyncFnOnce(&Pool) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let db = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut fixture = connect_readwrite_without_grant(db.url())?;
    fixture.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
        &[&PROJECT, &"readonly-fixture"],
    )?;
    fixture.batch_execute(
        "CREATE TABLE readonly_fixture_ungranted (marker integer NOT NULL);
         INSERT INTO readonly_fixture_ungranted VALUES (7);
         GRANT SELECT ON readonly_fixture_ungranted TO gobby_daemon_runtime;",
    )?;
    drop(fixture);
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-readonly-fixture".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(test(&pool));
    drop(pool);
    db.teardown()?;
    result
}

#[test]
fn readonly_query_matches_corpus_and_limits() -> Result<()> {
    with_fixture(async |pool| {
        let answer = query_readonly(pool, "SELECT 1 AS one", &[], None).await;
        assert!(
            answer.is_ok(),
            "the recorded read must return rows: {answer:?}"
        );
        assert_eq!(
            answer?,
            json!({"success": true, "rows": [{"one": 1}], "limit": 200})
        );

        let answer = query_readonly(
            pool,
            "SELECT %s::text AS name",
            &[json!("readonly-fixture")],
            Some(&json!(0)),
        )
        .await?;
        assert_eq!(
            answer,
            json!({"success": true, "rows": [{"name": "readonly-fixture"}], "limit": 1})
        );

        let answer = query_readonly(
            pool,
            "SELECT name FROM projects WHERE id = %s::uuid",
            &[json!(PROJECT)],
            None,
        )
        .await?;
        assert_eq!(answer, json!({"success": true, "rows": [], "limit": 200}));

        let answer = query_readonly(
            pool,
            "SELECT n FROM generate_series(1, 2001) AS series(n) ORDER BY n",
            &[],
            Some(&json!(2001)),
        )
        .await?;
        assert_eq!(answer["success"], json!(true));
        assert_eq!(answer["limit"], json!(2000));
        let rows = answer["rows"].as_array().expect("rows array");
        assert_eq!(rows.len(), 2000);
        assert_eq!(rows.last(), Some(&json!({"n": 2000})));

        for limit in [json!(true), json!("2"), json!(1.5)] {
            let answer = query_readonly(pool, "SELECT 1 AS one", &[], Some(&limit)).await?;
            assert_eq!(
                answer,
                json!({
                    "success": false,
                    "error": "limit must be an integer",
                    "error_code": "invalid_query",
                })
            );
        }
        Ok(())
    })
}

#[test]
fn readonly_guard_refuses_unsafe_statements() -> Result<()> {
    const WRITE: &str = "CREATE TABLE readonly_fixture_write (value integer)";
    const WRITE_MESSAGE: &str = "Only a single SELECT or WITH statement is accepted.";
    assert_eq!(
        classify_statement(WRITE),
        Some(StatementDecision::Refused(WRITE_MESSAGE))
    );
    assert_eq!(
        classify_statement("SELECT 1; SELECT 2"),
        Some(StatementDecision::Refused("Send one statement per call.")),
    );
    assert_eq!(
        classify_statement("SELECT 1;"),
        Some(StatementDecision::Allowed)
    );

    with_fixture(async |pool| {
        let answer = query_readonly(pool, WRITE, &[], None).await?;
        assert_eq!(
            answer,
            json!({
                "success": false,
                "error": WRITE_MESSAGE,
                "error_code": "query_refused",
            })
        );
        let client = pool.get().await?;
        let row = client
            .query_one(
                "SELECT to_regclass('public.readonly_fixture_write')::text",
                &[],
            )
            .await?;
        assert_eq!(row.try_get::<_, Option<String>>(0)?, None);
        Ok(())
    })
}

#[test]
fn readonly_role_and_timeout_fail_closed() -> Result<()> {
    with_fixture(async |pool| {
        let answer = query_readonly(
            pool,
            "SELECT current_user::text AS active_role,
                    current_setting('transaction_read_only') AS read_only,
                    current_setting('transaction_isolation') AS isolation,
                    current_setting('standard_conforming_strings') AS literal_strings,
                    current_setting('statement_timeout') AS timeout",
            &[],
            None,
        )
        .await;
        assert!(
            answer.is_ok(),
            "the role probe must return rows: {answer:?}"
        );
        assert_eq!(
            answer?,
            json!({
                "success": true,
                "rows": [{
                    "active_role": "gobby_query_readonly",
                    "read_only": "on",
                    "isolation": "repeatable read",
                    "literal_strings": "on",
                    "timeout": "5s",
                }],
                "limit": 200,
            })
        );

        let denied = query_readonly(
            pool,
            "SELECT marker FROM readonly_fixture_ungranted",
            &[],
            None,
        )
        .await?;
        assert_eq!(denied["success"], json!(false));
        assert_eq!(denied["error_code"], json!("query_failed"));
        assert!(
            denied["error"]
                .as_str()
                .is_some_and(|error| error.contains("permission denied"))
        );

        let timeout = query_readonly(pool, "SELECT 1 AS one FROM pg_sleep(6)", &[], None).await?;
        assert_eq!(timeout["success"], json!(false));
        assert_eq!(timeout["error_code"], json!("query_failed"));
        assert!(
            timeout["error"]
                .as_str()
                .is_some_and(|error| error.contains("statement timeout"))
        );

        let client = pool.get().await?;
        let row = client
            .query_one(
                "SELECT current_user::text, marker FROM readonly_fixture_ungranted",
                &[],
            )
            .await?;
        assert_eq!(row.try_get::<_, String>(0)?, "gobby_daemon_runtime");
        assert_eq!(row.try_get::<_, i32>(1)?, 7);
        drop(client);
        let reused = query_readonly(pool, "SELECT 1 AS one", &[], None).await?;
        assert_eq!(reused.get("rows"), Some(&json!([{"one": 1}])));
        Ok(())
    })
}
