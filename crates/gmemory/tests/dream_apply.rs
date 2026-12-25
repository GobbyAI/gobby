use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings, TransactionError},
    schema::{SchemaRunner, schema_identity},
};
use gobby_memory::dream::{
    ActiveRun, Admission, DecisionDraft, DecisionStatus, DreamAction, DreamApplyError,
    DreamHiddenAction, DreamStore, DreamStoreError, PlannedAction, RunEnding,
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio_postgres::error::SqlState;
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

#[tokio::test]
async fn decision_batches_have_serial_ordinals_and_durable_outcomes() {
    let (_db, store) = setup("").await;
    let id = store
        .start_child(None, true, &json!({"dry_run":true}))
        .await
        .unwrap();
    let proposal = json!({"proposal":{"action":"promote"},"unit":91});
    let batch = [
        DecisionDraft {
            proposals: vec![proposal.clone()],
            effective_action: json!({"action":"promote"}),
            candidate: Some(json!({"is_global":true,"dream_due_version":4})),
        },
        DecisionDraft {
            proposals: vec![proposal.clone()],
            effective_action: json!({"action":"review"}),
            candidate: None,
        },
    ];
    let other = [DecisionDraft {
        proposals: vec![proposal],
        effective_action: json!({"action":"keep"}),
        candidate: None,
    }];
    let (first, second) = tokio::join!(
        store.stage_decisions(id, &batch),
        store.stage_decisions(id, &other),
    );
    let first = first.unwrap();
    assert_eq!(first.len(), 2);
    let second = second.unwrap();
    assert_eq!(second.len(), 1);

    let page = store.decision_page(id, 0, 2).await.unwrap();
    assert_eq!(page["run_id"], json!(id));
    assert_eq!(page["next_offset"], 2);
    assert_eq!(page["historical_rationale_missing"], false);
    let tail = store.decision_page(id, 2, 2).await.unwrap();
    assert!(tail["next_offset"].is_null());
    let rows: Vec<_> = page["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .chain(tail["decisions"].as_array().unwrap())
        .collect();
    assert_eq!(
        rows.iter()
            .map(|row| row["ordinal"].as_i64())
            .collect::<Vec<_>>(),
        vec![Some(1), Some(2), Some(3)]
    );
    let promoting = rows
        .iter()
        .find(|row| row["id"] == json!(first[0]))
        .unwrap();
    let reviewing = rows
        .iter()
        .find(|row| row["id"] == json!(first[1]))
        .unwrap();
    let other = rows
        .iter()
        .find(|row| row["id"] == json!(second[0]))
        .unwrap();
    assert_eq!(
        promoting["effective_action"],
        json!({"action":"keep","normalization":"already global"})
    );
    assert_eq!(promoting["candidate"]["dream_due_version"], 4);
    assert_eq!(
        promoting["proposals"][0]["unit"],
        reviewing["proposals"][0]["unit"]
    );
    assert_ne!(
        promoting["proposals"][0]["unit"],
        other["proposals"][0]["unit"]
    );
    assert_eq!(
        promoting["proposals"][0]["unit"],
        promoting["ordinal"].as_i64().unwrap() - 1
    );

    store
        .finish_decision(first[0], DecisionStatus::Applied, &json!({"mutations":1}))
        .await
        .unwrap();
    store
        .finish_decision(
            first[0],
            DecisionStatus::Failed,
            &json!({"error":"projection unavailable"}),
        )
        .await
        .unwrap();
    assert_eq!(
        store.decision_status(first[0]).await.unwrap(),
        json!({"status":"applied","outcome":{"mutations":1,"error":"projection unavailable"}}),
    );
}

#[tokio::test]
async fn historical_decision_pages_fall_back_to_snapshots() {
    let (_db, store) = setup(
        r#"INSERT INTO memory_dream_runs (id,status)
           VALUES ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404','completed');
           INSERT INTO memory_dream_snapshots (run_id,memory_id,action,applied) VALUES
           ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404','f2f67e2c-87e6-4a78-9dc4-dc0331826409','review',true),
           ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404','82286355-d7a2-4cbf-b79a-a12349626409','delete',true);"#,
    )
    .await;
    let page = store.decision_page(PORTED_RUN, 0, 1).await.unwrap();
    assert_eq!(page["historical_rationale_missing"], true);
    assert_eq!(page["decisions"], json!([]));
    assert_eq!(page["snapshots"][0]["action"], "review");
    assert_eq!(page["next_offset"], 1);
    let tail = store.decision_page(PORTED_RUN, 1, 1).await.unwrap();
    assert_eq!(tail["snapshots"][0]["action"], "delete");
    assert!(tail["next_offset"].is_null());
    for (offset, limit) in [(-1, 1), (0, 0), (0, 101)] {
        assert!(matches!(
            store.decision_page(PORTED_RUN, offset, limit).await,
            Err(DreamStoreError::InvalidDecisionPage)
        ));
    }
    assert!(
        matches!(store.decision_page(Uuid::nil(), 0, 1).await, Err(DreamStoreError::UnknownRun(id)) if id.is_nil())
    );
}

#[tokio::test]
async fn terminal_run_rollup_seals_pending_decisions() {
    let (_db, store) = setup(
        r#"INSERT INTO memory_dream_runs (id,status,summary,checkpoint)
           VALUES ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404','running',
                   '{"preserve":1,"shadow":"before","mutations":99}', '{"phase":"apply"}');
           INSERT INTO memory_dream_decisions (id,run_id,ordinal,proposals,effective_action,status,outcome) VALUES
           ('f2f67e2c-87e6-4a78-9dc4-dc0331826409','e0eb34c7-f8f6-48b0-99c4-2d6c67326404',1,
            '[{"unit":0,"proposal":{"action":"review"}}]','{"action":"review"}','applied','{"mutations":3}'),
           ('82286355-d7a2-4cbf-b79a-a12349626409','e0eb34c7-f8f6-48b0-99c4-2d6c67326404',2,
            '[{"unit":0,"proposal":{"action":"review"}}]','{"action":"keep"}','pending','{"diagnostic":true}');"#,
    )
    .await;
    let result = store
        .finish_run(
            PORTED_RUN,
            RunEnding::Partial,
            &json!({"shadow":"after","mutations":55}),
            Some("partial fixture"),
        )
        .await
        .unwrap();
    assert!(result.is_some(), "finish returns the sealed run");
    let run = result.unwrap();
    assert_eq!(run.status, "partial");
    assert_eq!(run.error.as_deref(), Some("partial fixture"));
    assert!(run.completed_at.is_some());
    assert_eq!(run.checkpoint, Some(json!({"phase":"apply"})));
    assert_eq!(
        run.summary,
        Some(json!({
            "preserve":1,"shadow":"after","mutations":3,"noops":0,"skipped":0,"errors":1,
            "decision_count":2,"effective_actions":{"keep":1,"review":1},
            "proposed_actions":{"review":1}
        }))
    );
    let page = store.decision_page(PORTED_RUN, 0, 2).await.unwrap();
    assert_eq!(page["decisions"][0]["status"], "applied");
    let pending = &page["decisions"][1];
    assert_eq!(pending["status"], "interrupted");
    assert_eq!(
        pending["outcome"],
        json!({
            "diagnostic":true,"error":"source run interrupted before a recorded outcome"
        })
    );
    assert!(pending["completed_at"].is_string());
}

#[tokio::test]
async fn failed_terminal_update_rolls_back_decision_sealing() {
    let (_db, store) = setup(
        r#"INSERT INTO memory_dream_runs (id,status,summary) VALUES
           ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404','running','{"original":true}');
           INSERT INTO memory_dream_decisions (id,run_id,ordinal,proposals,effective_action,status)
           VALUES ('82286355-d7a2-4cbf-b79a-a12349626409','e0eb34c7-f8f6-48b0-99c4-2d6c67326404',1,
                   '[]','{"action":"review"}','pending');
           CREATE FUNCTION refuse_terminal_update() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
               IF NEW.status = 'completed' THEN
                   RAISE check_violation;
               END IF;
               RETURN NEW;
           END
           $$;
           CREATE TRIGGER refuse_terminal_update BEFORE UPDATE ON memory_dream_runs
               FOR EACH ROW EXECUTE FUNCTION refuse_terminal_update();"#,
    )
    .await;
    let result = store
        .finish_run(
            PORTED_RUN,
            RunEnding::Completed,
            &json!({"updated":true}),
            None,
        )
        .await;
    assert!(
        matches!(result, Err(DreamStoreError::Transaction(TransactionError::Server(error)))
        if error.code() == Some(&SqlState::CHECK_VIOLATION))
    );
    let run = store.get(PORTED_RUN).await.unwrap().unwrap();
    assert_eq!(run.status, "running");
    assert_eq!(run.summary, Some(json!({"original":true})));
    assert!(run.completed_at.is_none());
    let page = store.decision_page(PORTED_RUN, 0, 1).await.unwrap();
    assert_eq!(page["decisions"][0]["status"], "pending");
    assert_eq!(page["decisions"][0]["outcome"], json!({}));
    assert!(page["decisions"][0]["completed_at"].is_null());
}

#[tokio::test]
async fn startup_recovery_marks_only_live_aggregate_for_restart() {
    let (_db, store) = setup("").await;
    let options = json!({"aggregate":true,"dry_run":false});
    let Admission::Admitted(aggregate) = store.admit(None, false, &options).await.unwrap() else {
        panic!("the aggregate must be admitted");
    };
    let child = store
        .start_child(Some(PROJECT), false, &json!({"project_id":PROJECT}))
        .await
        .unwrap();
    let checkpoint = json!({"phase":"apply","cursor":5});
    store.save_checkpoint(aggregate, &checkpoint).await.unwrap();
    let mut recovered = store.reconcile_interrupted_runs().await.unwrap();
    recovered.sort_unstable();
    let mut expected = vec![aggregate, child];
    expected.sort_unstable();
    assert_eq!(recovered, expected);
    assert!(store.reconcile_interrupted_runs().await.unwrap().is_empty());
    let parent = store.get(aggregate).await.unwrap().unwrap();
    let child = store.get(child).await.unwrap().unwrap();
    assert_eq!(parent.status, "interrupted");
    assert_eq!(child.status, "interrupted");
    assert_eq!(
        parent.error.as_deref(),
        Some("Interrupted: daemon restarted while the dream run was in progress")
    );
    assert_eq!(parent.completed_at, child.completed_at);
    assert_eq!(parent.options["_restart_resume_pending"], true);
    assert!(child.options.get("_restart_resume_pending").is_none());
    assert_eq!(parent.checkpoint, Some(checkpoint));
    assert_eq!(
        store.admit(None, false, &options).await.unwrap(),
        Admission::Resumed(aggregate)
    );
}

#[tokio::test]
async fn truth_digests_upsert_without_mixing_platform_and_project() {
    let (_db, store) = setup("").await;
    assert_eq!(store.truth_digest(Some(PROJECT)).await.unwrap(), None);
    store
        .set_truth_digest(Some(PROJECT), "project-first")
        .await
        .unwrap();
    assert_eq!(
        store.truth_digest(Some(PROJECT)).await.unwrap().as_deref(),
        Some("project-first")
    );
    store.set_truth_digest(None, "platform").await.unwrap();
    store
        .set_truth_digest(Some(PROJECT), "project-replaced")
        .await
        .unwrap();
    assert_eq!(
        store.truth_digest(Some(PROJECT)).await.unwrap().as_deref(),
        Some("project-replaced")
    );
    assert_eq!(
        store.truth_digest(None).await.unwrap().as_deref(),
        Some("platform")
    );
}

#[tokio::test]
async fn pruning_keeps_live_and_recent_runs_and_removes_aged_evidence() {
    let (db, store) = setup(
        r#"INSERT INTO memory_dream_runs (id,status,created_at) VALUES
          ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404','revert_forfeited', now() - interval '5 days'),
          ('babc5257-201e-4c52-8120-099fe1226409','running', now() - interval '5 days'),
          ('fd4cc2ec-c646-4273-8128-d76874026409','completed', now());
          INSERT INTO memory_dream_snapshots (run_id,memory_id,action) VALUES
          ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404','f2f67e2c-87e6-4a78-9dc4-dc0331826409','review');
          INSERT INTO memory_dream_decisions (id,run_id,ordinal,proposals,effective_action,status)
          VALUES ('82286355-d7a2-4cbf-b79a-a12349626409','e0eb34c7-f8f6-48b0-99c4-2d6c67326404',1,
                  '[]','{"action":"review"}','applied');"#,
    )
    .await;
    assert_eq!(store.prune_runs(2).await.unwrap(), 1);
    assert!(matches!(
        store.prune_runs(0).await,
        Err(DreamStoreError::InvalidRetention)
    ));
    assert!(store.get(PORTED_RUN).await.unwrap().is_none());
    assert!(
        store
            .get("babc5257-201e-4c52-8120-099fe1226409".parse().unwrap())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .get("fd4cc2ec-c646-4273-8128-d76874026409".parse().unwrap())
            .await
            .unwrap()
            .is_some()
    );
    drop(store);
    let counts = tokio::task::spawn_blocking(move || {
        let mut connection = connect_readwrite_without_grant(db.url()).expect("open private database");
        let row = connection.query_one(
            "SELECT (SELECT count(*) FROM memory_dream_snapshots), (SELECT count(*) FROM memory_dream_decisions)", &[],
        ).expect("read cascading tables");
        (row.get::<_, i64>(0), row.get::<_, i64>(1))
    }).await.unwrap();
    assert_eq!(counts, (0, 0));
}

async fn action_database() -> (RunDatabase, DreamStore) {
    setup(
        r#"INSERT INTO memory_dream_runs (id,status)
           VALUES ('e0eb34c7-f8f6-48b0-99c4-2d6c67326404','running');
           INSERT INTO memories (id, project_id, content, tags, updated_at, dream_due_version)
           SELECT ('79a27cc0-c08e-4bb0-b928-eb843426440' || n)::uuid,
                  'f6c23136-8858-42a1-9b18-36655bc26404',
                  'dream action fixture ' || n, '["original"]', '2025-01-01 00:00:00+00', 7
             FROM generate_series(1,5) AS n;
           INSERT INTO memory_crossrefs (source_id,target_id,similarity)
           VALUES ('79a27cc0-c08e-4bb0-b928-eb8434264401',
                   '79a27cc0-c08e-4bb0-b928-eb8434264402',0.5);
           INSERT INTO memory_dream_decisions (
               id,run_id,ordinal,proposals,effective_action,candidate,status
           )
           SELECT ('f02f16de-c5af-42b2-9049-cbb5eb26440' || n)::uuid,
                  'e0eb34c7-f8f6-48b0-99c4-2d6c67326404', n, '[]',
                  jsonb_build_object(
                      'action',v.action,'memory_id',m.id,'content',v.content,'tags',v.tags
                  ), to_jsonb(m), 'pending'
             FROM (VALUES (1,'keep',NULL,NULL), (2,'review',NULL,NULL), (3,'delete',NULL,NULL),
                          (4,'refresh','new dream content','["fresh"]'::jsonb),
                          (5,'promote',NULL,NULL)) AS v(n,action,content,tags)
             JOIN memories AS m ON m.id = ('79a27cc0-c08e-4bb0-b928-eb843426440' || n)::uuid;"#,
    )
    .await
}

fn applied_at() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_735_776_000)
}

