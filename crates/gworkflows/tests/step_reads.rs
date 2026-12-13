//! The stored state the step tool check reads (`src/gobby/workflows/step_instances.py`,
//! `src/gobby/workflows/engine/enforcement_checks.py:122-155`, `:360-376`).

#[path = "support/step_state_fixtures.rs"]
pub mod step_state_fixtures;
mod support;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_workflows::engine::denial_count::CountedRun;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::step_reads::{active_step, bound_task, counted_run, task_id};
use gobby_workflows::engine::step_tools::{ActiveStep, BoundTask, StepRules, ToolList};
use serde_json::{Map, Value, json};
use step_state_fixtures::seed_step_fixture;
use support::{fixture_pool, fixture_runtime, migrated_database};
use uuid::Uuid;

const SESSION: Uuid = Uuid::from_u128(42);
const OTHER_SESSION: Uuid = Uuid::from_u128(48);
const PROJECT: Uuid = Uuid::from_u128(45);
const OPEN_TASK: Uuid = Uuid::from_u128(50);
const CLOSED_TASK: Uuid = Uuid::from_u128(51);
/// The agent name `seed_step_fixture` stores.
const AGENT: &str = "synthetic-fixture";

type StepRead = Result<Option<ActiveStep>, DriverError>;
type TaskRead = Result<Option<BoundTask>, DriverError>;

fn with_seat(test: impl AsyncFnOnce(Pool)) {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    fixture_runtime().block_on(test(pool));
}

async fn store(pool: &Pool, current_step: Option<&str>, variables: Value, snapshot: Value) {
    pool.get()
        .await
        .expect("fixture client")
        .execute(
            "UPDATE agent_step_instances SET enabled = true, current_step = $1,
                 variables = $2::text::jsonb, snapshot_json = $3::text::jsonb
             WHERE session_id = $4::text::uuid",
            &[
                &current_step,
                &variables.to_string(),
                &snapshot.to_string(),
                &SESSION.to_string(),
            ],
        )
        .await
        .expect("store the step instance");
}

/// A body that is valid under the name its row gives it (agent_resolver.py:98-100).
fn valid_definition() -> Value {
    json!({"prompts": {"agent": "synthetic"}, "workflows": {"rule_selectors": {}}})
}

async fn define(pool: &Pool, body: &Value) {
    pool.get()
        .await
        .expect("fixture client")
        .execute(
            "INSERT INTO agent_definitions (id, name, definition_json)
             VALUES ($1::text::uuid, $2, $3::text::jsonb)
             ON CONFLICT (id) DO UPDATE SET definition_json = EXCLUDED.definition_json",
            &[&Uuid::from_u128(47).to_string(), &AGENT, &body.to_string()],
        )
        .await
        .expect("install the definition");
}

async fn install(pool: &Pool, variables: Value, steps: Value) {
    define(pool, &valid_definition()).await;
    let client = pool.get().await.expect("fixture client");
    let definition = Uuid::from_u128(47).to_string();
    client
        .execute(
            "INSERT INTO agent_step_workflows (id, agent_definition_id, variables_json, steps_json)
             VALUES ($1::text::uuid, $1::text::uuid, $2::text::jsonb, $3::text::jsonb)
             ON CONFLICT (id) DO UPDATE
             SET variables_json = EXCLUDED.variables_json, steps_json = EXCLUDED.steps_json",
            &[&definition, &variables.to_string(), &steps.to_string()],
        )
        .await
        .expect("install the step workflow");
}

async fn read(pool: &Pool, session_id: Uuid) -> StepRead {
    let read: Result<StepRead, TransactionError> = pool
        .transaction(None, async |txn| Ok(active_step(txn, session_id).await))
        .await;
    read.expect("the read's transaction commits")
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("expected an object: {other}"),
    }
}

fn on_step(rules: StepRules, variables: Value) -> StepRead {
    Ok(Some(ActiveStep {
        agent_name: AGENT.to_owned(),
        rules,
        variables: object(variables),
    }))
}

