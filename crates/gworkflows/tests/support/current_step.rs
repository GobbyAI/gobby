use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_sessions::step_instances::{ActiveStepInstance, StepMetadata, StepWorkflowMetadata};
use gobby_workflows::engine::driver::{DriverError, PassProject};
use gobby_workflows::engine::lifecycle::{ActiveStepRead, HubActiveStepRead};
use gobby_workflows::engine::native_driver::{DriverLifecycle, LifecycleContext};
use gobby_workflows::event::HookEventType;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::lifecycle_fixtures::{ScriptedObservers, ScriptedPass, hook};
use super::lifecycle_rewrite::{Seams, object, subject};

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
                    variables: &variables,
                    can_rewrite_input: false,
                    is_spawned_agent: spawned,
                    deadline: Instant::now() + Duration::from_secs(5),
                    base_merge_write: false,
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

#[tokio::test]
async fn hub_active_step_reconciliation_reports_unavailable_without_querying() {
    let pool = Pool::build(
        "postgresql://fixture:fixture@127.0.0.1:1/fixture",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-step-context-test".into(),
            acquire_timeout: Duration::from_millis(100),
        },
    )
    .unwrap();
    let reader = HubActiveStepRead::new(Arc::new(pool));
    assert_eq!(
        reader.read(SESSION, Some(&Map::new())).await,
        Err(DriverError::SeamUnavailable)
    );
}