fn planned(n: u128, action: DreamAction) -> PlannedAction {
    PlannedAction {
        memory_id: Uuid::from_u128(0x79a27cc0_c08e_4bb0_b928_eb8434264400 + n),
        project_id: PROJECT,
        is_global: false,
        updated_at: UNIX_EPOCH + Duration::from_secs(1_735_689_600),
        due_version: 7,
        action,
        decision_id: Some(Uuid::from_u128(0xf02f16de_c5af_42b2_9049_cbb5eb264400 + n)),
    }
}

async fn action_evidence(db: RunDatabase) -> Value {
    tokio::task::spawn_blocking(move || {
        let mut connection = connect_readwrite_without_grant(db.url()).expect("open private database");
        let row = connection.query_one(
            r#"SELECT jsonb_build_object(
                'memory', (SELECT jsonb_agg(to_jsonb(m) ORDER BY id) FROM memories AS m
                            WHERE id::text LIKE '79a27cc0-c08e-4bb0-b928-eb843426440%'),
                'snapshots', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY id), '[]')
                                FROM memory_dream_snapshots AS s
                                WHERE run_id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404'),
                'crossrefs', (SELECT COALESCE(jsonb_agg(to_jsonb(c) ORDER BY source_id,target_id), '[]')
                               FROM memory_crossrefs AS c
                               WHERE source_id = '79a27cc0-c08e-4bb0-b928-eb8434264401'),
                'ledger', (SELECT COALESCE(jsonb_agg(jsonb_build_array(source_id,is_tombstone)
                                                          ORDER BY sequence), '[]')
                             FROM embedding_projection_changes
                            WHERE source_kind = 'memory' AND source_id LIKE '79a27cc0-c08e-4bb0-b928-eb843426440%')
            )::text"#, &[],
        ).expect("read dream action evidence");
        serde_json::from_str(row.get(0)).expect("decode dream evidence")
    })
    .await
    .expect("collect action evidence")
}

