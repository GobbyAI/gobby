//! The session-activation reconcile body (src/gobby/hooks/session_activation.py:111-245),
//! driven directly through `ActivationReconcile`, since the policy layer's `reconcile_ahead`
//! fails open and so hides the body's outcome.
//!
//! The rows seed Python-shaped rows (D19) through a client outside the pool, and skip when no
//! test database URL is set. The three owner seams are synthetic recorders: each logs its
//! call in order, counts the transactions the body's pool holds open while it is awaited,
//! and may change the database mid-call as a concurrent writer would. Every definition and
//! rule is synthetic; `default` is the system agent.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, ensure};
use gobby_agents::activation::ActivationError;
use gobby_agents::step_recovery::{StepRecovery, recover_step_instance};
use gobby_core::domain_error::DomainError;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::hook_runtime::policy::SessionActivation;
use gobby_daemon::hook_activation_reconcile::{
    ActivationReconcile, AgentRunLookup, AgentRunRecovery, DefaultAgentActivation, LookupFailure,
    ReconcileOutcome, ReconcileReason, RecoveredAgentRun, SessionStartActivation, TerminalPickup,
    TerminalPickupBackfill, VerifiedSessionStart,
};
use gobby_sessions::variables::StepInstanceMutation;
use gobby_test_support::database::RunDatabase;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const USER: &str = "00000000-0000-4000-8000-00000000a001";
const HUB: &str = "00000000-0000-4000-8000-00000000a101";
const NODE: &str = "00000000-0000-4000-8000-00000000a102";
const FOREIGN: &str = "00000000-0000-4000-8000-00000000a103";
const PROJECT: &str = "00000000-0000-4000-8000-00000000a201";
/// A project no seeded session belongs to.
const OUTSIDE_PROJECT: &str = "00000000-0000-4000-8000-00000000a2ff";
/// The session each row reconciles.
const SESSION: &str = "00000000-0000-4000-8000-00000000a301";
/// A second session, where a row compares two answers.
const SECOND: &str = "00000000-0000-4000-8000-00000000a302";
/// A session id with no row.
const ABSENT: &str = "00000000-0000-4000-8000-00000000a3ff";
const RUN: &str = "00000000-0000-4000-8000-00000000a401";

const APPLICATION: &str = "gobby-gdaemon-activation-reconcile-test";
/// The deployment whose write fence arms the fixture pool: the reconcile writes are fenced.
const DEPLOYMENT: &str = "activation-reconcile-deployment";

const MARKER_COMPLETED: &str = "_session_activation_completed";
const MARKER_VERSION: &str = "_session_activation_contract_version";
const MARKER_HASH: &str = "_session_activation_contract_hash";
/// `SESSION_ACTIVATION_CONTRACT_HASH`: sha256 of Python's compact INVARIANTS JSON.
const CONTRACT_HASH: &str = "95688966efbfb3e1cbf17af3d5ef65e2b963976c3d08534aeb3ca7b0f04cbcfa";

const STEPPER: &str = "fixture-reconcile-stepper";
const EXPLICIT: &str = "fixture-reconcile-explicit";
const MISSING_SEAT: &str = "fixture-reconcile-missing-seat";

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("a fixture UUID")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime")
}

/// A reconcile deadline no fixture here reaches: these rows drive the body, not its budget.
fn ample() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

/// An isolated run database with the machines, the project and the synthetic rules. Fields
/// drop in order, so the pool closes before the run database is torn down.
struct Hub {
    pool: Arc<Pool>,
    client: postgres::Client,
    run: RunDatabase,
}

fn hub() -> Result<Option<Hub>> {
    let Some(run) = crate::fixture_database::ready_database() else {
        return Ok(None);
    };
    let mut client = connect_readwrite_without_grant(run.url())?;
    let pool = Arc::new(
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: APPLICATION.into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(DEPLOYMENT, 1)),
    );
    let rules: i64 = client
        .query_one("SELECT count(*) FROM rule_definitions", &[])?
        .get(0);
    let agents: i64 = client
        .query_one("SELECT count(*) FROM agent_definitions", &[])?
        .get(0);
    ensure!(
        rules == 0 && agents == 0,
        "the run database starts with no rules or agent definitions"
    );
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) \
             VALUES ('{USER}', 'activation-reconcile@example.test', 'Synthetic', 'synthetic'); \
         INSERT INTO machines (id, hostname, owner_user_id) VALUES \
             ('{HUB}', 'synthetic-hub', '{USER}'), \
             ('{NODE}', 'synthetic-node', '{USER}'), \
             ('{FOREIGN}', 'synthetic-foreign', '{USER}'); \
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'activation-reconcile-synthetic'); \
         INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) \
             VALUES ('{DEPLOYMENT}', 1, 'synthetic');"
    ))?;
    for (name, tags, enabled, body) in [
        (
            "fixture-reconcile-zeta",
            json!(["default"]),
            true,
            json!({}),
        ),
        (
            "fixture-reconcile-alpha",
            json!(["default"]),
            true,
            json!({}),
        ),
        ("fixture-reconcile-untagged", json!([]), true, json!({})),
        (
            "fixture-reconcile-disabled",
            json!(["default"]),
            false,
            json!({}),
        ),
        (
            "fixture-reconcile-mandatory",
            json!([]),
            true,
            json!({"mandatory": true}),
        ),
    ] {
        client.execute(
            "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags)
             VALUES (gen_random_uuid(), $1, 10, $2::text::jsonb, $3, $4::text::jsonb)",
            &[&name, &body.to_string(), &enabled, &tags.to_string()],
        )?;
    }
    Ok(Some(Hub { pool, client, run }))
}

