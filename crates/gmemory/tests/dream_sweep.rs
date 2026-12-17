use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::future::BoxFuture;
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_memory::dream::{
    DecisionDraft, DreamPlanner, DreamPlannerRequest, DreamScope, DreamStore, DreamStoreError,
    DreamSweep, DreamSweepConfig, DreamSweepError, DreamSweepMode, DreamSweepOptions,
    DreamVectorHits, DreamVectors, RunEnding,
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0xac71949f_7618_46fb_9735_a303aba26485);
const FIRST: Uuid = Uuid::from_u128(0xcc0e8c8d_1ea2_47c2_8af8_a303aba26485);
const SECOND: Uuid = Uuid::from_u128(0xcc0e8c8d_1ea2_47c2_8af8_a303abb26485);
const OUTSIDE: Uuid = Uuid::from_u128(0xcc0e8c8d_1ea2_47c2_8af8_a303abc26485);

const FIXTURE: &str = r#"
INSERT INTO projects (id, name) VALUES
  ('ac71949f-7618-46fb-9735-a303aba26485', 'dream sweep project'),
  ('ac71949f-7618-46fb-9735-a303abb26485', 'unrelated project');
INSERT INTO memories (id, project_id, content, created_at, updated_at, last_dreamed_at, tags)
VALUES
  ('cc0e8c8d-1ea2-47c2-8af8-a303aba26485','ac71949f-7618-46fb-9735-a303aba26485',
   'lithium xenon café memory', '2025-01-01 00:00:00+00', '2025-01-01 00:00:00+00', NULL, '[]'),
  ('cc0e8c8d-1ea2-47c2-8af8-a303abb26485','ac71949f-7618-46fb-9735-a303aba26485',
   'lithium xenon replacement', '2025-02-01 00:00:00+00', '2025-02-01 00:00:00+00', NULL, '[]'),
  ('cc0e8c8d-1ea2-47c2-8af8-a303abc26485','ac71949f-7618-46fb-9735-a303abb26485',
   'lithium xenon outside project', '2025-03-01 00:00:00+00', '2025-03-01 00:00:00+00', NULL, '[]'),
  ('cc0e8c8d-1ea2-47c2-8af8-a303abd26485','ac71949f-7618-46fb-9735-a303aba26485',
   'recently dreamed memory', '2025-01-01 00:00:00+00', '2025-01-01 00:00:00+00', now(), '[]'),
  ('cc0e8c8d-1ea2-47c2-8af8-a303abe26485','ac71949f-7618-46fb-9735-a303aba26485',
   'protected example', '2025-01-01 00:00:00+00', '2025-01-01 00:00:00+00', NULL, '["review-lesson"]');
INSERT INTO prompts (id, name, content, variables, scope) VALUES
  (gen_random_uuid(), 'fixture/dream', '{{ candidates }}', '{}', 'global'),
  (gen_random_uuid(), 'fixture/dream-undefined', '{{ unknown }}', '{}', 'global'),
  (gen_random_uuid(), 'fixture/dream-override', '{{ candidates }}', '{}', 'global');
INSERT INTO prompts (id, name, content, variables, scope, project_id) VALUES
  (gen_random_uuid(), 'fixture/dream-override', '{% for item in candidates %}{{ item }}{% endfor %}',
   '{}', 'project', 'ac71949f-7618-46fb-9735-a303aba26485');
"#;

async fn setup() -> (RunDatabase, DreamStore) {
    setup_with_seed("").await
}

async fn setup_with_seed(extra: &'static str) -> (RunDatabase, DreamStore) {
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
            .expect("seed candidate and prompt fixtures");
        connection
            .batch_execute(extra)
            .expect("seed case-specific fixture");
        db
    })
    .await
    .expect("prepare dream sweep database");
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-memory-dream-sweep-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build private pool");
    (db, DreamStore::new(Arc::new(pool)))
}

#[derive(Default)]
struct Planner {
    requests: Mutex<Vec<DreamPlannerRequest>>,
}

impl Planner {
    fn take(&self) -> Vec<DreamPlannerRequest> {
        std::mem::take(&mut self.requests.lock().expect("lock planner requests"))
    }
}

impl DreamPlanner for Planner {
    async fn generate(&self, request: DreamPlannerRequest) -> Result<Value, String> {
        let candidates: Vec<Value> =
            serde_json::from_str(&request.prompt).map_err(|error| error.to_string())?;
        self.requests
            .lock()
            .expect("lock planner requests")
            .push(request);
        Ok(json!({
            "summary": "fixture narrative",
            "actions": candidates.iter().map(|candidate| json!({
                "memory_id": candidate["id"],
                "action": if candidate["id"] == json!(FIRST) { "delete" } else { "review" },
                "confidence": 0.8,
                "reason": "fixture evidence"
            })).collect::<Vec<_>>()
        }))
    }
}