#[tokio::test]
async fn invalid_effective_plan_has_no_writes() {
    let (db, store) = action_database().await;
    let actions = [
        planned(3, DreamAction::Delete),
        planned(
            4,
            DreamAction::Refresh {
                content: "  ".into(),
                tags: None,
            },
        ),
    ];
    let result = store.apply_plan(PORTED_RUN, &actions, applied_at()).await;
    assert!(
        matches!(result, Err(DreamApplyError::InvalidPlan)),
        "{result:?}"
    );
    let decisions = store.decision_page(PORTED_RUN, 0, 5).await.unwrap();
    assert_eq!(decisions["decisions"][2]["status"], "pending");
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["snapshots"], json!([]));
    assert_eq!(evidence["ledger"], json!([]));
    assert!(evidence["memory"][2]["deleted_at"].is_null());
    assert!(evidence["memory"][2]["last_dreamed_at"].is_null());
}

#[tokio::test]
async fn all_actions_commit_snapshots_decisions_and_projection_ledger() {
    let (db, store) = action_database().await;
    let actions = [
        planned(1, DreamAction::Keep),
        planned(2, DreamAction::Review),
        planned(3, DreamAction::Delete),
        planned(
            4,
            DreamAction::Refresh {
                content: "  new dream content  ".into(),
                tags: Some(vec!["fresh".into()]),
            },
        ),
        planned(5, DreamAction::Promote),
    ];
    let results = store
        .apply_plan(PORTED_RUN, &actions, applied_at())
        .await
        .unwrap();
    assert_eq!(results.len(), 5, "one result per candidate");
    let replay = store
        .apply_plan(PORTED_RUN, &actions, applied_at())
        .await
        .unwrap();
    assert_eq!(replay.len(), 5);
    assert!(replay.iter().all(Option::is_none));
    let decisions = store.decision_page(PORTED_RUN, 0, 5).await.unwrap();
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["snapshots"].as_array().unwrap().len(), 5);
    for (index, name) in ["keep", "review", "delete", "refresh", "promote"]
        .into_iter()
        .enumerate()
    {
        let result = results[index].as_ref().expect("candidate matched");
        let snap = &evidence["snapshots"][index];
        let memory = &evidence["memory"][index];
        let decision = &decisions["decisions"][index];
        assert_eq!(snap["action"], name);
        assert_eq!(snap["applied"], true);
        assert_eq!(snap["before_data"], result.before);
        assert_eq!(snap["after_data"], result.after);
        assert_eq!(snap["id"], result.snapshot_id);
        assert_eq!(snap["memory_id"], memory["id"]);
        assert_eq!(
            snap["before_data"]["content"],
            format!("dream action fixture {}", index + 1)
        );
        assert!(!memory["last_dreamed_at"].is_null());
        assert_eq!(
            snap["after_data"]["last_dreamed_at"],
            memory["last_dreamed_at"]
        );
        assert_eq!(decision["snapshot_id"], result.snapshot_id);
        assert_eq!(
            decision["status"],
            if index == 0 { "noop" } else { "applied" }
        );
        assert_eq!(decision["outcome"]["mutations"], i32::from(index != 0));
    }
    let memory = &evidence["memory"];
    assert!(memory[0]["deleted_at"].is_null());
    let keep = &evidence["snapshots"][0];
    assert_eq!(
        keep["before_data"]["_crossrefs"][0]["target_id"],
        memory[1]["id"]
    );
    assert_eq!(
        keep["after_data"]["_crossrefs"],
        keep["before_data"]["_crossrefs"]
    );
    for (index, action) in [(1, "review"), (2, "delete")] {
        assert_eq!(memory[index]["dream_action"], action);
        assert_eq!(
            memory[index]["deleted_at"],
            memory[index]["last_dreamed_at"]
        );
    }
    assert_eq!(memory[3]["content"], "new dream content");
    assert_eq!(memory[3]["tags"], json!(["fresh"]));
    assert_eq!(memory[3]["vector_needs_reindex"], true);
    assert_eq!(memory[4]["is_global"], true);
    assert_eq!(memory[4]["vector_needs_reindex"], true);
    assert_eq!(
        evidence["ledger"],
        json!([
            [memory[1]["id"], true],
            [memory[2]["id"], true],
            [memory[3]["id"], false],
            [memory[4]["id"], false],
        ])
    );
}