/// One stored session with `variables`.
fn seed_session(
    client: &mut postgres::Client,
    id: &str,
    machine: &str,
    source: &str,
    status: &str,
    variables: Value,
) -> Result<()> {
    client.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
         VALUES ($1::text::uuid, $1, $2::text::uuid, $3, $4::text::uuid, $5,
                 (SELECT coalesce(max(seq_num), 0) + 1 FROM sessions))",
        &[&id, &machine, &source, &PROJECT, &status],
    )?;
    client.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&id, &variables.to_string()],
    )?;
    Ok(())
}

/// One enabled global agent definition, with `steps` as its step workflow when given.
fn seed_definition(
    client: &mut postgres::Client,
    name: &str,
    workflows: Value,
    steps: Option<Value>,
) -> Result<()> {
    let id = Uuid::new_v4().to_string();
    let body = json!({"prompts": {"agent": "Synthetic reconcile agent."}, "workflows": workflows});
    client.execute(
        "INSERT INTO agent_definitions (id, name, project_id, enabled, definition_json, source)
         VALUES ($1::text::uuid, $2, NULL, true, $3::text::jsonb, 'custom')",
        &[&id, &name, &body.to_string()],
    )?;
    if let Some(steps) = steps {
        client.execute(
            "INSERT INTO agent_step_workflows
                 (id, agent_definition_id, steps_json, variables_json, exit_condition)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::jsonb, '{}'::jsonb, NULL)",
            &[&id, &steps.to_string()],
        )?;
    }
    Ok(())
}

fn stepper(client: &mut postgres::Client) -> Result<()> {
    seed_definition(
        client,
        STEPPER,
        json!({"rule_selectors": {}}),
        Some(json!([{"name": "fixture-begin"}, {"name": "fixture-finish"}])),
    )
}

fn variables(client: &mut postgres::Client, id: &str) -> Result<Map<String, Value>> {
    let text: Option<String> = client
        .query_opt(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&id],
        )?
        .map(|row| row.get(0));
    match text {
        Some(text) => match serde_json::from_str(&text)? {
            Value::Object(map) => Ok(map),
            other => Err(anyhow!("variables are not an object: {other}")),
        },
        None => Ok(Map::new()),
    }
}

fn instance_agent(client: &mut postgres::Client, id: &str) -> Result<Option<String>> {
    Ok(client
        .query_opt(
            "SELECT agent_name FROM agent_step_instances WHERE session_id = $1::text::uuid",
            &[&id],
        )?
        .map(|row| row.get(0)))
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn markers() -> Map<String, Value> {
    object(json!({
        MARKER_COMPLETED: true,
        MARKER_VERSION: 1,
        MARKER_HASH: CONTRACT_HASH,
    }))
}

fn baseline() -> Map<String, Value> {
    object(json!({
        "session_edited_files": [],
        "active_task_id": null,
        "task_edited_files": {},
    }))
}

/// The variables of a non-spawned session repaired to the default agent with no stored
/// definition: rules tagged `default`, enabled, sorted.
fn repaired_default() -> Map<String, Value> {
    let mut expected = object(json!({
        "_agent_type": "default",
        "_active_rule_names": ["fixture-reconcile-alpha", "fixture-reconcile-zeta"],
        "_active_skill_names": null,
        "_skill_format": null,
        "_agent_blocked_tools": [],
        "_agent_blocked_mcp_tools": [],
        "is_spawned_agent": false,
    }));
    expected.extend(markers());
    expected.extend(baseline());
    expected
}

fn event(event_type: HookEventType) -> HookEvent {
    HookEvent {
        event_type,
        session_id: "synthetic-external".into(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

/// What the synthetic activation answers.
#[derive(Clone, Copy)]
enum Activation {
    Answer(SessionStartActivation),
    Fail,
}

/// The transcript activation and the three owner seams, recording each call in order.
struct Recorder {
    url: String,
    first_fails: bool,
    lookups: HashMap<Uuid, AgentRunLookup>,
    backfill_changes: bool,
    activations: HashMap<Uuid, Activation>,
    /// SQL run inside the activation call, with `$1` the session id as text.
    during_activation: HashMap<Uuid, &'static str>,
    log: Mutex<Vec<String>>,
    /// The transactions the body's pool held open at each seam call.
    open_transactions: Mutex<Vec<i64>>,
}

impl Recorder {
    fn new(hub: &Hub) -> Self {
        Self {
            url: hub.run.url().to_owned(),
            first_fails: false,
            lookups: HashMap::new(),
            backfill_changes: false,
            activations: HashMap::new(),
            during_activation: HashMap::new(),
            log: Mutex::new(Vec::new()),
            open_transactions: Mutex::new(Vec::new()),
        }
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().map(|log| log.clone()).unwrap_or_default()
    }

    fn open_transactions(&self) -> Vec<i64> {
        self.open_transactions
            .lock()
            .map(|counts| counts.clone())
            .unwrap_or_default()
    }

    fn record(&self, line: String) {
        if let Ok(mut log) = self.log.lock() {
            log.push(line);
        }
    }

    /// Counts the body pool's open transactions, then runs `sql` if given.
    async fn observe(&self, session: Uuid, sql: Option<&'static str>) {
        let url = self.url.clone();
        let counted = tokio::task::spawn_blocking(move || -> Result<i64> {
            let mut client = connect_readwrite_without_grant(&url)?;
            let open: i64 = client
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND application_name = $1 AND xact_start IS NOT NULL",
                    &[&APPLICATION],
                )?
                .get(0);
            if let Some(sql) = sql {
                client.execute(sql, &[&session.to_string()])?;
            }
            Ok(open)
        })
        .await;
        let open = match counted {
            Ok(Ok(open)) => open,
            _ => -1,
        };
        if let Ok(mut counts) = self.open_transactions.lock() {
            counts.push(open);
        }
    }
}

impl SessionActivation for Recorder {
    fn reconcile<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session_id: Uuid,
        _project: Option<Uuid>,
        _hook_scope: Option<EpochScope>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            self.record("first".into());
            if self.first_fails {
                Err(DriverError::SeamUnavailable)
            } else {
                Ok(())
            }
        })
    }
}