struct OutOfPagePlanner;

impl DreamPlanner for OutOfPagePlanner {
    async fn generate(&self, _request: DreamPlannerRequest) -> Result<Value, String> {
        Ok(json!({"actions": [
            {"memory_id": OUTSIDE, "action": "delete", "confidence": 1.0},
            {"memory_id": SECOND, "action": "delete", "confidence": 1.0},
        ]}))
    }
}

struct CollisionPlanner;

impl DreamPlanner for CollisionPlanner {
    async fn generate(&self, request: DreamPlannerRequest) -> Result<Value, String> {
        let page: Vec<Value> =
            serde_json::from_str(&request.prompt).map_err(|error| error.to_string())?;
        let actions = if page.iter().any(|candidate| candidate["id"] == json!(FIRST)) {
            vec![
                json!({"memory_id": FIRST, "action": "refresh", "confidence": 1.0,
                "content": "lithium xenon replacement"}),
            ]
        } else {
            Vec::new()
        };
        Ok(json!({"actions": actions}))
    }
}

struct ReorderingPlanner {
    delegate: Planner,
    pool: Pool,
    moved: AtomicBool,
}

impl DreamPlanner for ReorderingPlanner {
    async fn generate(&self, request: DreamPlannerRequest) -> Result<Value, String> {
        if !self.moved.swap(true, Ordering::SeqCst) {
            self.pool
                .get()
                .await
                .map_err(|error| error.to_string())?
                .execute(
                    "UPDATE memories SET updated_at = '2024-01-01 00:00:00+00' WHERE id = $1",
                    &[&SECOND],
                )
                .await
                .map_err(|error| error.to_string())?;
        }
        self.delegate.generate(request).await
    }
}

#[derive(Default)]
struct Vectors {
    attempts: AtomicUsize,
}

impl DreamVectors for Vectors {
    fn search<'a>(
        &'a self,
        candidates: &'a [Uuid],
        _scope: DreamScope,
        _limit: usize,
    ) -> BoxFuture<'a, Result<Vec<DreamVectorHits>, String>> {
        Box::pin(async move {
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                return Err("first vector attempt exceeded its deadline".into());
            }
            Ok(candidates
                .iter()
                .map(|&candidate| DreamVectorHits {
                    candidate,
                    matches: vec![(OUTSIDE, 0.99), (SECOND, 0.9), (FIRST, 0.8)],
                })
                .collect())
        })
    }
}

fn options(mode: DreamSweepMode) -> DreamSweepOptions {
    DreamSweepOptions {
        scope: DreamScope::Project(PROJECT),
        mode,
        memory_type: None,
        skip_consolidation: false,
    }
}

fn config() -> DreamSweepConfig {
    DreamSweepConfig {
        prompt_path: "fixture/dream".into(),
        ..DreamSweepConfig::default()
    }
}

async fn child(store: &DreamStore, mode: DreamSweepMode) -> Uuid {
    store
        .start_child(
            Some(PROJECT),
            mode == DreamSweepMode::DryRun,
            &json!({"skip_consolidation": mode == DreamSweepMode::Inventory}),
        )
        .await
        .expect("start dream child")
}

#[tokio::test]
async fn sweep_rejects_a_scope_wider_than_the_admitted_run() {
    let (_db, store) = setup().await;
    let planner = Planner::default();
    let sweep = DreamSweep::new(&store, &planner);
    for (project, admitted, allowed, widened) in [
        (
            None,
            json!({"global_only": true}),
            DreamScope::Global,
            DreamScope::All,
        ),
        (
            Some(PROJECT),
            json!({"include_global": false}),
            DreamScope::Project(PROJECT),
            DreamScope::ProjectAndGlobal(PROJECT),
        ),
        (
            Some(PROJECT),
            json!({"include_global": null}),
            DreamScope::Project(PROJECT),
            DreamScope::ProjectAndGlobal(PROJECT),
        ),
    ] {
        let run = store
            .start_child(project, false, &admitted)
            .await
            .expect("start scoped run");
        let requested = DreamSweepOptions {
            scope: widened,
            ..options(DreamSweepMode::Apply)
        };
        assert!(
            matches!(
                sweep.begin(run, &requested, &config()).await,
                Err(gobby_memory::dream::DreamSweepError::InactiveRun)
            ),
            "refuse caller scope {:?} for admitted options {admitted}",
            widened
        );
        let allowed = DreamSweepOptions {
            scope: allowed,
            ..options(DreamSweepMode::Apply)
        };
        let configuration = config();
        sweep
            .begin(run, &allowed, &configuration)
            .await
            .expect("open the admitted scope");
    }
}