#[tokio::test]
async fn stale_selected_row_only_records_a_skip() {
    let (db, store) = action_database().await;
    let db = tokio::task::spawn_blocking(move || {
        let mut connection =
            connect_readwrite_without_grant(db.url()).expect("open private database");
        connection
            .batch_execute(
                r#"INSERT INTO projects (id,name)
               VALUES ('0feb574e-a52d-4f60-b735-442cbd026440','moved dream fixture');
               UPDATE memories SET dream_due_version = 8
                WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264401';
               UPDATE memories SET updated_at = '2025-01-02 00:00:00+00'
                WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264402';
               UPDATE memories SET project_id = '0feb574e-a52d-4f60-b735-442cbd026440'
                WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264403';
               UPDATE memories SET is_global = true
                WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264404';"#,
            )
            .expect("change selected memory state");
        db
    })
    .await
    .unwrap();
    let actions = [
        planned(1, DreamAction::Keep),
        planned(2, DreamAction::Review),
        planned(3, DreamAction::Delete),
        planned(
            4,
            DreamAction::Refresh {
                content: "new dream content".into(),
                tags: Some(vec!["fresh".into()]),
            },
        ),
    ];
    let results = store
        .apply_plan(PORTED_RUN, &actions, applied_at())
        .await
        .unwrap();
    assert_eq!(results.len(), 4, "one skip result per stale candidate");
    assert!(results.iter().all(Option::is_none));
    let decisions = store.decision_page(PORTED_RUN, 0, 5).await.unwrap();
    for decision in &decisions["decisions"].as_array().unwrap()[..4] {
        assert_eq!(decision["status"], "skipped");
        assert!(decision["snapshot_id"].is_null());
        assert_eq!(
            decision["outcome"],
            json!({
                "reason":"selected memory changed or was deleted", "mutations":0
            })
        );
    }
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["snapshots"], json!([]));
    assert_eq!(evidence["ledger"], json!([]));
    assert!(
        evidence["memory"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["last_dreamed_at"].is_null() && row["deleted_at"].is_null())
    );
}