impl AgentRunRecovery for Recorder {
    fn lookup(
        &self,
        machine_id: Uuid,
        session_id: Uuid,
        run_id_hint: Option<Uuid>,
    ) -> BoxFut<'_, AgentRunLookup> {
        Box::pin(async move {
            self.observe(session_id, None).await;
            self.record(format!("lookup {machine_id} {session_id} {run_id_hint:?}"));
            self.lookups
                .get(&session_id)
                .cloned()
                .unwrap_or(AgentRunLookup::ConfirmedAbsent)
        })
    }
}

impl TerminalPickupBackfill for Recorder {
    fn backfill(
        &self,
        machine_id: Uuid,
        project_id: Uuid,
        session_id: Uuid,
        pickup: TerminalPickup,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async move {
            self.observe(session_id, None).await;
            self.record(format!(
                "backfill {machine_id} {project_id} {session_id} {} {:?} {:?}",
                pickup.agent_run_id, pickup.workflow_name, pickup.original_prompt
            ));
            Ok(self.backfill_changes)
        })
    }
}

impl DefaultAgentActivation for Recorder {
    fn activate(
        &self,
        start: VerifiedSessionStart,
        _deadline: tokio::time::Instant,
    ) -> BoxFut<'_, Result<SessionStartActivation, ActivationError>> {
        Box::pin(async move {
            let during = self.during_activation.get(&start.session_id).copied();
            self.observe(start.session_id, during).await;
            self.record(format!(
                "activate {} {:?} {} {:?}",
                start.session_id, start.project_id, start.machine_id, start.source
            ));
            match self
                .activations
                .get(&start.session_id)
                .copied()
                .unwrap_or(Activation::Answer(SessionStartActivation::Unbound))
            {
                Activation::Answer(answer) => Ok(answer),
                Activation::Fail => Err(ActivationError::DefinitionPin(serde_json::Error::io(
                    std::io::Error::other("synthetic activation failure"),
                ))),
            }
        })
    }
}

fn reconcile(hub: &Hub, recorder: &Arc<Recorder>) -> Result<ActivationReconcile> {
    Ok(ActivationReconcile::new(
        Arc::clone(&hub.pool),
        uuid(HUB),
        Arc::clone(recorder) as Arc<dyn SessionActivation>,
        Arc::clone(recorder) as Arc<dyn AgentRunRecovery>,
        Arc::clone(recorder) as Arc<dyn TerminalPickupBackfill>,
        Arc::clone(recorder) as Arc<dyn DefaultAgentActivation>,
    ))
}

/// The body for `session` in the project, under `scope`, on `event_type`.
fn body(
    reconcile: &ActivationReconcile,
    event_type: HookEventType,
    session: &str,
    scope: Option<EpochScope>,
) -> Result<ReconcileOutcome> {
    body_in(reconcile, event_type, session, PROJECT, scope)
}

/// [`body`] for a hook admitted to `project`.
fn body_in(
    reconcile: &ActivationReconcile,
    event_type: HookEventType,
    session: &str,
    project: &str,
    scope: Option<EpochScope>,
) -> Result<ReconcileOutcome> {
    runtime()
        .block_on(reconcile.reconcile_body(
            &event(event_type),
            uuid(session),
            Some(uuid(project)),
            scope,
            ample(),
        ))
        .map_err(|error| anyhow!("the reconcile body failed: {error:?}"))
}

fn lookup_line(machine: &str, session: &str, hint: Option<&str>) -> String {
    format!(
        "lookup {} {} {:?}",
        uuid(machine),
        uuid(session),
        hint.map(uuid)
    )
}

