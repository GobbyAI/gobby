use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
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

const FIXTURE: &str = r#"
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
    let db = tokio::task::spawn_blocking(|| {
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
        connect_readwrite_without_grant(db.url())
            .expect("open private database")
            .batch_execute(FIXTURE)
            .expect("seed dream service fixture");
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
    .expect("build private pool");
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
async fn service_admits_the_effective_scope() {
    let (_db, pool) = setup().await;
    let service = MemoryDreamService::new(pool, Planner::default(), DreamServiceConfig::default());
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
    let service = MemoryDreamService::new(pool, planner.clone(), config);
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
    let current = store
        .start_child(Some(PROJECT), false, &json!({}))
        .await
        .expect("start current run");
    store
        .finish_run(current, RunEnding::Completed, &json!({"noops": 3}), None)
        .await
        .expect("complete current run");
    let service = MemoryDreamService::new(pool, Planner::default(), DreamServiceConfig::default());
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
}