#[tokio::test]
async fn mismatched_decision_binding_cannot_mutate_or_leave_evidence() {
    let (db, store) = action_database().await;
    let mut wrong_memory = planned(1, DreamAction::Keep);
    wrong_memory.memory_id = planned(2, DreamAction::Review).memory_id;
    let mut wrong_fence = planned(3, DreamAction::Delete);
    wrong_fence.due_version += 1;
    let mismatches = [
        planned(1, DreamAction::Delete),
        wrong_memory,
        wrong_fence,
        planned(
            4,
            DreamAction::Refresh {
                content: "unapproved replacement".into(),
                tags: Some(vec!["fresh".into()]),
            },
        ),
        planned(
            4,
            DreamAction::Refresh {
                content: "new dream content".into(),
                tags: None,
            },
        ),
    ];
    for action in &mismatches {
        let result = store
            .apply_plan(PORTED_RUN, std::slice::from_ref(action), applied_at())
            .await;
        assert!(
            matches!(&result, Err(DreamApplyError::DecisionMismatch(id)) if Some(*id) == action.decision_id),
            "{result:?}"
        );
    }
    let decisions = store.decision_page(PORTED_RUN, 0, 5).await.unwrap();
    assert!(
        decisions["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["status"] == "pending" && row["snapshot_id"].is_null())
    );
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["snapshots"], json!([]));
    assert_eq!(evidence["ledger"], json!([]));
    assert!(
        evidence["memory"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["last_dreamed_at"].is_null() && row["deleted_at"].is_null())
    );
}

#[tokio::test]
async fn failed_decision_update_rolls_back_action_and_all_evidence() {
    let (db, store) = action_database().await;
    let db = tokio::task::spawn_blocking(move || {
        let mut connection = connect_readwrite_without_grant(db.url()).expect("open private database");
        connection.batch_execute(
            r#"CREATE FUNCTION refuse_applied_decision() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN RAISE check_violation; END $$;
               CREATE TRIGGER refuse_applied_decision BEFORE UPDATE ON memory_dream_decisions
               FOR EACH ROW WHEN (NEW.status = 'applied') EXECUTE FUNCTION refuse_applied_decision();"#,
        ).expect("install isolated failure trigger");
        db
    }).await.unwrap();
    let result = store
        .apply_plan(PORTED_RUN, &[planned(3, DreamAction::Delete)], applied_at())
        .await;
    assert!(
        matches!(
            &result, Err(DreamApplyError::Transaction(TransactionError::Server(error)))
                if error.code() == Some(&SqlState::CHECK_VIOLATION)
        ),
        "{result:?}"
    );
    let decisions = store.decision_page(PORTED_RUN, 0, 5).await.unwrap();
    assert_eq!(decisions["decisions"][2]["status"], "pending");
    assert!(decisions["decisions"][2]["snapshot_id"].is_null());
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["snapshots"], json!([]));
    assert_eq!(evidence["ledger"], json!([]));
    assert!(evidence["memory"][2]["deleted_at"].is_null());
    assert!(evidence["memory"][2]["last_dreamed_at"].is_null());
}

async fn change_fixture(db: RunDatabase, sql: &'static str) -> RunDatabase {
    tokio::task::spawn_blocking(move || {
        let mut connection =
            connect_readwrite_without_grant(db.url()).expect("open private database");
        connection
            .batch_execute(sql)
            .expect("change private dream fixture");
        db
    })
    .await
    .expect("finish private fixture change")
}

#[tokio::test]
async fn revert_matches_python() {
    let (db, store) = action_database().await;
    let actions = [
        planned(1, DreamAction::Keep),
        planned(2, DreamAction::Review),
        planned(3, DreamAction::Delete),
        planned(
            4,
            DreamAction::Refresh {
                content: "new dream content".into(),
                tags: Some(vec!["fresh".into()]),
            },
        ),
        planned(5, DreamAction::Promote),
    ];
    store
        .apply_plan(PORTED_RUN, &actions, applied_at())
        .await
        .unwrap();
    let db = change_fixture(db,
        r#"UPDATE memory_dream_runs SET status = 'completed'
            WHERE id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404';
           INSERT INTO memory_dream_snapshots (run_id,memory_id,action,before_data,after_data,applied)
           SELECT run_id,memory_id,action,after_data,
                  after_data || '{"content":"second dream change"}',true
             FROM memory_dream_snapshots
            WHERE run_id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404' AND action = 'refresh';
           UPDATE memories SET content = 'second dream change', rationale = 'later unrelated edit'
            WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264404';
           DELETE FROM memory_crossrefs WHERE source_id = '79a27cc0-c08e-4bb0-b928-eb8434264401';"#,
    ).await;

    let (result, again) = tokio::join!(
        store.revert_run(PORTED_RUN, applied_at()),
        store.revert_run(PORTED_RUN, applied_at()),
    );
    let result = result.unwrap();
    assert_eq!(result["success"], true, "revert reports success");
    assert_eq!(result["restored"], 6);
    assert_eq!(result["deleted_created_memories"], 0);
    assert_eq!(result["conflicts"], json!([]));
    assert_eq!(
        store.get(PORTED_RUN).await.unwrap().unwrap().status,
        "reverted"
    );
    assert_eq!(
        again.unwrap(),
        json!({"success":true,"run_id":PORTED_RUN,"already_reverted":true})
    );
    let evidence = action_evidence(db).await;
    let memory = evidence["memory"].as_array().unwrap();
    for row in memory {
        assert!(row["last_dreamed_at"].is_null());
        assert!(row["deleted_at"].is_null());
        assert!(row["dream_action"].is_null());
        assert_eq!(row["is_global"], false);
        assert_eq!(row["vector_needs_reindex"], true);
    }
    assert_eq!(memory[3]["content"], "dream action fixture 4");
    assert_eq!(memory[3]["tags"], json!(["original"]));
    assert_eq!(memory[3]["rationale"], "later unrelated edit");
    assert_eq!(memory[3]["dream_due_version"], 9);
    assert_eq!(evidence["crossrefs"][0]["target_id"], memory[1]["id"]);
    let ledger = evidence["ledger"].as_array().unwrap();
    assert_eq!(ledger.len(), 10);
    assert_eq!(
        &ledger[4..],
        json!([
            [memory[3]["id"], false],
            [memory[4]["id"], false],
            [memory[3]["id"], false],
            [memory[2]["id"], false],
            [memory[1]["id"], false],
            [memory[0]["id"], false],
        ])
        .as_array()
        .unwrap()
    );
}

