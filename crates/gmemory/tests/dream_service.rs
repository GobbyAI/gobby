use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use gobby_core::{
    family::{ConfigEpoch, FamilyContext},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::dream::{
    Admission, DreamPlanner, DreamPlannerRequest, DreamRunRequest, DreamServiceConfig, DreamStore,
    DreamSweepConfig, MemoryDreamService, RunEnding,
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x64571513_169e_4129_b3ca_921d81326528);
const FOREIGN_PROJECT: Uuid = Uuid::from_u128(0x64571513_169e_4129_b3ca_921d81426528);

const FIXTURE: &str = r#"
INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
VALUES ('dream-service-fixture', 1, 'fixture');
INSERT INTO projects (id, name) VALUES
  ('64571513-169e-4129-b3ca-921d81326528', 'dream service alpha'),
  ('64571513-169e-4129-b3ca-921d81426528', 'dream service beta');
INSERT INTO memories (id, project_id, content, created_at, updated_at, tags)
VALUES
  ('2fe107bc-cffe-41e7-95f9-3ebf4bd26528','64571513-169e-4129-b3ca-921d81326528',
   'alpha first', '2025-01-01 00:00:00+00', '2025-01-01 00:00:00+00', '[]'),
  ('2fe107bc-cffe-41e7-95f9-3ebf4be26528','64571513-169e-4129-b3ca-921d81326528',
   'alpha second', '2025-01-02 00:00:00+00', '2025-01-02 00:00:00+00', '[]'),
  ('2fe107bc-cffe-41e7-95f9-3ebf4bf26528','64571513-169e-4129-b3ca-921d81426528',
   'beta first', '2025-01-01 00:00:00+00', '2025-01-01 00:00:00+00', '[]'),
  ('2fe107bc-cffe-41e7-95f9-3ebf4ba26528','64571513-169e-4129-b3ca-921d81426528',
   'beta second', '2025-01-02 00:00:00+00', '2025-01-02 00:00:00+00', '[]');
INSERT INTO prompts (id, name, content, variables, scope) VALUES
  (gen_random_uuid(), 'fixture/dream-service', '{{ candidates }}', '{}', 'global');
"#;

async fn setup() -> (RunDatabase, Arc<Pool>) {
    setup_with_extra_sql("").await
}

async fn setup_with_extra_sql(extra_sql: &'static str) -> (RunDatabase, Arc<Pool>) {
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
        .expect("clone migrated database");
        let mut connection =
            connect_readwrite_without_grant(db.url()).expect("open private database");
        connection
            .batch_execute(FIXTURE)
            .expect("seed dream service fixture");
        if !extra_sql.is_empty() {
            connection
                .batch_execute(extra_sql)
                .expect("install fixture SQL");
        }
        db
    })
    .await
    .expect("prepare dream service database");
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-memory-dream-service-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build private pool")
    .with_fence(WriteFence::new("dream-service-fixture", 1));
    (db, Arc::new(pool))
}

#[derive(Clone, Default)]
struct Planner(Arc<Mutex<Vec<Value>>>);

impl DreamPlanner for Planner {
    async fn generate(&self, request: DreamPlannerRequest) -> Result<Value, String> {
        let candidates: Vec<Value> =
            serde_json::from_str(&request.prompt).map_err(|error| error.to_string())?;
        let mut seen = self.0.lock().expect("lock seen candidates");
        seen.extend(
            candidates
                .iter()
                .map(|candidate| candidate["content"].clone()),
        );
        Ok(json!({
            "summary": "fixture narrative",
            "actions": candidates.iter().map(|candidate| json!({
                "memory_id": candidate["id"],
                "action": "keep",
                "confidence": 0.9,
                "reason": "fixture evidence"
            })).collect::<Vec<_>>()
        }))
    }
}

#[tokio::test]
async fn nightly_config_uses_the_protected_runtime_budget() {
    let (_db, pool) = setup().await;
    let config = DreamServiceConfig {
        sweep: DreamSweepConfig {
            max_runtime: Some(Duration::from_secs(123)),
            work_unit_timeout: Duration::from_secs(17),
            ..DreamSweepConfig::default()
        },
        ..DreamServiceConfig::default()
    };
    let service = Arc::new(MemoryDreamService::new(
        Arc::clone(&pool),
        Planner::default(),
        config,
    ));
    assert_eq!(
        service.nightly_action_config().unwrap(),
        json!({
            "handler": "memory.dream", "restart_protected": true, "timeout_seconds": 440.0,
        })
    );
    let defaults = Arc::new(MemoryDreamService::new(
        pool,
        Planner::default(),
        DreamServiceConfig::default(),
    ));
    assert_eq!(
        defaults.nightly_action_config().unwrap()["timeout_seconds"],
        16_200.0
    );
}

