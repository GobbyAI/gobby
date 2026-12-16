use std::future::ready;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::route_family::BoxFut;
use gobby_sessions::step_instances::{ActiveStepInstance, StepMetadata, StepWorkflowMetadata};
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{DriverError, PassProject, RuleDriver};
use gobby_workflows::engine::lifecycle::{ActiveStepRead, HubActiveStepRead};
use gobby_workflows::engine::native_driver::{
    BlockAuditRow, ClaimMerge, DriverLifecycle, DriverStore, LifecycleContext,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::driver_cases::{Admission, Probe, ProbeStore, input, subject_with_store};
use super::lifecycle_fixtures::{ScriptedObservers, ScriptedPass, hook};
use super::lifecycle_rewrite::{Seams, object, subject};

#[path = "mod.rs"]
mod database_fixture;

const SESSION: Uuid = Uuid::from_u128(501);
const FIELDS: [&str; 4] = [
    "current_step",
    "current_step_status_message",
    "current_step_description",
    "current_step_idle",
];

type StepResult = Result<Option<ActiveStepInstance>, DriverError>;
type StepValues = [Value; 4];

struct StepReader {
    result: Mutex<Option<StepResult>>,
    calls: Mutex<Vec<(Uuid, Option<Value>)>>,
}

impl ActiveStepRead for StepReader {
    fn read<'a>(
        &'a self,
        session_id: Uuid,
        session_variables: Option<&'a Map<String, Value>>,
    ) -> BoxFut<'a, StepResult> {
        Box::pin(async move {
            let claim = session_variables.map(|vars| vars["assigned_task_id"].clone());
            self.calls.lock().unwrap().push((session_id, claim));
            self.result.lock().unwrap().take().unwrap()
        })
    }
}

fn instance(installed_name: Option<&str>) -> ActiveStepInstance {
    let workflow = |name: &str, status: &str, description: &str, idle| StepWorkflowMetadata {
        steps: vec![StepMetadata {
            name: name.into(),
            status_message: Some(status.into()),
            description: Some(description.into()),
            idle,
        }],
        exit_condition: None,
    };
    ActiveStepInstance {
        agent_name: "fixture-seat".into(),
        current_step: Some("working".into()),
        snapshot: workflow("working", "Stored snapshot", "Snapshot description", false),
        installed: installed_name
            .map(|name| workflow(name, "Installed status", "Installed description", true)),
    }
}

fn values(variables: &Map<String, Value>) -> StepValues {
    FIELDS.map(|name| variables.get(name).cloned().unwrap_or(Value::Null))
}

#[tokio::test]
async fn current_step_context_reaches_observers_and_rules_with_event_specific_reads() {
    let stored = [json!("stale"), json!("stale"), json!("stale"), json!(true)];
    let installed = [
        json!("working"),
        json!("Installed status"),
        json!("Installed description"),
        json!(true),
    ];
    let snapshot = [
        json!("working"),
        json!("Stored snapshot"),
        json!("Snapshot description"),
        json!(false),
    ];
    let removed = [
        json!("working"),
        json!(
            "The installed definition removed step 'working'. Tool access is restricted; handoff and memory access, plus end_agent_run with blockers, remain available. Coordinate recovery with the session's parent or operator."
        ),
        json!("The installed definition removed the active step."),
        json!(false),
    ];
    let unset = [json!(""), json!(""), json!(""), json!(false)];
    let claimed = Some(json!("fixture-claim"));
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (event, spawned, result, calls, expected_values) in [
        (
            HookEventType::Stop,
            true,
            Ok(Some(instance(Some("working")))),
            vec![(SESSION, claimed.clone())],
            Some(installed),
        ),
        (
            HookEventType::AfterTool,
            true,
            Ok(Some(instance(None))),
            vec![(SESSION, None)],
            Some(snapshot),
        ),
        (
            HookEventType::Stop,
            true,
            Ok(Some(instance(Some("replacement")))),
            vec![(SESSION, claimed.clone())],
            Some(removed),
        ),
        (
            HookEventType::Stop,
            true,
            Ok(None),
            vec![(SESSION, claimed.clone())],
            Some(unset),
        ),
        (
            HookEventType::Stop,
            true,
            Err(DriverError::InputUnavailable),
            vec![(SESSION, claimed.clone())],
            Some(stored.clone()),
        ),
        (
            HookEventType::Stop,
            true,
            Err(DriverError::DeadlineExceeded),
            vec![(SESSION, claimed)],
            None,
        ),
        (
            HookEventType::Stop,
            false,
            Ok(None),
            vec![],
            Some(stored.clone()),
        ),
    ] {
        let observers = Arc::new(ScriptedObservers::default());
        let reader = Arc::new(StepReader {
            result: Mutex::new(Some(result)),
            calls: Mutex::default(),
        });
        let lifecycle = subject(Seams {
            observers: observers.clone(),
            ..Seams::default()
        })
        .with_active_step_read(reader.clone());
        let event = hook(event);
        let mut variables =
            object(json!({"is_spawned_agent": spawned, "assigned_task_id": "fixture-claim"}));
        variables.extend(FIELDS.into_iter().map(str::to_owned).zip(stored.clone()));
        let mut pass = ScriptedPass::default();
        let outcome = lifecycle
            .run(
                LifecycleContext {
                    event: &event,
                    session_id: Some(SESSION),
                    project: PassProject::GlobalOnly,
                    tool_classes: &ToolClassPolicy::default(),
                    variables: &variables,
                    can_rewrite_input: false,
                    supports_model_context: false,
                    is_spawned_agent: spawned,
                    deadline: Instant::now() + Duration::from_secs(5),
                    base_merge_write: false,
                    base_merge_git_step: false,
                    config: Default::default(),
                },
                &mut pass,
            )
            .await;
        let persisted = outcome.map(|outcome| {
            variables.extend(outcome.eager_changes);
            values(&variables)
        });
        let observed = observers
            .reads()
            .first()
            .map(|read| values(&read.variables));
        let saw_pass = pass.reads.first().map(|read| values(&read.variables));
        actual.push((
            reader.calls.lock().unwrap().clone(),
            persisted,
            observed,
            saw_pass,
        ));
        // hooks.py snapshots the projected values before observers and rules run.
        // The projection alone must not become a persisted variable change.
        let expected_outcome = expected_values
            .as_ref()
            .map(|_| stored.clone())
            .ok_or(DriverError::DeadlineExceeded);
        expected.push((
            calls,
            expected_outcome,
            expected_values.clone(),
            expected_values,
        ));
    }
    assert_eq!(actual, expected);
}

