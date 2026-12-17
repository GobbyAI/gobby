use std::time::Duration;

use chrono::{TimeZone, Utc};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_pipelines::maintenance::prune_stale_compact_workflow_instances;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

#[test]
fn prunes_only_expired_compact_instances_beyond_the_cutoff() {
    let url = database_url_for_tests().expect("set DATABASE_URL to the isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None).unwrap();
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut db = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut db, "public")?.apply()?;
            Ok(())
        },
    )
    .unwrap();
    let mut db = connect_readwrite_without_grant(database.url()).unwrap();
    db.batch_execute(
        r#"
        INSERT INTO users (id, email, name, password_hash)
        VALUES ('ffe00000-0000-4000-8000-000000000001', 'prune@example.test', 'Synthetic', 'synthetic');
        INSERT INTO machines (id, hostname, owner_user_id)
        VALUES ('ffe00000-0000-4000-8000-000000000002', 'compact-prune',
                'ffe00000-0000-4000-8000-000000000001');
        INSERT INTO projects (id, name)
        VALUES ('ffe00000-0000-4000-8000-000000000003', 'compact-prune');

        WITH cases (name, status, source, seconds_from_cutoff, variables) AS (
            VALUES
                ('old-compact', 'expired', 'codex', -1, '{"handoff_source":"compact"}'::jsonb),
                ('null-marker', 'expired', 'codex', -1, '{"handoff_source":null}'::jsonb),
                ('boundary', 'expired', 'codex', 0, '{"handoff_source":"compact"}'::jsonb),
                ('fresh', 'expired', 'codex', 1, '{"handoff_source":"compact"}'::jsonb),
                ('active', 'active', 'codex', -1, '{"handoff_source":"compact"}'::jsonb),
                ('system', 'expired', 'system', -1, '{"handoff_source":"compact"}'::jsonb),
                ('unmarked', 'expired', 'codex', -1, '{"other_flag":true}'::jsonb),
                ('no-variables', 'expired', 'codex', -1, NULL)
        ), inserted AS (
            INSERT INTO sessions (id, external_id, status, source, machine_id, project_id, updated_at)
            SELECT gen_random_uuid(), name, status, source,
                   'ffe00000-0000-4000-8000-000000000002',
                   'ffe00000-0000-4000-8000-000000000003',
                   TIMESTAMPTZ '2026-01-01 12:00:00+00' + seconds_from_cutoff * INTERVAL '1 second'
            FROM cases
            RETURNING id, external_id
        ), seeded_variables AS (
            INSERT INTO session_variables (session_id, variables)
            SELECT id, variables
            FROM inserted JOIN cases ON cases.name = inserted.external_id
            WHERE variables IS NOT NULL
        )
        INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
        SELECT gen_random_uuid(), id, 'synthetic-agent', '{}' FROM inserted;
        "#,
    )
    .unwrap();

    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-workflow-maintenance-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let cutoff = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
    let prune = || {
        runtime
            .block_on(prune_stale_compact_workflow_instances(&pool, Some(cutoff)))
            .unwrap()
    };
    assert_eq!(prune(), 2);
    assert_eq!(prune(), 0);

    let remaining: Vec<String> = db
        .query(
            "SELECT s.external_id FROM agent_step_instances wi JOIN sessions s ON s.id = wi.session_id
             WHERE s.project_id = 'ffe00000-0000-4000-8000-000000000003' ORDER BY s.external_id",
            &[],
        )
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        remaining,
        [
            "active",
            "boundary",
            "fresh",
            "no-variables",
            "system",
            "unmarked"
        ]
    );
    let side_rows = db
        .query_one(
            "SELECT count(*), count(sv.session_id)
             FROM sessions s LEFT JOIN session_variables sv ON sv.session_id = s.id
             WHERE s.project_id = 'ffe00000-0000-4000-8000-000000000003'",
            &[],
        )
        .unwrap();
    assert_eq!(
        (side_rows.get::<_, i64>(0), side_rows.get::<_, i64>(1)),
        (8, 7)
    );

    db.batch_execute(
        "UPDATE sessions
         SET updated_at = NOW() - CASE external_id
             WHEN 'boundary' THEN INTERVAL '25 hours' ELSE INTERVAL '23 hours' END
         WHERE project_id = 'ffe00000-0000-4000-8000-000000000003'
           AND external_id IN ('boundary', 'fresh')",
    )
    .unwrap();
    assert_eq!(
        runtime
            .block_on(prune_stale_compact_workflow_instances(&pool, None))
            .unwrap(),
        1
    );
    let fresh_survives: bool = db
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM agent_step_instances wi JOIN sessions s ON s.id = wi.session_id
                 WHERE s.project_id = 'ffe00000-0000-4000-8000-000000000003'
                   AND s.external_id = 'fresh'
             )",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(fresh_survives);
}