/// Leaves every action memory as a finished projection pass does.
const PROJECTED: &str = r#"UPDATE memories SET graph_processed = TRUE, graph_attempts = 2,
           graph_status = 'completed', vector_needs_reindex = FALSE
     WHERE id::text LIKE '79a27cc0-c08e-4bb0-b928-eb843426440%'"#;

fn graph_queue(memory: &Value) -> Value {
    json!([
        memory["graph_processed"],
        memory["graph_attempts"],
        memory["graph_status"],
    ])
}

#[tokio::test]
async fn revert_queues_the_graph_for_memories_a_reconcile_dropped() {
    let (db, store) = action_database().await;
    let actions = [
        planned(1, DreamAction::Keep),
        planned(2, DreamAction::Review),
        planned(3, DreamAction::Delete),
        planned(
            4,
            DreamAction::Refresh {
                content: "new dream content".into(),
                tags: Some(vec!["fresh".into()]),
            },
        ),
        planned(5, DreamAction::Promote),
    ];
    store
        .apply_plan(PORTED_RUN, &actions, applied_at())
        .await
        .unwrap();
    let db = change_fixture(db, PROJECTED).await;
    let db = change_fixture(
        db,
        "UPDATE memory_dream_runs SET status = 'completed'
          WHERE id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404'",
    )
    .await;

    let result = store.revert_run(PORTED_RUN, applied_at()).await.unwrap();

    assert_eq!(result["restored"], 5, "every action is reverted");
    let evidence = action_evidence(db).await;
    let memories = evidence["memory"].as_array().unwrap();
    for memory in memories {
        assert!(memory["deleted_at"].is_null(), "visible again: {memory}");
        assert_eq!(memory["vector_needs_reindex"], true, "{memory}");
    }
    let pending = json!([false, 0, "pending"]);
    let completed = json!([true, 2, "completed"]);
    assert_eq!(
        memories.iter().map(graph_queue).collect::<Value>(),
        json!([completed, pending, pending, pending, completed]),
        "graph queue after keep, review, delete, refresh, promote"
    );
}

#[tokio::test]
async fn refresh_queues_the_graph_for_the_new_content() {
    let (db, store) = action_database().await;
    let db = change_fixture(db, PROJECTED).await;
    let actions = [
        planned(
            4,
            DreamAction::Refresh {
                content: "new dream content".into(),
                tags: Some(vec!["fresh".into()]),
            },
        ),
        planned(5, DreamAction::Promote),
    ];

    store
        .apply_plan(PORTED_RUN, &actions, applied_at())
        .await
        .unwrap();

    let evidence = action_evidence(db).await;
    let refreshed = &evidence["memory"][3];
    assert_eq!(refreshed["content"], "new dream content");
    assert_eq!(refreshed["vector_needs_reindex"], true);
    assert_eq!(graph_queue(refreshed), json!([false, 0, "pending"]));
    assert_eq!(
        graph_queue(&evidence["memory"][4]),
        json!([true, 2, "completed"]),
        "a promotion changes no content"
    );
}

#[tokio::test]
async fn stale_plan_and_revert_fences() {
    let (db, store) = action_database().await;
    let actions = [
        planned(1, DreamAction::Keep),
        planned(2, DreamAction::Review),
        planned(3, DreamAction::Delete),
    ];
    store
        .apply_plan(PORTED_RUN, &actions, applied_at())
        .await
        .unwrap();
    let db = change_fixture(
        db,
        r#"UPDATE memory_dream_runs SET status = 'completed'
            WHERE id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404';
           UPDATE memories SET dream_action = 'delete'
            WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264402';
           DELETE FROM memories WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264403';"#,
    )
    .await;
    let result = store.revert_run(PORTED_RUN, applied_at()).await.unwrap();
    assert_eq!(
        result["restored"], 1,
        "only the unchanged memory is restored"
    );
    assert_eq!(result["success"], true);
    assert_eq!(result["conflicts"].as_array().unwrap().len(), 1);
    assert_eq!(
        result["conflicts"][0]["memory_id"],
        json!(actions[1].memory_id)
    );
    assert_eq!(
        result["conflicts"][0]["reason"],
        "newer mutation owns action-restored columns"
    );
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["memory"].as_array().unwrap().len(), 4);
    assert_eq!(evidence["memory"][1]["dream_action"], "delete");
    assert_eq!(evidence["memory"][1]["dream_due_version"], 7);
    assert_eq!(evidence["memory"][0]["dream_due_version"], 8);
    assert_eq!(evidence["ledger"][2], json!([actions[0].memory_id, false]));
}