/// step_instances.py:80-83, :209-234: the installed workflow decides, and its variables are the
/// defaults under the instance's.
#[test]
fn active_step_reads_the_installed_rules_and_variables() {
    with_seat(async |pool| {
        let before = json!({"server": "relay", "tool": "look", "action": "block", "reason": "no"});
        let success = json!({"server": "relay", "tool": "keep", "action": "set_variable"});
        store(
            &pool,
            Some("polish"),
            json!({"count": 2}),
            json!({"variables": {"hue": "blue"}, "steps": [{"name": "polish"}]}),
        )
        .await;
        install(
            &pool,
            json!({"count": 1, "hue": "red"}),
            json!([
                {"name": "mend", "blocked_tools": ["Read"]},
                {
                    "name": "polish",
                    "idle": true,
                    "allowed_tools": ["Read"],
                    "blocked_tools": ["Write"],
                    "allowed_mcp_tools": ["relay:look"],
                    "blocked_mcp_tools": ["relay:burn"],
                    "on_mcp_before": [before],
                    "on_mcp_success": [success],
                    "transitions": [{"to": "mend", "when": "vars.done"}],
                },
            ]),
        )
        .await;
        assert_eq!(
            read(&pool, SESSION).await,
            on_step(
                StepRules {
                    name: "polish".to_owned(),
                    idle: true,
                    allowed_tools: ToolList::Only(vec!["Read".to_owned()]),
                    blocked_tools: vec!["Write".to_owned()],
                    allowed_mcp_tools: ToolList::Only(vec!["relay:look".to_owned()]),
                    blocked_mcp_tools: vec!["relay:burn".to_owned()],
                    on_mcp_before: vec![object(before)],
                    on_mcp_success: vec![object(success)],
                    transitions: vec!["vars.done".to_owned()],
                },
                json!({"count": 2, "hue": "red"}),
            )
        );
    });
}

/// step_instances.py:217-228: without a usable installed workflow the snapshot decides. The
/// instance took the snapshot's variables when it was created, so they are not defaults here.
#[test]
fn active_step_without_a_valid_installed_workflow_reads_the_snapshot() {
    with_seat(async |pool| {
        store(
            &pool,
            Some("polish"),
            json!({"count": 2}),
            json!({
                "variables": {"hue": "blue"},
                "steps": [{"name": "polish", "allowed_tools": "all", "blocked_tools": ["Write"]}],
            }),
        )
        .await;
        let absent = read(&pool, SESSION).await;
        install(
            &pool,
            json!({"hue": "red"}),
            json!([{"name": "polish", "allowed_tools": 7}]),
        )
        .await;
        let malformed = read(&pool, SESSION).await;
        let snapshot = || {
            on_step(
                StepRules {
                    name: "polish".to_owned(),
                    blocked_tools: vec!["Write".to_owned()],
                    ..StepRules::default()
                },
                json!({"count": 2}),
            )
        };
        assert_eq!([absent, malformed], [snapshot(), snapshot()]);
    });
}

/// agent_resolver.py:127-150, step_instances.py:217-234: a valid installed workflow decides only
/// under a definition that is valid as a whole. Stored step fields and an empty `skills` map in
/// the body are dropped before it is judged (storage/definitions/agents.py:124-138).
#[test]
fn active_step_under_an_invalid_installed_definition_reads_the_snapshot() {
    with_seat(async |pool| {
        store(
            &pool,
            Some("polish"),
            json!({"count": 2}),
            json!({"steps": [{"name": "polish", "blocked_tools": ["Write"]}]}),
        )
        .await;
        install(&pool, json!({"hue": "red"}), json!([{"name": "polish"}])).await;
        let with = |key: &str, value: Value| {
            let mut body = object(valid_definition());
            body.insert(key.to_owned(), value);
            Value::Object(body)
        };
        let snapshot = || {
            on_step(
                StepRules {
                    name: "polish".to_owned(),
                    blocked_tools: vec!["Write".to_owned()],
                    ..StepRules::default()
                },
                json!({"count": 2}),
            )
        };
        let installed = || {
            on_step(
                StepRules {
                    name: "polish".to_owned(),
                    ..StepRules::default()
                },
                json!({"count": 2, "hue": "red"}),
            )
        };
        let expected = [
            (with("terminal_backend", json!("synthetic")), snapshot()),
            (with("terminal_backend", Value::Null), snapshot()),
            (with("workflows", json!(7)), snapshot()),
            (with("skills", json!({"look": 1})), snapshot()),
            (with("skills", Value::Null), snapshot()),
            (with("name", Value::Null), snapshot()),
            (json!({}), snapshot()),
            (json!([]), snapshot()),
            (json!(valid_definition().to_string()), snapshot()),
            (with("skills", json!({})), installed()),
            (with("steps", json!(7)), installed()),
            (with("step_variables", json!(7)), installed()),
            (with("exit_condition", json!(7)), installed()),
            (with("step_workflow", json!(7)), installed()),
        ];
        let mut answers = Vec::new();
        for (body, _) in &expected {
            define(&pool, body).await;
            answers.push((body.clone(), read(&pool, SESSION).await));
        }
        assert_eq!(answers, expected);
    });
}

