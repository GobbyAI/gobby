use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::readonly_guard::{StatementDecision, classify_statement};
use gobby_sessions::readonly_query::query_readonly;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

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
         GRANT SELECT ON readonly_fixture_ungranted TO gobby_daemon_runtime;
         CREATE FUNCTION readonly_fixture_text(statement text) RETURNS text LANGUAGE plpgsql
             AS $body$ DECLARE answer text; BEGIN EXECUTE statement INTO answer; RETURN answer; END $body$;
         CREATE SEQUENCE readonly_fixture_sequence;
         GRANT USAGE ON SEQUENCE readonly_fixture_sequence TO gobby_query_readonly;",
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
        StatementDecision::Refused(WRITE_MESSAGE)
    );
    assert_eq!(
        classify_statement("SELECT 1; SELECT 2"),
        StatementDecision::Refused("Send one statement per call."),
    );
    assert_eq!(classify_statement("SELECT 1;"), StatementDecision::Allowed);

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

#[test]
fn inherited_timeouts_only_tighten_the_tool_bounds() -> Result<()> {
    const PROBE: &str = "SELECT current_setting('statement_timeout') AS statement,
                                current_setting('lock_timeout') AS lock";
    with_fixture(async |pool| {
        // The pool hands the same connection back with its session settings.
        for (inherited, statement, lock) in [
            (
                "SET statement_timeout = 1500; SET lock_timeout = 700",
                "1500ms",
                "700ms",
            ),
            (
                "SET statement_timeout = 1500; SET lock_timeout = 0",
                "1500ms",
                "5s",
            ),
            (
                "SET statement_timeout = 60000; SET lock_timeout = 700",
                "5s",
                "700ms",
            ),
        ] {
            pool.get().await?.batch_execute(inherited).await?;
            let answer = query_readonly(pool, PROBE, &[], None).await?;
            assert_eq!(
                answer["rows"],
                json!([{"statement": statement, "lock": lock}]),
                "{inherited}: {answer}"
            );
        }
        Ok(())
    })
}

#[test]
fn an_interval_in_another_style_is_an_error() -> Result<()> {
    const DAY: &str = "SELECT '1 day'::interval AS v";
    const CLOCK: &str = "SELECT '12:00:00'::interval AS v";
    const ABSENT: &str = "SELECT NULL::interval AS v";
    with_fixture(async |pool| {
        let answer = query_readonly(pool, DAY, &[], None).await?;
        assert_eq!(answer["rows"], json!([{"v": "1 day, 0:00:00"}]), "{answer}");
        for style in ["iso_8601", "sql_standard", "postgres_verbose"] {
            let set = format!("SET IntervalStyle = {style}");
            pool.get().await?.batch_execute(&set).await?;
            for sql in [DAY, CLOCK] {
                let answer = query_readonly(pool, sql, &[], None).await;
                assert!(answer.is_err(), "{style}, {sql}: {answer:?}");
            }
            let answer = query_readonly(pool, ABSENT, &[], None).await?;
            assert_eq!(answer["rows"], json!([{"v": null}]), "{answer}");
        }
        Ok(())
    })
}

#[test]
fn inherited_display_settings_do_not_change_the_answer() -> Result<()> {
    // Plain columns answer as Python does under the defaults.
    const COLUMNS: &str = "SELECT '2026-02-03'::date AS day,
                                  '2026-02-03 04:05:06'::timestamp AS moment,
                                  '\\x00ff41'::bytea AS bytes";
    // Two recorded differences (message 6aa5411e). Python fails on the first under a
    // non-ISO DateStyle and renders the second in the hub's style.
    const ZONED: &str = "SELECT '2026-02-03 04:05:06+00'::timestamptz AS v";
    const CASTS: &str = "SELECT '2026-02-03'::date::text AS day, '\\x00ff41'::bytea::text AS bytes";
    with_fixture(async |pool| {
        let mut expected = Vec::new();
        for sql in [COLUMNS, ZONED] {
            let answer = query_readonly(pool, sql, &[], None).await?;
            assert_eq!(answer["success"], json!(true), "{sql}: {answer}");
            expected.push(answer);
        }
        let casts = json!([{"day": "2026-02-03", "bytes": "\\x00ff41"}]);
        for style in ["SQL, DMY", "Postgres, MDY", "German, DMY"] {
            let set = format!("SET DateStyle = '{style}'; SET bytea_output = escape");
            pool.get().await?.batch_execute(&set).await?;
            for (sql, expected) in [COLUMNS, ZONED].into_iter().zip(&expected) {
                let answer = query_readonly(pool, sql, &[], None).await?;
                assert_eq!(&answer, expected, "{style}, {sql}");
            }
            let answer = query_readonly(pool, CASTS, &[], None).await?;
            assert_eq!(answer["rows"], casts, "{style}: {answer}");
        }
        Ok(())
    })
}