fn activate_line(machine: &str, session: &str) -> String {
    format!(
        "activate {} {:?} {} {:?}",
        uuid(session),
        Some(uuid(PROJECT)),
        uuid(machine),
        SessionSource::Claude
    )
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn missing_markers_repair_to_the_default_agent_with_python_literals() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    let recorder = Arc::new(Recorder::new(&hub));
    let outcome = body(
        &reconcile(&hub, &recorder)?,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;

    assert_eq!(
        outcome,
        ReconcileOutcome {
            changed: true,
            missing: names(&[
                MARKER_COMPLETED,
                MARKER_VERSION,
                MARKER_HASH,
                "_agent_type",
                "_active_rule_names",
                "_active_skill_names",
                "_skill_format",
                "_agent_blocked_tools",
                "_agent_blocked_mcp_tools",
                "is_spawned_agent",
                "session_edited_files",
            ]),
            reason: ReconcileReason::Repaired,
        }
    );
    assert_eq!(variables(&mut hub.client, SESSION)?, repaired_default());
    assert_eq!(
        recorder.log(),
        [lookup_line(HUB, SESSION, None), activate_line(HUB, SESSION)]
    );
    Ok(())
}

#[test]
fn a_current_session_reads_current_and_calls_no_seam() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    let current = Value::Object(repaired_default());
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", current)?;
    let recorder = Arc::new(Recorder::new(&hub));
    let outcome = body(
        &reconcile(&hub, &recorder)?,
        HookEventType::BeforeTool,
        SESSION,
        Some(EpochScope::Local),
    )?;

    assert_eq!(
        outcome,
        ReconcileOutcome {
            changed: false,
            missing: Vec::new(),
            reason: ReconcileReason::Current,
        }
    );
    assert_eq!(variables(&mut hub.client, SESSION)?, repaired_default());
    assert!(recorder.log().is_empty(), "{:?}", recorder.log());
    Ok(())
}

#[test]
fn a_pipeline_session_skips_activation_and_ensure_but_completes_a_present_step() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    stepper(&mut hub.client)?;
    let named = json!({"_agent_type": STEPPER});
    seed_session(
        &mut hub.client,
        SESSION,
        HUB,
        "pipeline",
        "active",
        named.clone(),
    )?;
    seed_session(&mut hub.client, SECOND, HUB, "pipeline", "active", named)?;
    let seeded = runtime().block_on(recover_step_instance(
        &hub.pool,
        uuid(SESSION),
        Some(uuid(PROJECT)),
        &object(json!({"_agent_type": STEPPER})),
    ))?;
    ensure!(
        matches!(seeded, StepRecovery::Recovered { .. }),
        "the present instance is seeded: {seeded:?}"
    );
    let recorder = Arc::new(Recorder::new(&hub));
    let reconcile = reconcile(&hub, &recorder)?;
    let present = body(
        &reconcile,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;
    let absent = body(
        &reconcile,
        HookEventType::SessionStart,
        SECOND,
        Some(EpochScope::Local),
    )?;

    assert_eq!(present.reason, ReconcileReason::Repaired);
    assert_eq!(absent.reason, ReconcileReason::Repaired);
    let present_variables = variables(&mut hub.client, SESSION)?;
    assert_eq!(
        present_variables.get("step_workflow_complete"),
        Some(&json!(false))
    );
    assert_eq!(
        present_variables.get(MARKER_HASH),
        Some(&json!(CONTRACT_HASH))
    );
    let absent_variables = variables(&mut hub.client, SECOND)?;
    assert_eq!(absent_variables.get("step_workflow_complete"), None);
    assert_eq!(
        absent_variables.get(MARKER_HASH),
        Some(&json!(CONTRACT_HASH))
    );
    assert_eq!(instance_agent(&mut hub.client, SECOND)?, None);
    assert!(
        recorder
            .log()
            .iter()
            .all(|line| !line.starts_with("activate")),
        "{:?}",
        recorder.log()
    );
    Ok(())
}

#[test]
fn an_eligible_session_ensures_its_step_instance_then_completes_it() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    stepper(&mut hub.client)?;
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    let mut recorder = Recorder::new(&hub);
    recorder.activations.insert(
        uuid(SESSION),
        Activation::Answer(SessionStartActivation::Applied),
    );
    recorder.during_activation.insert(
        uuid(SESSION),
        "UPDATE session_variables
         SET variables = variables || '{\"_agent_type\": \"fixture-reconcile-stepper\"}'::jsonb
         WHERE session_id = $1::text::uuid",
    );
    let recorder = Arc::new(recorder);
    let outcome = body(
        &reconcile(&hub, &recorder)?,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;

    assert_eq!(outcome.reason, ReconcileReason::Repaired);
    assert!(
        !outcome
            .missing
            .iter()
            .any(|key| key == "step_workflow_instance"),
        "an ensured instance is not left missing: {:?}",
        outcome.missing
    );
    assert_eq!(
        instance_agent(&mut hub.client, SESSION)?.as_deref(),
        Some(STEPPER)
    );
    let stored = variables(&mut hub.client, SESSION)?;
    assert_eq!(stored.get("_agent_type"), Some(&json!(STEPPER)));
    assert_eq!(stored.get("step_workflow_complete"), Some(&json!(false)));
    assert_eq!(stored.get(MARKER_COMPLETED), Some(&json!(true)));
    Ok(())
}