/// enforcement_checks.py:372-375: a step its workflow does not have keeps the seat restricted.
#[test]
fn step_missing_from_its_workflow_is_read_as_removed() {
    with_seat(async |pool| {
        store(
            &pool,
            Some("gone"),
            json!({}),
            json!({"steps": [{"name": "polish"}]}),
        )
        .await;
        let from_snapshot = read(&pool, SESSION).await;
        install(&pool, json!({}), json!([{"name": "mend"}])).await;
        let from_installed = read(&pool, SESSION).await;
        let removed = || on_step(StepRules::removed("gone"), json!({}));
        assert_eq!([from_snapshot, from_installed], [removed(), removed()]);
    });
}

/// enforcement_checks.py:367-371.
#[test]
fn session_on_no_enabled_step_has_no_active_step() {
    with_seat(async |pool| {
        let snapshot = json!({"steps": [{"name": "polish"}]});
        store(&pool, None, json!({}), snapshot.clone()).await;
        let unset = read(&pool, SESSION).await;
        store(&pool, Some(""), json!({}), snapshot.clone()).await;
        let empty = read(&pool, SESSION).await;
        store(&pool, Some("polish"), json!({}), snapshot).await;
        let other_session = read(&pool, Uuid::from_u128(404)).await;
        pool.get()
            .await
            .expect("fixture client")
            .execute("UPDATE agent_step_instances SET enabled = false", &[])
            .await
            .expect("disable the instance");
        let disabled = read(&pool, SESSION).await;
        assert_eq!(
            [unset, empty, other_session, disabled],
            [Ok(None), Ok(None), Ok(None), Ok(None)]
        );
    });
}

/// Coordinator ruling 56595353: a stored snapshot that does not validate keeps the seat
/// restricted, also under a valid installed workflow. Python reads it as no instance
/// (step_instances.py:164-178).
#[test]
fn malformed_snapshot_is_a_typed_error() {
    with_seat(async |pool| {
        install(&pool, json!({}), json!([{"name": "polish"}])).await;
        let mut answers = Vec::new();
        let snapshots = [
            json!([]),
            json!({}),
            json!({"steps": []}),
            json!({"steps": [{"name": "polish", "allowed_tools": 7}]}),
            json!({"steps": [{"name": "polish", "on_mcp_before": ["look"]}]}),
            json!({
                "steps": [{"name": "polish"}, {"name": "mend", "transitions": [{"to": "polish"}]}],
            }),
        ];
        for snapshot in &snapshots {
            store(&pool, Some("polish"), json!({}), snapshot.clone()).await;
            answers.push((snapshot, read(&pool, SESSION).await));
        }
        let expected: Vec<(&Value, StepRead)> = snapshots
            .iter()
            .map(|snapshot| (snapshot, Err(DriverError::InputUnavailable)))
            .collect();
        assert_eq!(answers, expected);
    });
}

async fn add_other_session(pool: &Pool) {
    pool.get()
        .await
        .expect("fixture client")
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             SELECT $1::text::uuid, 'other-fixture', machine_id, source, project_id, 2
             FROM sessions WHERE id = $2::text::uuid",
            &[&OTHER_SESSION.to_string(), &SESSION.to_string()],
        )
        .await
        .expect("seed the other session");
}

/// The run's parent is the other one of `SESSION` and `OTHER_SESSION`.
async fn add_run(pool: &Pool, number: u8, status: &str, child: Uuid, task: Option<Uuid>) {
    let parent = if child == SESSION {
        OTHER_SESSION
    } else {
        SESSION
    };
    pool.get()
        .await
        .expect("fixture client")
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     provider, prompt, status, task_id, created_at)
             SELECT $1::text::uuid, machine_id, $6::text::uuid, id, 'codex', 'synthetic', $2,
                    $3::text::uuid,
                    '2026-01-01T00:00:00Z'::timestamptz + $4::float8 * interval '1 minute'
             FROM sessions WHERE id = $5::text::uuid",
            &[
                &Uuid::from_u128(100 + u128::from(number)).to_string(),
                &status,
                &task.map(|task| task.to_string()),
                &f64::from(number),
                &child.to_string(),
                &parent.to_string(),
            ],
        )
        .await
        .expect("seed the agent run");
}