#[test]
fn a_placeholder_cannot_hide_a_call_from_the_guard() -> Result<()> {
    // Bound, `$%s$` becomes `$$1$`, which opens a dollar quote.
    const HIDDEN: &str =
        "SELECT $%s$ ' $$ || readonly_fixture_text('SELECT current_user::text') AS v";
    with_fixture(async |pool| {
        let answer = query_readonly(pool, HIDDEN, &[json!(1)], None).await?;
        assert_eq!(answer["error_code"], json!("query_refused"), "{answer}");
        Ok(())
    })
}

#[test]
fn the_database_refuses_a_write_the_guard_lets_through() -> Result<()> {
    const ADVANCE: &str = "SELECT nextval('readonly_fixture_sequence')";
    assert_eq!(classify_statement(ADVANCE), StatementDecision::Allowed);
    with_fixture(async |pool| {
        let answer = query_readonly(pool, ADVANCE, &[], None).await?;
        assert_eq!(
            answer,
            json!({
                "success": false,
                "error": "Query failed: cannot execute nextval() in a read-only transaction",
                "error_code": "query_failed",
            })
        );
        Ok(())
    })
}

#[test]
fn a_dropped_call_leaves_no_role_or_transaction_behind() -> Result<()> {
    const PROBE: &str = "SELECT pg_backend_pid(), current_user::text, now()::text";
    with_fixture(async |pool| {
        let client = pool.get().await?;
        let pid: i32 = client.query_one(PROBE, &[]).await?.try_get(0)?;
        drop(client);

        let call = query_readonly(pool, "SELECT 1 AS one FROM pg_sleep(0.8)", &[], None);
        let dropped = tokio::time::timeout(Duration::from_millis(400), call).await;
        assert!(
            dropped.is_err(),
            "the call must still be running: {dropped:?}"
        );

        let client = pool.get().await?;
        let first = client.query_one(PROBE, &[]).await?;
        let second = client.query_one(PROBE, &[]).await?;
        for row in [&first, &second] {
            assert_eq!(row.try_get::<_, i32>(0)?, pid, "the same connection");
            assert_eq!(row.try_get::<_, String>(1)?, "gobby_daemon_runtime");
        }
        // Inside one transaction now() stands still.
        assert_ne!(
            first.try_get::<_, String>(2)?,
            second.try_get::<_, String>(2)?
        );
        Ok(())
    })
}

#[test]
fn withheld_credentials_are_refused() -> Result<()> {
    with_fixture(async |pool| {
        for sql in [
            "SELECT env FROM mcp_servers",
            "SELECT * FROM secrets",
            "SELECT row_to_json(s) FROM mcp_servers AS s",
        ] {
            let answer = query_readonly(pool, sql, &[], None).await?;
            assert_eq!(answer["success"], json!(false), "{sql}: {answer}");
            assert_eq!(answer.get("rows"), None, "{sql}");
        }
        Ok(())
    })
}

#[test]
fn values_and_parameters_cross_the_database_as_python_sends_them() -> Result<()> {
    with_fixture(async |pool| {
        let rows = async |sql: &str, params: &[Value]| -> Result<Value> {
            let mut answer = query_readonly(pool, sql, params, None).await?;
            assert_eq!(answer["success"], json!(true), "{sql}: {answer}");
            Ok(answer["rows"].take())
        };
        assert_eq!(
            rows(
                "SELECT 1.50::numeric AS price, 'ab'::char(4) AS padded, NULL::text AS missing,
                        '{\"b\": 1, \"a\": [2]}'::jsonb AS document, '\"plain\"'::jsonb AS scalar,
                        ARRAY[1, 2] AS numbers, true AS flag, 0.5::float8 AS half,
                        '2024-01-01 00:00:00.12+00'::timestamptz AS at",
                &[],
            )
            .await?,
            json!([{
                "price": "1.50",
                "padded": "ab  ",
                "missing": null,
                "document": "{\"a\":[2],\"b\":1}",
                "scalar": "plain",
                "numbers": "[1,2]",
                "flag": true,
                "half": 0.5,
                "at": "2024-01-01 00:00:00.120000+00:00",
            }])
        );
        assert_eq!(
            rows(
                "SELECT %s::int AS n, %s::text AS t, %s::bool AS b, %s::float8 AS f,
                        %s::text AS missing, 2 = ANY(%s) AS found, 5 %% 3 AS rest",
                &[
                    json!(7),
                    json!("it's"),
                    json!(false),
                    json!(1.25),
                    json!(null),
                    json!([1, 2])
                ],
            )
            .await?,
            json!([{
                "n": 7, "t": "it's", "b": false, "f": 1.25, "missing": null, "found": true, "rest": 2,
            }])
        );
        assert_eq!(
            rows("SELECT 1 AS a, 2 AS b, 3 AS a", &[]).await?,
            json!([{"a": 3, "b": 2}])
        );
        assert_eq!(
            rows("SELECT FROM generate_series(1, 2) AS s(n)", &[]).await?,
            json!([{}, {}])
        );
        Ok(())
    })
}