#[tokio::test]
async fn sweep_rejects_relaxed_admitted_filter_and_inventory_settings() {
    let (_db, store) = setup().await;
    let planner = Planner::default();
    let sweep = DreamSweep::new(&store, &planner);
    for admitted in [
        json!({"memory_type": "fact"}),
        json!({"skip_consolidation": true}),
    ] {
        let run = store
            .start_child(Some(PROJECT), false, &admitted)
            .await
            .expect("start constrained run");
        assert!(
            matches!(
                sweep
                    .begin(run, &options(DreamSweepMode::Apply), &config())
                    .await,
                Err(gobby_memory::dream::DreamSweepError::InactiveRun)
            ),
            "refuse relaxed caller options for {admitted}"
        );
    }
}

#[tokio::test]
async fn planning_matches_python() {
    let (_db, store) = setup().await;
    let planner = Planner::default();
    let run = child(&store, DreamSweepMode::DryRun).await;
    let result = DreamSweep::new(&store, &planner)
        .run(
            run,
            &options(DreamSweepMode::DryRun),
            &DreamSweepConfig {
                batch_max_chars: 1,
                max_tokens: Some(720),
                ..config()
            },
        )
        .await
        .expect("finish dry run");
    let calls = planner.take();
    assert_eq!(
        calls.len(),
        2,
        "each irreducible candidate is dispatched intact"
    );
    let candidates: Vec<Value> = calls
        .iter()
        .map(|call| {
            serde_json::from_str::<Vec<Value>>(&call.prompt)
                .expect("candidate prompt JSON")
                .into_iter()
                .next()
                .expect("one candidate in planner request")
        })
        .collect();
    assert_eq!(candidates[0]["id"], json!(FIRST));
    assert_eq!(candidates[0]["content"], "lithium xenon café memory");
    assert_eq!(candidates[1]["id"], json!(SECOND));
    assert_eq!(calls[0].profile, "memory.dream");
    assert_eq!(calls[0].max_tokens, Some(720));
    assert_eq!(calls[0].schema["type"], "object");
    assert_eq!(result.plan["actions"][0]["action"], "keep");
    assert_eq!(result.plan["actions"][1]["action"], "review");
    let record = store
        .get(run)
        .await
        .expect("read dry run")
        .expect("run exists");
    assert_eq!(record.plan, Some(result.plan));
    let page = store
        .decision_page(run, 0, 10)
        .await
        .expect("read dry-run decisions");
    let decisions = page["decisions"].as_array().expect("decision array");
    assert_eq!(decisions.len(), 2);
    assert!(decisions.iter().all(|decision| {
        decision["status"] == "planned"
            && decision["outcome"]["mutations"] == 0
            && decision["snapshot_id"].is_null()
    }));
}

#[tokio::test]
async fn related_evidence_matches_python() {
    let (_db, store) = setup().await;
    let planner = Planner::default();
    let vectors = Vectors::default();
    let run = child(&store, DreamSweepMode::DryRun).await;
    DreamSweep::new(&store, &planner)
        .with_vectors(&vectors)
        .run(
            run,
            &options(DreamSweepMode::DryRun),
            &DreamSweepConfig {
                dry_run_max_candidates: Some(1),
                evidence_channel_timeout: Duration::from_millis(250),
                evidence_phase_timeout: Duration::from_secs(5),
                evidence_retry_attempts: 2,
                ..config()
            },
        )
        .await
        .expect("collect bounded related evidence");
    assert_eq!(vectors.attempts.load(Ordering::SeqCst), 2);
    let calls = planner.take();
    let candidates: Vec<Value> = serde_json::from_str(&calls[0].prompt).expect("candidate prompt");
    let related = &candidates[0]["related_newer_memories"];
    assert_eq!(related.as_array().expect("related evidence").len(), 1);
    assert_eq!(related[0]["id"], json!(SECOND));
    assert_eq!(related[0]["matched_via"], "keyword+vector");
    assert_eq!(related[0]["newer_by_days"], 31.0);
}