#[tokio::test]
async fn nightly_runs_inline_and_reports_durable_scope_results() {
    let (_db, pool) = setup().await;
    let planner = Planner::default();
    let context = FamilyContext::unconfigured();
    publish_nightly_fixture_config(&context, json!({})).await;
    let service = Arc::new(
        MemoryDreamService::new(
            Arc::clone(&pool),
            planner.clone(),
            DreamServiceConfig::default(),
        )
        .with_context(context),
    );
    let output = service
        .run_nightly()
        .await
        .expect("complete the nightly aggregate inline");
    assert!(
        output.starts_with("memory dream: 2 target(s), "),
        "{output}"
    );
    assert!(output.contains(&format!("\n{PROJECT} (completed): fixture narrative")));
    assert!(output.contains(&format!(
        "\n{FOREIGN_PROJECT} (completed): fixture narrative"
    )));
    assert_eq!(planner.0.lock().unwrap().len(), 4);
    let db = pool.get().await.expect("connect to the fixture database");
    let (count, status, preview): (i64, Option<String>, Option<bool>) = {
        let row = db.query_one(
            "SELECT count(*), max(status), bool_or(dry_run) FROM memory_dream_runs WHERE options->>'aggregate' = 'true'",
            &[],
        ).await.expect("read durable aggregate runs");
        (row.get(0), row.get(1), row.get(2))
    };
    assert_eq!(
        (count, status.as_deref(), preview),
        (1, Some("completed"), Some(false))
    );
}