#[test]
fn only_a_confirmed_absent_run_clears_a_stored_spawned_flag() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    let spawned = json!({"is_spawned_agent": true});
    seed_session(
        &mut hub.client,
        SESSION,
        HUB,
        "claude",
        "active",
        spawned.clone(),
    )?;
    seed_session(&mut hub.client, SECOND, HUB, "claude", "active", spawned)?;
    let mut recorder = Recorder::new(&hub);
    recorder.lookups.insert(
        uuid(SESSION),
        AgentRunLookup::Unavailable(LookupFailure::Storage),
    );
    recorder
        .lookups
        .insert(uuid(SECOND), AgentRunLookup::ConfirmedAbsent);
    let recorder = Arc::new(recorder);
    let reconcile = reconcile(&hub, &recorder)?;
    body(
        &reconcile,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;
    body(
        &reconcile,
        HookEventType::SessionStart,
        SECOND,
        Some(EpochScope::Local),
    )?;

    let unavailable = variables(&mut hub.client, SESSION)?;
    assert_eq!(unavailable.get("is_spawned_agent"), Some(&json!(true)));
    assert_eq!(unavailable.get(MARKER_COMPLETED), Some(&json!(true)));
    let absent = variables(&mut hub.client, SECOND)?;
    assert_eq!(absent.get("is_spawned_agent"), Some(&json!(false)));
    assert_eq!(absent.get(MARKER_COMPLETED), Some(&json!(true)));
    assert_eq!(
        recorder.log(),
        [
            lookup_line(HUB, SESSION, None),
            activate_line(HUB, SESSION),
            lookup_line(HUB, SECOND, None),
            activate_line(HUB, SECOND),
        ]
    );
    Ok(())
}

#[test]
fn a_recovered_run_backfills_terminal_pickup_and_marks_the_session_spawned() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    let mut recorder = Recorder::new(&hub);
    recorder.backfill_changes = true;
    recorder.lookups.insert(
        uuid(SESSION),
        AgentRunLookup::Found(RecoveredAgentRun {
            id: uuid(RUN),
            workflow_name: Some("fixture-flow".into()),
            agent_name: None,
            prompt: Some("fixture prompt".into()),
        }),
    );
    let recorder = Arc::new(recorder);
    let outcome = body(
        &reconcile(&hub, &recorder)?,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;

    assert!(
        outcome
            .missing
            .iter()
            .any(|key| key == "terminal_pickup_metadata"),
        "{:?}",
        outcome.missing
    );
    assert_eq!(
        recorder.log(),
        [
            lookup_line(HUB, SESSION, None),
            format!(
                "backfill {} {} {} {} {:?} {:?}",
                uuid(HUB),
                uuid(PROJECT),
                uuid(SESSION),
                uuid(RUN),
                Some("fixture-flow"),
                Some("fixture prompt")
            ),
            activate_line(HUB, SESSION),
        ]
    );
    let stored = variables(&mut hub.client, SESSION)?;
    assert_eq!(stored.get("is_spawned_agent"), Some(&json!(true)));
    assert_eq!(stored.get(MARKER_COMPLETED), Some(&json!(true)));
    Ok(())
}

#[test]
fn a_terminal_or_absent_session_is_refused_before_any_seam() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(
        &mut hub.client,
        SESSION,
        HUB,
        "claude",
        "expired",
        json!({}),
    )?;
    let recorder = Arc::new(Recorder::new(&hub));
    let reconcile = reconcile(&hub, &recorder)?;
    let terminal = body(
        &reconcile,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;
    let absent = body(
        &reconcile,
        HookEventType::SessionStart,
        ABSENT,
        Some(EpochScope::Local),
    )?;

    assert_eq!(terminal.reason, ReconcileReason::SessionTerminal);
    assert!(!terminal.changed);
    assert_eq!(absent.reason, ReconcileReason::SessionNotFound);
    assert!(!absent.changed);
    assert_eq!(variables(&mut hub.client, SESSION)?, Map::new());
    assert!(recorder.log().is_empty(), "{:?}", recorder.log());
    Ok(())
}

#[test]
fn the_admitted_machine_bounds_every_seam() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(
        &mut hub.client,
        SESSION,
        NODE,
        "claude",
        "active",
        json!({}),
    )?;
    let recorder = Arc::new(Recorder::new(&hub));
    let reconcile = reconcile(&hub, &recorder)?;
    let local = body(
        &reconcile,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;
    let foreign = body(
        &reconcile,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Remote(uuid(FOREIGN))),
    )?;
    // The session's own machine, admitted for a project the session is not in.
    let outside = body_in(
        &reconcile,
        HookEventType::SessionStart,
        SESSION,
        OUTSIDE_PROJECT,
        Some(EpochScope::Remote(uuid(NODE))),
    )?;
    assert_eq!(local.reason, ReconcileReason::MachineMismatch);
    assert_eq!(foreign.reason, ReconcileReason::MachineMismatch);
    assert_eq!(outside.reason, ReconcileReason::MachineMismatch);
    assert!(recorder.log().is_empty(), "{:?}", recorder.log());
    assert_eq!(variables(&mut hub.client, SESSION)?, Map::new());

    // The admitted node: the lookup and the activation both take the node's machine, and the
    // settled answer repairs the session as on the hub.
    let remote = body(
        &reconcile,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Remote(uuid(NODE))),
    )?;
    assert_eq!(remote.reason, ReconcileReason::Repaired);
    let admitted = [
        lookup_line(NODE, SESSION, None),
        activate_line(NODE, SESSION),
    ];
    assert_eq!(recorder.log(), admitted);
    assert_eq!(variables(&mut hub.client, SESSION)?, repaired_default());

    // No hook scope: the stored row never supplies its own machine, so nothing is admitted.
    let unscoped = body(&reconcile, HookEventType::BeforeTool, SESSION, None)?;
    assert_eq!(unscoped, refusal(ReconcileReason::ScopeUnavailable));
    assert_eq!(recorder.log(), admitted);
    assert_eq!(variables(&mut hub.client, SESSION)?, repaired_default());
    Ok(())
}