#[tokio::test]
async fn sweep_orchestration_matches_python() {
    let (_db, store) = setup().await;
    let planner = Planner::default();
    let sweep = DreamSweep::new(&store, &planner);
    let inventory_run = child(&store, DreamSweepMode::Inventory).await;
    let inventory = sweep
        .run(
            inventory_run,
            &options(DreamSweepMode::Inventory),
            &config(),
        )
        .await
        .expect("finish inventory");
    assert_eq!(inventory.plan["candidate_ids"], json!([FIRST, SECOND]));
    assert!(planner.take().is_empty(), "inventory performs no planning");
    let run = child(&store, DreamSweepMode::Apply).await;
    let apply_options = options(DreamSweepMode::Apply);
    let apply_config = DreamSweepConfig {
        batch_size: 1,
        ..config()
    };
    let mut state = sweep
        .begin(run, &apply_options, &apply_config)
        .await
        .expect("open apply sweep");
    assert!(sweep.run_unit(&mut state).await.expect("apply first unit"));
    let record = store
        .get(run)
        .await
        .expect("read run after first unit")
        .expect("run exists");
    assert_eq!(
        record.checkpoint.expect("first unit checkpoint")["completed"],
        1
    );
    assert!(sweep.run_unit(&mut state).await.expect("apply second unit"));
    assert!(
        !sweep
            .run_unit(&mut state)
            .await
            .expect("observe drained scope")
    );
    let result = sweep
        .finalize_sweep(state)
        .await
        .expect("finish apply sweep");
    assert_eq!(result.summary["candidates_reviewed"], 2);
    assert_eq!(result.summary["pages"], 2);
    assert_eq!(result.summary["actions"], json!({"keep": 1, "review": 1}));
    let record = store.get(run).await.expect("read run").expect("run exists");
    let checkpoint = record.checkpoint.expect("sweep checkpoint");
    assert_eq!(checkpoint["completed"], 2);
    assert_eq!(checkpoint["stop_reason"], "drained");
    let expired_run = child(&store, DreamSweepMode::Apply).await;
    let expired = sweep
        .run(
            expired_run,
            &options(DreamSweepMode::Apply),
            &DreamSweepConfig {
                max_runtime: Some(Duration::ZERO),
                ..config()
            },
        )
        .await
        .expect("stop outside runtime window");
    assert_eq!(expired.summary["pages"], 0);
    let record = store
        .get(expired_run)
        .await
        .expect("read run")
        .expect("run exists");
    assert_eq!(
        record.checkpoint.expect("runtime checkpoint")["stop_reason"],
        "window_exhausted"
    );
}

#[tokio::test]
async fn terminal_run_rejects_new_decision_evidence() {
    let (_db, store) = setup().await;
    let run = child(&store, DreamSweepMode::Apply).await;
    store
        .finish_run(run, RunEnding::Completed, &json!({}), None)
        .await
        .expect("finish run")
        .expect("run exists");
    let decision = DecisionDraft {
        proposals: Vec::new(),
        effective_action: json!({"action": "keep"}),
        candidate: None,
    };
    let error = store
        .stage_decisions(run, &[decision])
        .await
        .expect_err("reject late staging");
    assert!(matches!(error, DreamStoreError::InactiveRun(id) if id == run));
}

#[tokio::test]
async fn proposals_outside_the_page_are_audit_only() {
    let (_db, store) = setup().await;
    let run = child(&store, DreamSweepMode::DryRun).await;
    let result = DreamSweep::new(&store, &OutOfPagePlanner)
        .run(
            run,
            &options(DreamSweepMode::DryRun),
            &DreamSweepConfig {
                dry_run_max_candidates: Some(1),
                ..config()
            },
        )
        .await
        .expect("preview out-of-page proposals");
    let actions = result.plan["actions"].as_array().expect("preview actions");
    assert_eq!(actions.len(), 3);
    assert!(actions.iter().all(|action| action["action"] == "keep"));
    assert_eq!(actions[0]["memory_id"], Value::Null);
    assert_eq!(actions[1]["memory_id"], Value::Null);
    assert_eq!(actions[2]["memory_id"], json!(FIRST));
    assert_eq!(result.summary["mutations"], 0);
}

#[tokio::test]
async fn dry_run_hydrates_the_original_order_after_a_timestamp_change() {
    let (db, store) = setup().await;
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-memory-dream-reorder-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build fixture reorder pool");
    let planner = ReorderingPlanner {
        delegate: Planner::default(),
        pool,
        moved: AtomicBool::new(false),
    };
    let run = child(&store, DreamSweepMode::DryRun).await;
    let result = DreamSweep::new(&store, &planner)
        .run(
            run,
            &options(DreamSweepMode::DryRun),
            &DreamSweepConfig {
                batch_size: 1,
                ..config()
            },
        )
        .await
        .expect("complete preview over frozen candidate IDs");
    assert_eq!(result.summary["pages"], 2);
    let actions = result.plan["actions"].as_array().expect("planned actions");
    let ids: Vec<_> = actions.iter().map(|action| &action["memory_id"]).collect();
    assert_eq!(ids, vec![&json!(FIRST), &json!(SECOND)]);
}