#[tokio::test]
async fn revert_records_snapshot_failure_and_preserves_forfeited_run() {
    let (db, store) = action_database().await;
    let actions = [
        planned(1, DreamAction::Keep),
        planned(2, DreamAction::Review),
        planned(3, DreamAction::Delete),
    ];
    store
        .apply_plan(PORTED_RUN, &actions, applied_at())
        .await
        .unwrap();
    let db = change_fixture(
        db,
        r#"UPDATE memory_dream_runs SET status = 'completed'
            WHERE id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404';
           INSERT INTO memory_dream_runs (id,status)
           VALUES ('dec743b5-020e-48e5-89d2-c1418c026451','revert_forfeited');
           UPDATE memory_dream_snapshots SET before_data = '[]'
            WHERE run_id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404' AND action = 'keep';
           CREATE FUNCTION refuse_revert_tombstone_change() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE check_violation; END $$;
           CREATE TRIGGER refuse_revert_tombstone_change BEFORE INSERT ON embedding_projection_changes
           FOR EACH ROW WHEN (NEW.source_id = '79a27cc0-c08e-4bb0-b928-eb8434264403')
           EXECUTE FUNCTION refuse_revert_tombstone_change();"#,
    )
    .await;
    let result = store.revert_run(PORTED_RUN, applied_at()).await.unwrap();
    assert_eq!(
        result["status"], "revert_failed",
        "partial failure is durable"
    );
    assert_eq!(result["success"], false);
    assert_eq!(result["restored"], 1);
    assert_eq!(result["errors"], 2);
    let run = store.get(PORTED_RUN).await.unwrap().unwrap();
    assert_eq!(run.status, "revert_failed");
    let summary = run.summary.expect("failure details saved");
    assert_eq!(summary["error_details"], result["error_details"]);
    assert!(summary["error_details"][0]["snapshot_id"].is_number());
    assert!(
        summary["error_details"][1]["error"]
            .as_str()
            .unwrap()
            .contains("lacks restorable row data")
    );
    let forfeited = "dec743b5-020e-48e5-89d2-c1418c026451".parse().unwrap();
    let refused = store.revert_run(forfeited, applied_at()).await.unwrap();
    assert_eq!(refused["success"], false);
    assert_eq!(refused["status"], "revert_forfeited");
    assert_eq!(
        store.get(forfeited).await.unwrap().unwrap().status,
        "revert_forfeited"
    );
    let missing = store.revert_run(Uuid::nil(), applied_at()).await.unwrap();
    assert_eq!(
        missing,
        json!({"success":false,"error":format!("Dream run not found: {}", Uuid::nil())})
    );
    let evidence = action_evidence(db).await;
    assert!(evidence["memory"][1]["deleted_at"].is_null());
    assert_eq!(evidence["memory"][2]["dream_action"], "delete");
    assert_eq!(evidence["memory"][2]["dream_due_version"], 7);
    assert_eq!(evidence["ledger"].as_array().unwrap().len(), 3);
}

async fn legacy_creation_fixture() -> (RunDatabase, DreamStore) {
    let (db, store) = action_database().await;
    let db = change_fixture(
        db,
        r#"UPDATE memory_dream_runs SET status = 'completed'
            WHERE id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404';
           INSERT INTO memory_dream_snapshots (run_id,memory_id,action,after_data,applied)
           SELECT 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404', id, 'keep', to_jsonb(m), true
             FROM memories AS m WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264401';"#,
    )
    .await;
    (db, store)
}

#[tokio::test]
async fn revert_deletes_unchanged_legacy_created_memory() {
    let (db, store) = legacy_creation_fixture().await;
    let id = planned(1, DreamAction::Keep).memory_id;
    let result = store.revert_run(PORTED_RUN, applied_at()).await.unwrap();
    assert_eq!(result["deleted_created_memories"], 1);
    assert_eq!(result["conflicts"], json!([]));
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["memory"].as_array().unwrap().len(), 4);
    assert_eq!(
        evidence["memory"][0]["id"],
        json!(planned(2, DreamAction::Keep).memory_id)
    );
    assert_eq!(evidence["ledger"], json!([[id, true]]));
    assert_eq!(evidence["crossrefs"], json!([]));
}

#[tokio::test]
async fn revert_preserves_legacy_created_memory_with_newer_edit() {
    let (db, store) = legacy_creation_fixture().await;
    let db = change_fixture(db,
        "UPDATE memories SET rationale = 'new attribution' WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264401';",
    ).await;
    let result = store.revert_run(PORTED_RUN, applied_at()).await.unwrap();
    assert_eq!(result["deleted_created_memories"], 0);
    assert_eq!(
        result["conflicts"][0]["memory_id"],
        json!(planned(1, DreamAction::Keep).memory_id)
    );
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["memory"][0]["rationale"], "new attribution");
    assert_eq!(evidence["ledger"], json!([]));
    assert_eq!(evidence["crossrefs"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn revert_refuses_active_and_resumable_runs() {
    let (db, store) = action_database().await;
    let active = store.revert_run(PORTED_RUN, applied_at()).await.unwrap();
    assert_eq!(active["success"], false);
    assert_eq!(active["status"], "running");
    let db = change_fixture(db,
        r#"UPDATE memory_dream_runs SET status = 'interrupted', options = '{"_restart_resume_pending":true}'
            WHERE id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404';"#,
    ).await;
    let resumable = store.revert_run(PORTED_RUN, applied_at()).await.unwrap();
    assert_eq!(resumable["success"], false);
    assert_eq!(resumable["status"], "interrupted");
    assert_eq!(resumable["error"], active["error"]);
    let run = store.get(PORTED_RUN).await.unwrap().unwrap();
    assert_eq!(run.status, "interrupted");
    assert_eq!(run.options["_restart_resume_pending"], true);
    let db = change_fixture(db,
        "UPDATE memory_dream_runs SET options = '{}' WHERE id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404';",
    ).await;
    let reverted = store.revert_run(PORTED_RUN, applied_at()).await.unwrap();
    assert_eq!(reverted["success"], true);
    assert_eq!(
        store.get(PORTED_RUN).await.unwrap().unwrap().status,
        "reverted"
    );
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["snapshots"], json!([]));
    assert_eq!(evidence["ledger"], json!([]));
}

#[tokio::test]
async fn completed_and_reverted_runs_cannot_accept_pending_actions() {
    let (db, store) = action_database().await;
    let db = change_fixture(db,
        "UPDATE memory_dream_runs SET status = 'started' WHERE id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404';",
    ).await;
    let result = store
        .apply_plan(PORTED_RUN, &[planned(1, DreamAction::Keep)], applied_at())
        .await
        .unwrap();
    assert!(
        result[0].is_some(),
        "a started run accepts selected actions"
    );
    let db = change_fixture(db,
        "UPDATE memory_dream_runs SET status = 'completed' WHERE id = 'e0eb34c7-f8f6-48b0-99c4-2d6c67326404';",
    ).await;
    let pending = [planned(2, DreamAction::Review)];
    let (reverted, applied) = tokio::join!(
        store.revert_run(PORTED_RUN, applied_at()),
        store.apply_plan(PORTED_RUN, &pending, applied_at()),
    );
    assert_eq!(reverted.unwrap()["restored"], 1);
    assert!(matches!(applied, Err(DreamApplyError::InactiveRun(id)) if id == PORTED_RUN));
    let retry = store.apply_plan(PORTED_RUN, &pending, applied_at()).await;
    assert!(matches!(retry, Err(DreamApplyError::InactiveRun(id)) if id == PORTED_RUN));
    let decisions = store.decision_page(PORTED_RUN, 0, 5).await.unwrap();
    assert_eq!(decisions["decisions"][1]["status"], "pending");
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["snapshots"].as_array().unwrap().len(), 1);
    assert!(evidence["memory"][1]["deleted_at"].is_null());
    assert_eq!(
        evidence["ledger"],
        json!([[planned(1, DreamAction::Keep).memory_id, false]])
    );
}