async fn publish_nightly_fixture_config(context: &FamilyContext, mut values: Value) {
    values["memory.dream.prompt_path"] = json!("fixture/dream-service");
    values["memory.dream.related_evidence_enabled"] = json!(false);
    values["memory.dream.reconcile_after_apply"] = json!(false);
    let epoch = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values.as_object().expect("fixture config object").clone()),
    };
    assert!(
        context
            .config_publisher()
            .reload(|| async { Ok::<_, ()>(epoch) })
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn nightly_dream_skips_without_an_active_epoch() {
    assert!(nightly_config_skip_message(None).await.contains("config"));
}

#[tokio::test]
async fn nightly_dream_skips_a_malformed_delete_confidence() {
    let message = nightly_config_skip_message(Some(
        json!({"memory.dream.min_delete_confidence": "malformed"}),
    ))
    .await;
    assert!(message.contains("config"));
}

async fn nightly_config_skip_message(values: Option<Value>) -> String {
    let (_db, pool) = setup().await;
    let planner = Planner::default();
    let context = FamilyContext::unconfigured();
    if let Some(values) = values {
        publish_nightly_fixture_config(&context, values).await;
    }
    let service = Arc::new(
        MemoryDreamService::new(
            Arc::clone(&pool),
            planner.clone(),
            DreamServiceConfig::default(),
        )
        .with_context(context),
    );
    let snapshot = async || {
        let db = pool.get().await.expect("connect to the fixture database");
        let row = db
            .query_one(
                "SELECT (SELECT count(*) FROM memory_dream_runs),
                    (SELECT jsonb_agg(to_jsonb(m) ORDER BY id)::text FROM memories m)",
                &[],
            )
            .await
            .expect("read dream fixture state");
        (row.get::<_, i64>(0), row.get::<_, String>(1))
    };
    let before = snapshot().await;
    let result = service.run_nightly().await;
    assert!(
        snapshot().await == before,
        "skipped dream changed the durable state"
    );
    assert!(
        planner.0.lock().unwrap().is_empty(),
        "skipped dream invoked the planner"
    );
    result
        .expect("configuration unavailability skips the scheduled pass")
        .to_ascii_lowercase()
}

#[tokio::test]
async fn nightly_coalesces_or_skips_an_active_run() {
    let (_db, pool) = setup().await;
    let store = DreamStore::new(Arc::clone(&pool));
    let service = Arc::new(MemoryDreamService::new(
        pool,
        Planner::default(),
        DreamServiceConfig::default(),
    ));
    let admitted = service
        .admit_all_due_projects(&DreamRunRequest::default())
        .await
        .unwrap();
    let Admission::Admitted(run_id) = admitted else {
        panic!("isolated fixture must admit the first aggregate");
    };
    assert_eq!(
        service.run_nightly().await.unwrap(),
        format!("memory dream coalesced onto active run {run_id}")
    );
    assert_eq!(
        service.status(run_id).await.unwrap().unwrap().status,
        "running"
    );
    store
        .finish_run(run_id, RunEnding::Completed, &json!({}), None)
        .await
        .expect("release first admission");
    let admitted = service
        .admit(&DreamRunRequest {
            project_id: Some(PROJECT),
            dry_run: true,
            ..DreamRunRequest::default()
        })
        .await
        .unwrap();
    let Admission::Admitted(run_id) = admitted else {
        panic!("isolated fixture must admit the incompatible run");
    };
    assert_eq!(
        service.run_nightly().await.unwrap(),
        format!("memory dream skipped: active run {run_id}")
    );
    assert_eq!(
        service.status(run_id).await.unwrap().unwrap().status,
        "running"
    );
}

#[tokio::test]
async fn nightly_reports_partial_windows_and_failed_sweeps() {
    let (_db, pool) = setup().await;
    let partial = Arc::new(MemoryDreamService::new(
        Arc::clone(&pool),
        Planner::default(),
        DreamServiceConfig {
            sweep: DreamSweepConfig {
                max_runtime: Some(Duration::ZERO),
                ..DreamSweepConfig::default()
            },
            ..DreamServiceConfig::default()
        },
    ));
    assert_eq!(
        partial.run_nightly().await.unwrap(),
        "memory dream: 0 target(s), 0 mutation(s) total, stopped: window_exhausted; 0 noops, 0 skipped, 0 errors"
    );
    let failed = Arc::new(MemoryDreamService::new(
        pool,
        Planner::default(),
        DreamServiceConfig {
            sweep: DreamSweepConfig {
                prompt_path: "fixture/missing-nightly-prompt".into(),
                related_evidence_enabled: false,
                ..DreamSweepConfig::default()
            },
            ..DreamServiceConfig::default()
        },
    ));
    let error = failed
        .run_nightly()
        .await
        .expect_err("all scope errors fail the nightly job");
    assert!(error.to_string().contains("2 failed"), "{error}");
    assert!(
        error.to_string().contains("Error: dream planner failed"),
        "{error}"
    );
}

#[tokio::test]
async fn service_admits_the_effective_scope() {
    let (_db, pool) = setup().await;
    let service = Arc::new(MemoryDreamService::new(
        pool,
        Planner::default(),
        DreamServiceConfig::default(),
    ));
    let request = DreamRunRequest {
        project_id: Some(PROJECT),
        ..DreamRunRequest::default()
    };
    let Admission::Admitted(id) = service.admit(&request).await.expect("admit project run") else {
        panic!("expected new admission")
    };
    let run = service
        .status(id)
        .await
        .expect("read project run")
        .expect("run exists");
    assert_eq!(
        run.options["include_global"], true,
        "persist the effective project scope"
    );
    assert!(matches!(
        service.admit(&request).await.expect("repeat admission"),
        Admission::Coalesced(active) if active.run_id == id
    ));
}

#[tokio::test]
async fn aggregate_interleaves_due_scopes() {
    let (_db, pool) = setup().await;
    let planner = Planner::default();
    let config = DreamServiceConfig {
        sweep: DreamSweepConfig {
            prompt_path: "fixture/dream-service".into(),
            batch_size: 1,
            related_evidence_enabled: false,
            reconcile_after_apply: false,
            ..DreamSweepConfig::default()
        },
        ..DreamServiceConfig::default()
    };
    let service = Arc::new(MemoryDreamService::new(pool, planner.clone(), config));
    let aggregate = service
        .run_all_due_projects(&DreamRunRequest::default())
        .await
        .expect("run due project sweeps");
    assert_eq!(aggregate.status, "completed", "finish the aggregate run");
    assert_eq!(
        *planner.0.lock().expect("read planner order"),
        ["alpha first", "beta first", "alpha second", "beta second"].map(Value::from),
        "give each scope one unit per pass"
    );
    assert_eq!(
        aggregate.summary.expect("aggregate summary")["completed"],
        2
    );
}

#[tokio::test]
async fn reports_render_scope_results() {
    let (_db, pool) = setup().await;
    let store = DreamStore::new(Arc::clone(&pool));
    let earlier = store
        .start_child(Some(PROJECT), false, &json!({}))
        .await
        .expect("start earlier run");
    store
        .finish_run(
            earlier,
            RunEnding::Completed,
            &json!({"narrative": "Prior scope narrative", "noops": 2}),
            None,
        )
        .await
        .expect("complete earlier run");
    let foreign = store
        .start_child(Some(FOREIGN_PROJECT), false, &json!({}))
        .await
        .expect("start foreign run");
    store
        .finish_run(
            foreign,
            RunEnding::Completed,
            &json!({"narrative": "Foreign project narrative", "noops": 99}),
            None,
        )
        .await
        .expect("complete foreign run");
    let current = store
        .start_child(Some(PROJECT), false, &json!({}))
        .await
        .expect("start current run");
    store
        .finish_run(current, RunEnding::Completed, &json!({"noops": 3}), None)
        .await
        .expect("complete current run");
    let service = Arc::new(MemoryDreamService::new(
        pool,
        Planner::default(),
        DreamServiceConfig::default(),
    ));
    let report = service
        .render_report(current)
        .await
        .expect("render scope report");
    assert!(
        report.contains("Prior scope narrative"),
        "reuse earlier narrative for the scope"
    );
    assert!(report.contains("mutations: 0, noops: 5, skipped: 0, errors: 0"));
    assert!(report.contains(&format!("`{current}`: completed")));
    assert!(!report.contains("Foreign project narrative"));
}

#[tokio::test]
async fn project_preview_stores_a_bounded_plan_without_stamping_memories() {
    let (_db, pool) = setup().await;
    pool.get().await.expect("open fixture pool").execute(
        "INSERT INTO memories (id, project_id, is_global, content, created_at, updated_at, tags)\n         VALUES ($1, $2, true, 'global memory', '2025-01-03 00:00:00+00', '2025-01-03 00:00:00+00', '[]')",
        &[&Uuid::from_u128(0x2fe107bc_cffe_41e7_95f9_3ebf4bb26528), &FOREIGN_PROJECT],
    ).await.expect("seed a global candidate");
    let planner = Planner::default();
    let config = DreamServiceConfig {
        sweep: DreamSweepConfig {
            prompt_path: "fixture/dream-service".into(),
            dry_run_max_candidates: Some(1),
            related_evidence_enabled: false,
            ..DreamSweepConfig::default()
        },
        ..DreamServiceConfig::default()
    };
    let service = Arc::new(MemoryDreamService::new(
        Arc::clone(&pool),
        planner.clone(),
        config,
    ));
    let run = service
        .run(&DreamRunRequest {
            project_id: Some(PROJECT),
            dry_run: true,
            ..DreamRunRequest::default()
        })
        .await
        .expect("preview project dream");
    assert_eq!(run.status, "completed");
    let plan = run.plan.expect("stored preview plan");
    assert_eq!(plan["candidate_limit"], 1);
    assert_eq!(plan["candidates_truncated"], true);
    assert_eq!(
        plan["actions"].as_array().expect("preview actions").len(),
        1
    );
    assert_eq!(
        *planner.0.lock().expect("read preview candidates"),
        [Value::from("alpha first")]
    );
    let row = pool
        .get()
        .await
        .expect("open fixture pool")
        .query_one(
            "SELECT count(*) FROM memories WHERE project_id = $1 AND last_dreamed_at IS NOT NULL",
            &[&PROJECT],
        )
        .await
        .expect("count stamped memories");
    assert_eq!(row.get::<_, i64>(0), 0);

    let global = service
        .run(&DreamRunRequest {
            global_only: true,
            dry_run: true,
            ..DreamRunRequest::default()
        })
        .await
        .expect("preview global dream");
    assert_eq!(global.status, "completed");
    assert_eq!(
        *planner.0.lock().expect("read both previews"),
        ["alpha first", "global memory"].map(Value::from),
        "global-only preview must not select project candidates"
    );
}

#[tokio::test]
async fn interrupted_aggregate_resumes_the_same_child_and_keeps_its_counts() {
    assert_eq!(
        resumed_scope_work(false).await,
        ["alpha second", "beta first", "beta second"].map(Value::from)
    );
}

#[tokio::test]
async fn interrupted_aggregate_reopens_a_sealed_partial_child() {
    assert_eq!(
        resumed_scope_work(true).await,
        ["alpha second", "beta first", "beta second"].map(Value::from)
    );
}

#[tokio::test]
async fn report_metadata_failure_does_not_fail_the_aggregate() {
    let (_db, pool) = setup_with_extra_sql(
        r#"
        CREATE FUNCTION reject_dream_report_metadata() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF NEW.summary ? 'summary_file_error' THEN
                RAISE EXCEPTION 'fixture report metadata failure';
            END IF;
            RETURN NEW;
        END;
        $$;
        CREATE TRIGGER reject_dream_report_metadata BEFORE UPDATE ON memory_dream_runs
        FOR EACH ROW EXECUTE FUNCTION reject_dream_report_metadata();
    "#,
    )
    .await;
    let missing_root = std::env::temp_dir().join(Uuid::new_v4().to_string());
    let service = Arc::new(MemoryDreamService::new(
        Arc::clone(&pool),
        Planner::default(),
        DreamServiceConfig {
            sweep: DreamSweepConfig {
                prompt_path: "fixture/dream-service".into(),
                batch_size: 1,
                related_evidence_enabled: false,
                reconcile_after_apply: false,
                ..DreamSweepConfig::default()
            },
            report_roots: [(PROJECT, missing_root)].into(),
            ..DreamServiceConfig::default()
        },
    ));
    let result = service
        .run_all_due_projects(&DreamRunRequest::default())
        .await
        .expect("run aggregate despite a report failure");
    assert_eq!(result.status, "completed");
    let summary = result.summary.expect("read aggregate summary");
    assert_eq!(summary["completed"], 2);
    assert_eq!(summary["failed"], 0);
    let row = pool
        .get()
        .await
        .expect("open fixture pool")
        .query_one(
            "SELECT count(*) FROM memory_dream_runs WHERE status IN ('started', 'running')",
            &[],
        )
        .await
        .expect("count active runs");
    assert_eq!(row.get::<_, i64>(0), 0);
}

async fn resumed_scope_work(partial: bool) -> Vec<Value> {
    let (_db, pool) = setup().await;
    let planner = Planner::default();
    let service = Arc::new(MemoryDreamService::new(
        Arc::clone(&pool),
        planner.clone(),
        DreamServiceConfig {
            sweep: DreamSweepConfig {
                prompt_path: "fixture/dream-service".into(),
                batch_size: 1,
                related_evidence_enabled: false,
                reconcile_after_apply: false,
                ..DreamSweepConfig::default()
            },
            ..DreamServiceConfig::default()
        },
    ));
    let request = DreamRunRequest::default();
    let Admission::Admitted(parent) = service
        .admit_all_due_projects(&request)
        .await
        .expect("admit aggregate")
    else {
        panic!("expected a new aggregate run")
    };
    let store = DreamStore::new(Arc::clone(&pool));
    let child = store
        .start_child(
            Some(PROJECT),
            false,
            &json!({
                "project_id": PROJECT, "include_global": false, "aggregate_run_id": parent,
            }),
        )
        .await
        .expect("start original scoped run");
    store
        .save_checkpoint(
            child,
            &json!({
                "completed": 1, "batch_number": 1,
                "totals": {"candidates_reviewed": 1, "pages": 1, "noops": 1},
            }),
        )
        .await
        .expect("save completed child unit");
    store
        .save_checkpoint(
            parent,
            &json!({
                "pass_number": 1, "scope_runs": {(format!("project:{PROJECT}")): child},
            }),
        )
        .await
        .expect("save coordinator checkpoint");
    pool.get()
        .await
        .expect("open fixture pool")
        .execute(
            "UPDATE memories SET last_dreamed_at = now() WHERE project_id = $1 AND content = $2",
            &[&PROJECT, &"alpha first"],
        )
        .await
        .expect("record that the previous unit stamped the first memory");

    if partial {
        let sealed = store
            .finish_run(
                child,
                RunEnding::Partial,
                &json!({"candidates_reviewed": 1}),
                None,
            )
            .await
            .expect("seal partial child before a restart")
            .expect("child exists");
        assert_eq!(sealed.status, "partial");
    }

    let mut interrupted = service
        .reconcile_interrupted_dream_runs()
        .await
        .expect("reconcile interruption");
    interrupted.sort_unstable();
    let mut expected = vec![parent];
    if !partial {
        expected.push(child);
    }
    expected.sort_unstable();
    assert_eq!(interrupted, expected);
    let run = service
        .run_all_due_projects(&request)
        .await
        .expect("resume aggregate");
    assert_eq!(run.id, parent);
    assert_eq!(run.status, "completed");
    assert_eq!(
        run.summary.expect("aggregate totals")["candidates_reviewed"],
        4
    );
    let resumed = store
        .get(child)
        .await
        .expect("read resumed child")
        .expect("child exists");
    assert_eq!(resumed.status, "completed");
    assert_eq!(
        resumed.summary.expect("resumed child totals")["candidates_reviewed"],
        2
    );
    planner.0.lock().expect("read resumed work").clone()
}
