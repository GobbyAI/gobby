use std::{sync::Arc, time::Duration};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_memory::dream::{ActiveRun, Admission, DreamStore, DreamStoreError};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::json;
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0xf6c23136_8858_42a1_9b18_36655bc26404);
const PORTED_RUN: Uuid = Uuid::from_u128(0xe0eb34c7_f8f6_48b0_99c4_2d6c67326404);

async fn setup(seed: &'static str) -> (RunDatabase, DreamStore) {
    let db = tokio::task::spawn_blocking(move || {
        let url = database_url_for_tests().expect("set isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("use isolated test hub");
        let identity = schema_identity();
        let db = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone migrated test database");
        let mut connection =
            connect_readwrite_without_grant(db.url()).expect("open private database");
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'dream fixture')",
                &[&PROJECT.to_string()],
            )
            .expect("seed project");
        connection.batch_execute(seed).expect("seed dream rows");
        db
    })
    .await
    .expect("prepare dream test database");
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-memory-dream-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build private pool");
    (db, DreamStore::new(Arc::new(pool)))
}

#[tokio::test]
async fn run_store_matches_python() {
    let (_db, store) = setup(
        r#"INSERT INTO memory_dream_runs
               (id, project_id, status, dry_run, options, plan, summary, checkpoint, error,
                started_at, completed_at, reverted_at, created_at, updated_at)
           VALUES ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404',
                   'f6c23136-8858-42a1-9b18-36655bc26404', 'interrupted', true,
                   '{"dry_run":true}', '{"actions":[]}', '{"seen":4}', '{"phase":"apply"}',
                   'interrupted fixture', '2026-01-01T00:00:01Z', '2026-01-01T00:00:02Z',
                   NULL, '2026-01-01T00:00:00Z', '2026-01-01T00:00:02Z')"#,
    )
    .await;
    let run = store.get(PORTED_RUN).await.unwrap();
    assert!(run.is_some(), "read the whole legacy run row");
    let run = run.unwrap();
    assert_eq!(run.id, PORTED_RUN);
    assert_eq!(run.project_id, Some(PROJECT));
    assert_eq!(run.status, "interrupted");
    assert!(run.dry_run);
    assert_eq!(run.options, json!({"dry_run":true}));
    assert_eq!(run.plan, Some(json!({"actions":[]})));
    assert_eq!(run.summary, Some(json!({"seen":4})));
    assert_eq!(run.checkpoint, Some(json!({"phase":"apply"})));
    assert_eq!(run.error.as_deref(), Some("interrupted fixture"));
    assert!(run.started_at > Some(run.created_at));
    assert_eq!(run.completed_at, Some(run.updated_at));
    assert_eq!(run.reverted_at, None);
    assert!(store.get(Uuid::nil()).await.unwrap().is_none());

    let checkpoint = json!({"phase":"plan","cursor":[4,"next"]});
    let updated = store
        .save_checkpoint(PORTED_RUN, &checkpoint)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.checkpoint, Some(checkpoint.clone()));
    assert_eq!(updated.status, run.status);
    assert_eq!(updated.options, run.options);
    assert_eq!(updated.plan, run.plan);
    assert_eq!(updated.summary, run.summary);
    assert_eq!(updated.error, run.error);
    assert!(updated.updated_at > run.updated_at);
    assert_eq!(
        store.get(PORTED_RUN).await.unwrap().unwrap().checkpoint,
        Some(checkpoint.clone()),
    );
    assert!(
        store
            .save_checkpoint(Uuid::nil(), &checkpoint)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn child_does_not_hold_admission_and_aggregate_coverage_matches_python() {
    let (_db, store) = setup("").await;
    let project = json!({"project_id":PROJECT,"dry_run":true});
    let aggregate = json!({"aggregate":true,"dry_run":true});
    let child = store
        .start_child(Some(PROJECT), true, &project)
        .await
        .unwrap();
    let holder = store.admit(None, true, &aggregate).await;
    assert!(
        matches!(holder, Ok(Admission::Admitted(_))),
        "started child leaves the slot open"
    );
    let Admission::Admitted(id) = holder.unwrap() else {
        unreachable!("asserted admission")
    };
    let child = store.get(child).await.unwrap().unwrap();
    assert_eq!(child.status, "started");
    assert_eq!(child.project_id, Some(PROJECT));
    assert_eq!(child.options, project);
    let holder = store.get(id).await.unwrap().unwrap();
    assert_eq!(holder.status, "running");
    assert_eq!(holder.options, aggregate);
    assert!(holder.started_at.is_some());

    let checkpoint = json!({"phase":"apply","cursor":2});
    store.save_checkpoint(id, &checkpoint).await.unwrap();
    let active = ActiveRun {
        run_id: id,
        scope: "all".into(),
        options: json!({
            "dry_run":true,"skip_consolidation":false,"memory_type":null,"project_id":null,
            "global_only":false,"include_global":null,"full_sweep":false
        }),
        phase: json!("apply"),
        checkpoint: Some(checkpoint),
    };
    assert_eq!(
        store.admit(Some(PROJECT), true, &project).await.unwrap(),
        Admission::Coalesced(active),
    );
    let narrowed = json!({"project_id":PROJECT,"dry_run":true,"include_global":false});
    let Admission::Conflict(conflict) = store.admit(Some(PROJECT), true, &narrowed).await.unwrap()
    else {
        panic!("excluding the global bucket must conflict");
    };
    assert_eq!(conflict.run_id, id);
    assert_eq!(conflict.phase, json!("apply"));
}

#[tokio::test]
async fn concurrent_admissions_share_one_runner() {
    let (_db, store) = setup("").await;
    let options = json!({"dry_run":false});
    let (left, right) = tokio::join!(
        store.admit(None, false, &options),
        store.admit(None, false, &options),
    );
    let (id, active) = match (left, right) {
        (Ok(Admission::Admitted(id)), Ok(Admission::Coalesced(active)))
        | (Ok(Admission::Coalesced(active)), Ok(Admission::Admitted(id))) => (id, active),
        other => panic!("expected one admitted run and one coalesced run, got {other:?}"),
    };
    assert_eq!(active.run_id, id);
    assert_eq!(active.phase, json!("running"));
    assert!(active.checkpoint.is_none());
}

#[tokio::test]
async fn repeated_unique_violations_stop_after_three_attempts() {
    let (db, store) = setup(
        r#"CREATE SEQUENCE inserted_runs MINVALUE 0 START WITH 0;
           GRANT USAGE ON SEQUENCE inserted_runs TO gobby_daemon_runtime;
           CREATE FUNCTION refuse_insert() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
               PERFORM nextval('inserted_runs');
               RAISE unique_violation USING CONSTRAINT = 'idx_memory_dream_runs_single_running';
           END
           $$;
           CREATE TRIGGER refuse_insert BEFORE INSERT ON memory_dream_runs
               FOR EACH ROW EXECUTE FUNCTION refuse_insert();"#,
    )
    .await;
    let result = store.admit(None, false, &json!({"dry_run":false})).await;
    assert!(matches!(result, Err(DreamStoreError::AdmissionRace)));
    drop(store);
    // PostgreSQL sequence increments survive the rejected insert transactions.
    let attempts: i64 = tokio::task::spawn_blocking(move || {
        let mut connection =
            connect_readwrite_without_grant(db.url()).expect("open private database");
        connection
            .query_opt(
                "SELECT last_value + 1 FROM inserted_runs WHERE is_called",
                &[],
            )
            .expect("read the attempt counter")
            .map_or(0, |row| row.get(0))
    })
    .await
    .unwrap();
    assert_eq!(attempts, 3);
}

#[tokio::test]
async fn matching_restart_pending_run_resumes_with_checkpoint() {
    let (_db, store) = setup(
        r#"INSERT INTO memory_dream_runs
               (id,status,dry_run,options,checkpoint,error,started_at,completed_at)
           VALUES ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404','interrupted',false,
                    '{"dry_run":false,"aggregate":true,"_restart_resume_pending":true}',
                    '{"phase":"apply","cursor":12}', 'interrupted fixture',
                    '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z')"#,
    )
    .await;
    let options = json!({"dry_run":false,"aggregate":true});
    let result = store.admit(None, false, &options).await;
    assert!(matches!(result, Ok(Admission::Resumed(id)) if id == PORTED_RUN));
    let run = store.get(PORTED_RUN).await.unwrap().unwrap();
    assert_eq!(run.status, "running");
    assert_eq!(run.options, options);
    assert_eq!(run.checkpoint, Some(json!({"phase":"apply","cursor":12})));
    assert!(run.error.is_none());
    assert!(run.completed_at.is_none());
}