#[tokio::test]
async fn failed_refresh_advances_the_fenced_sweep_cursor() {
    let (_db, store) = setup().await;
    let sweep = DreamSweep::new(&store, &CollisionPlanner);
    let run = child(&store, DreamSweepMode::Apply).await;
    let result = sweep
        .run(
            run,
            &options(DreamSweepMode::Apply),
            &DreamSweepConfig {
                batch_size: 1,
                ..config()
            },
        )
        .await
        .expect("finish sweep after the duplicate refresh");
    assert_eq!(result.summary["errors"], 1);
    assert_eq!(result.summary["mutations"], 0);
    assert_eq!(result.summary["pages"], 2);
    let page = store
        .decision_page(run, 0, 10)
        .await
        .expect("read sweep decisions");
    assert_eq!(page["decisions"][0]["status"], "failed");
    assert_eq!(page["decisions"][1]["status"], "noop");
    let inventory = child(&store, DreamSweepMode::Inventory).await;
    let remaining = sweep
        .run(inventory, &options(DreamSweepMode::Inventory), &config())
        .await
        .expect("inventory after the sweep");
    assert_eq!(remaining.plan["candidate_ids"], json!([]));
}

#[tokio::test]
async fn dry_run_plan_keeps_all_actions_beyond_the_sample_cap() {
    let (_db, store) = setup_with_seed(
        "INSERT INTO memories (id, project_id, content)
         SELECT gen_random_uuid(), 'ac71949f-7618-46fb-9735-a303aba26485', 'bulk preview ' || n
         FROM generate_series(1, 51) AS series(n)",
    )
    .await;
    let planner = Planner::default();
    let run = child(&store, DreamSweepMode::DryRun).await;
    let result = DreamSweep::new(&store, &planner)
        .run(
            run,
            &options(DreamSweepMode::DryRun),
            &DreamSweepConfig {
                related_evidence_enabled: false,
                ..config()
            },
        )
        .await
        .expect("store complete dry-run plan");
    assert_eq!(
        result.plan["actions"]
            .as_array()
            .expect("complete actions")
            .len(),
        53
    );
    assert_eq!(
        result.plan["action_sample"]
            .as_array()
            .expect("bounded sample")
            .len(),
        50
    );
    let record = store
        .get(run)
        .await
        .expect("read dry-run plan")
        .expect("run exists");
    assert_eq!(record.plan, Some(result.plan));
}

#[tokio::test]
async fn prompt_errors_match_python_isolation() {
    let (_db, store) = setup().await;
    let planner = Planner::default();
    let sweep = DreamSweep::new(&store, &planner);
    for path in ["fixture/dream-undefined", "fixture/dream-override"] {
        let run = child(&store, DreamSweepMode::Apply).await;
        let result = sweep
            .run(
                run,
                &options(DreamSweepMode::Apply),
                &DreamSweepConfig {
                    prompt_path: path.into(),
                    ..config()
                },
            )
            .await;
        assert!(
            matches!(result, Err(DreamSweepError::Prompt(_))),
            "{path}: {result:?}"
        );
        assert!(
            planner.take().is_empty(),
            "invalid template cannot call the model"
        );
        let inventory_run = child(&store, DreamSweepMode::Inventory).await;
        let inventory = sweep
            .run(
                inventory_run,
                &options(DreamSweepMode::Inventory),
                &config(),
            )
            .await
            .expect("read post-error inventory");
        assert_eq!(inventory.plan["candidate_ids"], json!([FIRST, SECOND]));
    }

    let run = child(&store, DreamSweepMode::DryRun).await;
    let missing = sweep
        .run(
            run,
            &options(DreamSweepMode::DryRun),
            &DreamSweepConfig {
                prompt_path: "fixture/dream-missing".into(),
                batch_max_chars: 1,
                ..config()
            },
        )
        .await
        .expect_err("record missing templates as page errors");
    match missing {
        DreamSweepError::Planner(errors) => assert_eq!(errors.len(), 2),
        other => panic!("expected per-page planner errors: {other}"),
    }
    assert!(
        planner.take().is_empty(),
        "missing templates cannot call the model"
    );
}