#[tokio::test]
async fn purge_refuses_nonpositive_windows_without_deleting_or_journaling() {
    let (db, store) = action_database().await;
    let db = change_fixture(
        db,
        "UPDATE memories SET deleted_at = '2024-12-31 00:00:00+00', dream_action = 'review'
            WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264401';
         UPDATE memories SET deleted_at = '2024-12-31 00:00:00+00', dream_action = 'delete'
            WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264402';",
    )
    .await;
    for action in [DreamHiddenAction::Delete, DreamHiddenAction::Review] {
        for days in [0, -1] {
            assert!(
                store
                    .purge_dream_hidden(action, days, applied_at())
                    .await
                    .is_err()
            );
        }
    }
    let evidence = action_evidence(db).await;
    assert_eq!(evidence["memory"].as_array().unwrap().len(), 5);
    assert_eq!(evidence["ledger"], json!([]));
}

#[tokio::test]
async fn purge_matches_python() {
    let (db, store) = action_database().await;
    let db = change_fixture(
        db,
        r#"UPDATE memories SET deleted_at = '2024-12-31 00:00:00+00', dream_action = 'review'
            WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264401';
           UPDATE memories SET deleted_at = '2025-01-01 00:00:00+00', dream_action = 'review'
            WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264402';
           UPDATE memories SET deleted_at = '2024-12-31 00:00:00+00', dream_action = 'delete'
            WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264403';
           UPDATE memories SET deleted_at = '2025-01-01 12:00:00+00', dream_action = 'delete'
            WHERE id = '79a27cc0-c08e-4bb0-b928-eb8434264404';"#,
    )
    .await;
    let reviewed = planned(1, DreamAction::Keep).memory_id;
    let deleted = planned(3, DreamAction::Keep).memory_id;
    let result = store
        .purge_dream_hidden(DreamHiddenAction::Review, 1, applied_at())
        .await
        .unwrap();
    assert_eq!(
        result,
        vec![reviewed],
        "purge review only beyond the cutoff"
    );
    let result = store
        .purge_dream_hidden(DreamHiddenAction::Delete, 1, applied_at())
        .await
        .unwrap();
    assert_eq!(result, vec![deleted]);
    let evidence = action_evidence(db).await;
    let survivors: Vec<_> = evidence["memory"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| &row["id"])
        .collect();
    assert_eq!(
        survivors,
        [2, 4, 5]
            .map(|n| json!(planned(n, DreamAction::Keep).memory_id))
            .iter()
            .collect::<Vec<_>>()
    );
    assert_eq!(evidence["crossrefs"], json!([]));
    assert_eq!(
        evidence["ledger"],
        json!([[reviewed, true], [deleted, true]])
    );
}

#[tokio::test]
async fn purge_rolls_back_rows_and_crossrefs_on_ledger_failure() {
    let (db, store) = action_database().await;
    let db = change_fixture(db,
        r#"UPDATE memories SET deleted_at = '2024-12-31 00:00:00+00', dream_action = 'delete'
            WHERE id IN ('79a27cc0-c08e-4bb0-b928-eb8434264401','79a27cc0-c08e-4bb0-b928-eb8434264402');
           CREATE FUNCTION refuse_purge_tombstone() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE check_violation; END $$;
           CREATE TRIGGER refuse_purge_tombstone BEFORE INSERT ON embedding_projection_changes
           FOR EACH ROW WHEN (NEW.source_id = '79a27cc0-c08e-4bb0-b928-eb8434264402')
           EXECUTE FUNCTION refuse_purge_tombstone();"#,
    ).await;
    let result = store
        .purge_dream_hidden(DreamHiddenAction::Delete, 1, applied_at())
        .await;
    assert!(
        result.is_err(),
        "ledger failure must refuse purge: {result:?}"
    );
    let evidence = action_evidence(db).await;
    let rows = evidence["memory"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0]["dream_action"], "delete");
    assert_eq!(rows[1]["dream_action"], "delete");
    assert_eq!(evidence["crossrefs"].as_array().unwrap().len(), 1);
    assert_eq!(evidence["ledger"], json!([]));
}