#[test]
fn every_reconciled_event_attempts_activation_on_the_admitted_machine() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    seed_session(&mut hub.client, SECOND, NODE, "claude", "active", json!({}))?;
    let recorder = Arc::new(Recorder::new(&hub));
    let reconcile = reconcile(&hub, &recorder)?;
    let before_tool = body(
        &reconcile,
        HookEventType::BeforeTool,
        SESSION,
        Some(EpochScope::Local),
    )?;
    let before_agent = body(
        &reconcile,
        HookEventType::BeforeAgent,
        SECOND,
        Some(EpochScope::Remote(uuid(NODE))),
    )?;

    assert_eq!(before_tool.reason, ReconcileReason::Repaired);
    assert_eq!(before_agent.reason, ReconcileReason::Repaired);
    assert_eq!(variables(&mut hub.client, SESSION)?, repaired_default());
    assert_eq!(variables(&mut hub.client, SECOND)?, repaired_default());
    let activated = [
        lookup_line(HUB, SESSION, None),
        activate_line(HUB, SESSION),
        lookup_line(NODE, SECOND, None),
        activate_line(NODE, SECOND),
    ];
    assert_eq!(recorder.log(), activated);

    // A second delivery of the same admitted event finds the binding in place: it reads
    // current, calls no seam and writes nothing.
    let replayed = body(
        &reconcile,
        HookEventType::BeforeAgent,
        SECOND,
        Some(EpochScope::Remote(uuid(NODE))),
    )?;
    assert_eq!(
        replayed,
        ReconcileOutcome {
            changed: false,
            missing: Vec::new(),
            reason: ReconcileReason::Current,
        }
    );
    assert_eq!(recorder.log(), activated);
    assert_eq!(variables(&mut hub.client, SECOND)?, repaired_default());
    Ok(())
}

#[test]
fn a_held_or_failed_activation_off_session_start_writes_only_the_baseline() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    seed_session(&mut hub.client, SECOND, NODE, "claude", "active", json!({}))?;
    let mut recorder = Recorder::new(&hub);
    recorder.activations.insert(
        uuid(SESSION),
        Activation::Answer(SessionStartActivation::Held),
    );
    recorder.activations.insert(uuid(SECOND), Activation::Fail);
    let recorder = Arc::new(recorder);
    let reconcile = reconcile(&hub, &recorder)?;
    let held = body(
        &reconcile,
        HookEventType::BeforeAgent,
        SESSION,
        Some(EpochScope::Local),
    )?;
    let failed = body(
        &reconcile,
        HookEventType::BeforeTool,
        SECOND,
        Some(EpochScope::Remote(uuid(NODE))),
    )?;
    // A later admitted event retries the activation the first one could not settle.
    let retried = body(
        &reconcile,
        HookEventType::BeforeTool,
        SESSION,
        Some(EpochScope::Local),
    )?;

    assert_eq!(held.reason, ReconcileReason::ActivationIncomplete);
    assert_eq!(failed.reason, ReconcileReason::ActivationIncomplete);
    assert_eq!(retried.reason, ReconcileReason::ActivationIncomplete);
    assert_eq!(variables(&mut hub.client, SESSION)?, baseline());
    assert_eq!(variables(&mut hub.client, SECOND)?, baseline());
    assert_eq!(
        recorder.log(),
        [
            lookup_line(HUB, SESSION, None),
            activate_line(HUB, SESSION),
            lookup_line(NODE, SECOND, None),
            activate_line(NODE, SECOND),
            lookup_line(HUB, SESSION, None),
            activate_line(HUB, SESSION),
        ]
    );
    Ok(())
}

#[test]
fn an_event_the_reconcile_does_not_run_before_is_refused_before_any_seam_or_write() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    let recorder = Arc::new(Recorder::new(&hub));
    let reconcile = reconcile(&hub, &recorder)?;
    for event_type in [
        HookEventType::AfterTool,
        HookEventType::AfterAgent,
        HookEventType::Stop,
        HookEventType::SessionEnd,
    ] {
        let outcome = body(&reconcile, event_type, SESSION, Some(EpochScope::Local))?;
        assert_eq!(
            outcome,
            refusal(ReconcileReason::EventNotReconciled),
            "{event_type:?}"
        );
    }
    assert!(recorder.log().is_empty(), "{:?}", recorder.log());
    assert_eq!(variables(&mut hub.client, SESSION)?, Map::new());
    Ok(())
}