/// _queries.py:529-537, enforcement_checks.py:134-155.
#[test]
fn bound_task_is_the_newest_active_runs_task() {
    with_seat(async |pool| {
        add_other_session(&pool).await;
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache,
                                    claimed_by_session_id, closed_at, closed_reason)
                 VALUES ($1::text::uuid, $3::text::uuid, 'open fixture', 40, '7.40',
                         $4::text::uuid, NULL, NULL),
                        ($2::text::uuid, $3::text::uuid, 'closed fixture', NULL, NULL, NULL, now(), 'done')",
                &[
                    &OPEN_TASK.to_string(),
                    &CLOSED_TASK.to_string(),
                    &PROJECT.to_string(),
                    &SESSION.to_string(),
                ],
            )
            .await
            .expect("seed the tasks");
        let bound = async || {
            let read: Result<TaskRead, TransactionError> = pool
                .transaction(None, async |txn| Ok(bound_task(txn, SESSION).await))
                .await;
            read.expect("the read's transaction commits")
        };
        let mut answers = vec![bound().await];
        // The child session, the order of creation and each status decide which run answers.
        for (number, status, child, task) in [
            (2, "pending", SESSION, OPEN_TASK),
            (1, "running", SESSION, CLOSED_TASK),
            (3, "success", SESSION, CLOSED_TASK),
            (4, "error", SESSION, CLOSED_TASK),
            (5, "timeout", SESSION, CLOSED_TASK),
            (6, "cancelled", SESSION, CLOSED_TASK),
            (7, "running", OTHER_SESSION, CLOSED_TASK),
            (8, "queued", SESSION, CLOSED_TASK),
            (9, "running", SESSION, OPEN_TASK),
        ] {
            add_run(&pool, number, status, child, Some(task)).await;
            answers.push(bound().await);
        }
        client
            .execute(
                "UPDATE projects SET deleted_at = now() WHERE id = $1::text::uuid",
                &[&PROJECT.to_string()],
            )
            .await
            .expect("delete the project");
        answers.push(bound().await);
        add_run(&pool, 10, "running", SESSION, None).await;
        answers.push(bound().await);

        let open = |project_name: Option<&str>| -> TaskRead {
            Ok(Some(BoundTask {
                id: OPEN_TASK.to_string(),
                project_id: PROJECT.to_string(),
                project_name: project_name.map(str::to_owned),
                seq_num: Some(40),
                path: Some("7.40".to_owned()),
                closed: false,
                claimed_by: Some(SESSION.to_string()),
            }))
        };
        let closed = Ok(Some(BoundTask {
            id: CLOSED_TASK.to_string(),
            project_id: PROJECT.to_string(),
            project_name: Some("step-fixture".to_owned()),
            seq_num: None,
            path: None,
            closed: true,
            claimed_by: None,
        }));
        let live = || open(Some("step-fixture"));
        assert_eq!(
            answers,
            vec![
                Ok(None),
                live(),
                live(),
                live(),
                live(),
                live(),
                live(),
                live(),
                closed,
                live(),
                open(None),
                Ok(None),
            ]
        );
    });
}