#[test]
fn hub_active_step_reconciliation_returns_the_rewound_instance() {
    let Some(database) = database_fixture::migrated_database() else {
        return;
    };
    database_fixture::fixture_runtime().block_on(async {
        let pool = Arc::new(database_fixture::fixture_pool(database.url()));
        let snapshot = json!({"steps": [
            {"name": "bind", "on_mcp_success": [
                {"server": "gobby-tasks", "tool": "claim_task", "variable": "assigned_task_id"}
            ]},
            {"name": "work"}
        ]});
        let client = pool.get().await.unwrap();
        client.execute(
            "WITH fixture_user AS (
                 INSERT INTO users (id, email, name, password_hash)
                 VALUES (gen_random_uuid(), 'step-binding@example.test', 'Fixture', 'synthetic')
                 RETURNING id
             ), fixture_machine AS (
                 INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT gen_random_uuid(), 'fixture-step-binding', id FROM fixture_user
                 RETURNING id
             ), fixture_project AS (
                 INSERT INTO projects (id, name) VALUES (gen_random_uuid(), 'fixture-step-binding')
                 RETURNING id
             )
             INSERT INTO sessions (id, external_id, source, machine_id, project_id, seq_num)
             SELECT $1, 'fixture-step-binding', 'codex', fixture_machine.id, fixture_project.id, 1
             FROM fixture_machine CROSS JOIN fixture_project",
            &[&SESSION],
        ).await.unwrap();
        client.execute(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, current_step, snapshot_json)
             VALUES (gen_random_uuid(), $1, 'fixture-seat', 'work', $2)",
            &[&SESSION, &snapshot],
        ).await.unwrap();
        drop(client);

        let reader = HubActiveStepRead::new(pool);
        let variables = object(json!({"assigned_task_id": Uuid::from_u128(502)}));
        let read_only = reader.read(SESSION, None).await.unwrap().unwrap();
        assert_eq!(read_only.current_step.as_deref(), Some("work"));
        let projected = reader.read(SESSION, Some(&variables)).await;
        assert_eq!(
            projected.map(|instance| instance.and_then(|instance| instance.current_step)),
            Ok(Some("bind".into()))
        );
        let stored = reader.read(SESSION, None).await.unwrap().unwrap();
        assert_eq!(stored.current_step.as_deref(), Some("bind"));
    });
    database.teardown().unwrap();
}

struct StepAuditStore {
    store: ProbeStore,
    audited: Arc<Mutex<Vec<String>>>,
}

impl DriverStore for StepAuditStore {
    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        self.store.load(session_id)
    }

    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        self.store.merge(session_id, changes, claims)
    }

    fn audit<'a>(
        &'a self,
        _session_id: Uuid,
        step: &'a str,
        _tool_name: &'a str,
        _rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        self.audited.lock().unwrap().push(step.to_owned());
        Box::pin(ready(()))
    }
}

#[tokio::test]
async fn block_audit_reads_projected_step_without_persisting_it() {
    let probe = Arc::new(Probe::default());
    *probe.persisted.lock().unwrap() = object(json!({
        "is_spawned_agent": true,
        "assigned_task_id": "fixture-claim",
        "current_step": "stored"
    }));
    let audited = Arc::new(Mutex::new(Vec::new()));
    let store = StepAuditStore {
        store: ProbeStore(probe.clone()),
        audited: audited.clone(),
    };
    let reader = Arc::new(StepReader {
        result: Mutex::new(Some(Ok(Some(instance(Some("working")))))),
        calls: Mutex::default(),
    });
    let lifecycle = subject(Seams::default()).with_active_step_read(reader);
    let rule = StoredRule {
        id: Uuid::from_u128(601),
        project_id: None,
        name: "fixture-projected-step".into(),
        priority: 10,
        definition: Some(json!({
            "event": "before_tool",
            "mandatory": true,
            "when": "current_step == 'working'",
            "effects": [{"type": "block", "reason": "Fixture working step declines this tool"}]
        })),
        tags: Vec::new(),
        source: "installed".into(),
    };
    let driver = subject_with_store(vec![rule], probe.clone(), Arc::new(lifecycle), store);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission(0);
    let mut event = hook(HookEventType::BeforeTool);
    event.data = object(json!({"tool_name": "fixture_tool"}));
    let outcome = driver
        .evaluate(input(&mut event, Some(SESSION), &classes, &mut admission))
        .await
        .unwrap();
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_eq!(*audited.lock().unwrap(), ["working"]);
    assert_eq!(probe.persisted.lock().unwrap()["current_step"], "stored");
}