/// A refusal: nothing changed and nothing reported missing.
fn refusal(reason: ReconcileReason) -> ReconcileOutcome {
    ReconcileOutcome {
        changed: false,
        missing: Vec::new(),
        reason,
    }
}

#[test]
fn a_hook_without_machine_scope_or_project_is_refused_before_any_seam_or_write() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    // Admitted, this hub session start would look up a run, activate and write the repair.
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    let recorder = Arc::new(Recorder::new(&hub));
    let reconcile = reconcile(&hub, &recorder)?;
    let start = event(HookEventType::SessionStart);
    let unscoped = runtime().block_on(reconcile.reconcile_body(
        &start,
        uuid(SESSION),
        Some(uuid(PROJECT)),
        None,
        ample(),
    ));
    let projectless = runtime().block_on(reconcile.reconcile_body(
        &start,
        uuid(SESSION),
        None,
        Some(EpochScope::Local),
        ample(),
    ));

    assert_eq!(unscoped, Ok(refusal(ReconcileReason::ScopeUnavailable)));
    assert_eq!(projectless, Ok(refusal(ReconcileReason::ScopeUnavailable)));
    assert!(recorder.log().is_empty(), "{:?}", recorder.log());
    assert_eq!(variables(&mut hub.client, SESSION)?, Map::new());
    Ok(())
}

#[test]
fn a_held_or_failed_activation_writes_no_identity_fallback_and_no_markers() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    seed_session(&mut hub.client, SECOND, HUB, "claude", "active", json!({}))?;
    let mut recorder = Recorder::new(&hub);
    recorder.activations.insert(
        uuid(SESSION),
        Activation::Answer(SessionStartActivation::Held),
    );
    recorder.activations.insert(uuid(SECOND), Activation::Fail);
    let recorder = Arc::new(recorder);
    let reconcile = reconcile(&hub, &recorder)?;
    let held = body(
        &reconcile,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;
    let failed = body(
        &reconcile,
        HookEventType::SessionStart,
        SECOND,
        Some(EpochScope::Local),
    )?;

    assert_eq!(held.reason, ReconcileReason::ActivationIncomplete);
    assert_eq!(failed.reason, ReconcileReason::ActivationIncomplete);
    assert_eq!(variables(&mut hub.client, SESSION)?, baseline());
    assert_eq!(variables(&mut hub.client, SECOND)?, baseline());
    assert_eq!(
        recorder.log(),
        [
            lookup_line(HUB, SESSION, None),
            activate_line(HUB, SESSION),
            lookup_line(HUB, SECOND, None),
            activate_line(HUB, SECOND),
        ]
    );
    Ok(())
}

#[test]
fn active_rule_names_follow_the_stored_definition() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_definition(
        &mut hub.client,
        EXPLICIT,
        json!({"rules": ["fixture-reconcile-untagged"], "rule_selectors": {"include": []}}),
        None,
    )?;
    let identity = |agent: &str| {
        let mut stored = object(json!({
            "_agent_type": agent,
            "_active_rule_names": ["fixture-reconcile-stale"],
            "_active_skill_names": null,
            "_skill_format": null,
            "_agent_blocked_tools": [],
            "_agent_blocked_mcp_tools": [],
            "is_spawned_agent": false,
        }));
        stored.extend(baseline());
        Value::Object(stored)
    };
    seed_session(
        &mut hub.client,
        SESSION,
        HUB,
        "claude",
        "active",
        identity(EXPLICIT),
    )?;
    seed_session(
        &mut hub.client,
        SECOND,
        HUB,
        "claude",
        "active",
        identity(MISSING_SEAT),
    )?;
    let recorder = Arc::new(Recorder::new(&hub));
    let reconcile = reconcile(&hub, &recorder)?;
    body(
        &reconcile,
        HookEventType::BeforeTool,
        SESSION,
        Some(EpochScope::Local),
    )?;
    body(
        &reconcile,
        HookEventType::BeforeTool,
        SECOND,
        Some(EpochScope::Local),
    )?;

    // A stored definition: its explicit rules and every mandatory rule, sorted.
    assert_eq!(
        variables(&mut hub.client, SESSION)?.get("_active_rule_names"),
        Some(&json!([
            "fixture-reconcile-mandatory",
            "fixture-reconcile-untagged"
        ]))
    );
    // A named seat whose definition is gone fails closed: mandatory rules only.
    assert_eq!(
        variables(&mut hub.client, SECOND)?.get("_active_rule_names"),
        Some(&json!(["fixture-reconcile-mandatory"]))
    );
    assert!(
        recorder
            .log()
            .iter()
            .all(|line| !line.starts_with("activate")),
        "identity keys were present: {:?}",
        recorder.log()
    );
    Ok(())
}

#[test]
fn seams_are_awaited_outside_every_body_transaction() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    let mut recorder = Recorder::new(&hub);
    recorder.backfill_changes = true;
    recorder.lookups.insert(
        uuid(SESSION),
        AgentRunLookup::Found(RecoveredAgentRun {
            id: uuid(RUN),
            workflow_name: None,
            agent_name: None,
            prompt: None,
        }),
    );
    let recorder = Arc::new(recorder);
    body(
        &reconcile(&hub, &recorder)?,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;

    assert_eq!(recorder.open_transactions(), [0, 0, 0]);
    assert_eq!(
        variables(&mut hub.client, SESSION)?.get(MARKER_COMPLETED),
        Some(&json!(true))
    );
    Ok(())
}