/// enforcement_checks.py:206-243, _queries.py:529-537, _models.py:87-90, resume_metadata.py:87-99,
/// step_instances.py:164-178. A time is spelled as Python's `isoformat()` spells it, because both
/// daemons build the count's key from it.
#[test]
fn counted_run_is_the_newest_active_run_on_the_instances_step() {
    with_seat(async |pool| {
        add_other_session(&pool).await;
        let client = pool.get().await.expect("fixture client");
        let counted = async || {
            let read: Result<Result<Option<CountedRun>, DriverError>, TransactionError> = pool
                .transaction(None, async |txn| Ok(counted_run(txn, SESSION).await))
                .await;
            read.expect("the read's transaction commits")
        };
        let change = async |statement: &str| {
            client
                .batch_execute(statement)
                .await
                .expect("change the stored state");
        };
        let snapshot = json!({"steps": [{"name": "polish"}]});
        store(&pool, Some("polish"), json!({}), snapshot).await;
        change("UPDATE agent_step_instances SET total_action_count = 7").await;

        let mut answers = vec![("no run", counted().await)];
        add_run(&pool, 1, "running", SESSION, None).await;
        answers.push(("a run", counted().await));
        for (number, status, child) in [
            (2, "success", SESSION),
            (3, "running", OTHER_SESSION),
            (4, "queued", SESSION),
        ] {
            add_run(&pool, number, status, child, None).await;
        }
        answers.push(("a newer run", counted().await));
        for (name, statement) in [
            (
                "another mode",
                r#"UPDATE agent_runs SET resume_metadata_json = '{"execution_mode": "autonomous"}'"#,
            ),
            (
                "interactive as JSON text",
                r#"UPDATE agent_runs
                   SET resume_metadata_json = '"{\"execution_mode\": \"interactive\"}"'"#,
            ),
            (
                "interactive",
                r#"UPDATE agent_runs SET resume_metadata_json = '{"execution_mode": "interactive"}'"#,
            ),
            (
                "whole seconds",
                "UPDATE agent_step_instances SET step_entered_at = '2026-01-02T05:04:05+02:00'",
            ),
            (
                "microseconds",
                "UPDATE agent_step_instances SET step_entered_at = '2026-01-02T03:04:05.000120Z'",
            ),
            (
                "an empty step",
                "UPDATE agent_step_instances SET current_step = ''",
            ),
            (
                "no step",
                "UPDATE agent_step_instances SET current_step = NULL",
            ),
            (
                "a disabled instance",
                "UPDATE agent_step_instances SET current_step = 'polish', enabled = false",
            ),
            (
                "a refused snapshot",
                "UPDATE agent_step_instances SET enabled = true, snapshot_json = '{}'",
            ),
        ] {
            change(statement).await;
            answers.push((name, counted().await));
        }

        let run = |number: u128, interactive: bool, entered: Option<&str>| {
            Ok(Some(CountedRun {
                run_id: Uuid::from_u128(100 + number).to_string(),
                interactive,
                instance_id: Uuid::from_u128(46).to_string(),
                agent_name: AGENT.to_owned(),
                step_name: "polish".to_owned(),
                step_entered_at: entered.map(str::to_owned),
                total_action_count: 7,
            }))
        };
        assert_eq!(
            answers,
            [
                ("no run", Ok(None)),
                ("a run", run(1, false, None)),
                ("a newer run", run(4, false, None)),
                ("another mode", run(4, false, None)),
                ("interactive as JSON text", run(4, true, None)),
                ("interactive", run(4, true, None)),
                (
                    "whole seconds",
                    run(4, true, Some("2026-01-02T03:04:05+00:00"))
                ),
                (
                    "microseconds",
                    run(4, true, Some("2026-01-02T03:04:05.000120+00:00"))
                ),
                ("an empty step", Ok(None)),
                ("no step", Ok(None)),
                ("a disabled instance", Ok(None)),
                ("a refused snapshot", Ok(None)),
            ]
        );
    });
}

/// step_tool_input.py:50-63, projects.py:614-619, tasks/_id.py:36-115.
#[test]
fn task_id_resolves_a_short_reference_in_a_live_project() {
    const OTHER_PROJECT: Uuid = Uuid::from_u128(46);
    const OTHER_TASK: Uuid = Uuid::from_u128(52);
    with_seat(async |pool| {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'other-fixture')",
                &[&OTHER_PROJECT.to_string()],
            )
            .await
            .expect("seed the other project");
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, path_cache)
                 VALUES ($1::text::uuid, $2::text::uuid, 'fixture', 40, '7.40'),
                        ($3::text::uuid, $4::text::uuid, 'other fixture', 40, '7.40')",
                &[
                    &OPEN_TASK.to_string(),
                    &PROJECT.to_string(),
                    &OTHER_TASK.to_string(),
                    &OTHER_PROJECT.to_string(),
                ],
            )
            .await
            .expect("seed the tasks");
        let resolve = async |reference: &str, project: &str| {
            let read: Result<Result<Option<String>, DriverError>, TransactionError> = pool
                .transaction(None, async |txn| Ok(task_id(txn, reference, project).await))
                .await;
            read.expect("the read's transaction commits")
        };
        let (here, unknown) = (PROJECT.to_string(), Uuid::from_u128(99).to_string());
        let upper = here.to_uppercase();
        let (own, other) = (Some(OPEN_TASK), Some(OTHER_TASK));
        let mut wrong = Vec::new();
        for (reference, project, expected) in [
            ("#40", here.as_str(), own),
            ("40", &here, own),
            ("7.40", &here, own),
            ("step-fixture#40", &here, own),
            ("#40", "step-fixture", own),
            ("#40", &upper, own),
            ("#40", "other-fixture", other),
            ("other-fixture#40", &here, None),
            ("#41", &here, None),
            ("7.41", &here, None),
            ("#0", &here, None),
            ("#x", &here, None),
            ("#40", "absent-fixture", None),
            ("#40", &unknown, None),
        ] {
            let answer = resolve(reference, project).await;
            if answer != Ok(expected.map(|id| id.to_string())) {
                wrong.push(format!("{reference} in {project}: {answer:?}"));
            }
        }
        client
            .execute(
                "UPDATE projects SET deleted_at = now() WHERE id = $1::text::uuid",
                &[&here],
            )
            .await
            .expect("delete the project");
        for project in [here.as_str(), "step-fixture"] {
            let answer = resolve("#40", project).await;
            if answer != Ok(None) {
                wrong.push(format!("#40 in the deleted {project}: {answer:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}