#[test]
fn a_session_that_turns_terminal_during_activation_takes_no_write() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    seed_session(&mut hub.client, SECOND, HUB, "claude", "active", json!({}))?;
    let mut recorder = Recorder::new(&hub);
    for session in [SESSION, SECOND] {
        recorder.activations.insert(
            uuid(session),
            Activation::Answer(SessionStartActivation::Applied),
        );
    }
    recorder.during_activation.insert(
        uuid(SESSION),
        "UPDATE sessions SET status = 'expired' WHERE id = $1::text::uuid",
    );
    let recorder = Arc::new(recorder);
    let reconcile = reconcile(&hub, &recorder)?;
    let turned = body(
        &reconcile,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;
    let witness = body(
        &reconcile,
        HookEventType::SessionStart,
        SECOND,
        Some(EpochScope::Local),
    )?;

    assert_eq!(turned.reason, ReconcileReason::SessionTerminal);
    assert_eq!(variables(&mut hub.client, SESSION)?, Map::new());
    assert_eq!(witness.reason, ReconcileReason::Repaired);
    assert_eq!(
        variables(&mut hub.client, SECOND)?.get(MARKER_COMPLETED),
        Some(&json!(true))
    );
    Ok(())
}

#[test]
fn the_composite_runs_the_transcript_activation_first_then_the_body_even_after_it_fails()
-> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    seed_session(&mut hub.client, SESSION, HUB, "claude", "active", json!({}))?;
    let mut recorder = Recorder::new(&hub);
    recorder.first_fails = true;
    let recorder = Arc::new(recorder);
    let reconcile = reconcile(&hub, &recorder)?;
    let answer = runtime().block_on(reconcile.reconcile(
        &event(HookEventType::SessionStart),
        uuid(SESSION),
        Some(uuid(PROJECT)),
        Some(EpochScope::Local),
        ample(),
    ));

    assert_eq!(answer, Err(DriverError::SeamUnavailable));
    assert_eq!(
        recorder.log(),
        [
            "first".to_owned(),
            lookup_line(HUB, SESSION, None),
            activate_line(HUB, SESSION)
        ]
    );
    assert_eq!(variables(&mut hub.client, SESSION)?, repaired_default());
    Ok(())
}

/// How long the final write must stay pending while another transaction holds the session's
/// step lock. An unblocked final write against the isolated hub commits well inside it, so a
/// write still pending at its end is waiting on the lock.
const HELD: Duration = Duration::from_secs(2);

#[test]
fn the_final_write_waits_for_the_session_step_lock() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    // A current pipeline session reaches the final write with no step recovery before it.
    let current = Value::Object(repaired_default());
    seed_session(&mut hub.client, SESSION, HUB, "pipeline", "active", current)?;
    let recorder = Arc::new(Recorder::new(&hub));
    let reconcile = reconcile(&hub, &recorder)?;
    let event = event(HookEventType::SessionStart);
    let lock = StepInstanceMutation::new(uuid(SESSION));
    let (waited, outcome) = runtime().block_on(async {
        let mut pending = std::pin::pin!(reconcile.reconcile_body(
            &event,
            uuid(SESSION),
            Some(uuid(PROJECT)),
            Some(EpochScope::Local),
            ample(),
        ));
        let held = pending.as_mut();
        let waited = hub
            .pool
            .transaction(Some(&lock), async move |_txn| -> Result<bool> {
                Ok(tokio::time::timeout(HELD, held).await.is_err())
            })
            .await?;
        anyhow::Ok((waited, pending.await))
    })?;

    ensure!(
        waited,
        "the final write committed while another transaction held the session's step lock"
    );
    assert_eq!(
        outcome.map_err(|error| anyhow!("the reconcile body failed: {error:?}"))?,
        ReconcileOutcome {
            changed: false,
            missing: Vec::new(),
            reason: ReconcileReason::Current,
        }
    );
    assert!(recorder.log().is_empty(), "{:?}", recorder.log());
    Ok(())
}

#[test]
fn a_pipeline_session_without_identity_takes_no_default_identity_or_tool_policy() -> Result<()> {
    let Some(mut hub) = hub()? else {
        return Ok(());
    };
    // A pipeline never activates, so nothing settles its identity.
    seed_session(
        &mut hub.client,
        SESSION,
        HUB,
        "pipeline",
        "active",
        json!({}),
    )?;
    let recorder = Arc::new(Recorder::new(&hub));
    let outcome = body(
        &reconcile(&hub, &recorder)?,
        HookEventType::SessionStart,
        SESSION,
        Some(EpochScope::Local),
    )?;

    assert_eq!(outcome.reason, ReconcileReason::ActivationIncomplete);
    assert!(
        outcome.missing.iter().any(|key| key == "_agent_type"),
        "{:?}",
        outcome.missing
    );
    assert_eq!(recorder.log(), [lookup_line(HUB, SESSION, None)]);
    assert_eq!(variables(&mut hub.client, SESSION)?, baseline());
    Ok(())
}
