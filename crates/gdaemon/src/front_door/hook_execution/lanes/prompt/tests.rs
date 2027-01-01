//! RED-A port rows for the prompt lane's agent prompt effects (A5 and the cross-lane
//! delegations), on a migrated run database on the isolated test hub. Synthetic rows only.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{
    HookEvent, HookEventType, SessionSource, TurnDisposition, WaitKind, WaitResolution,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::effects::PromptEffects;
use crate::front_door::hook_execution::lanes::{BackgroundWaits, TurnComposer};
use crate::hook_handlers::composer::agent_ports::AgentPromptEffects;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

const OWNER: &str = "4a5f0000-0000-4000-8000-000000000001";
const HUB: &str = "4a5f0000-0000-4000-8000-000000000002";
const FOREIGN: &str = "4a5f0000-0000-4000-8000-000000000003";
const PROJECT: &str = "4a5f0000-0000-4000-8000-000000000004";
const SESSION: &str = "4a5f0000-0000-4000-8000-000000000005";
const TASK: &str = "4a5f0000-0000-4000-8000-000000000006";
const OTHER: &str = "4a5f0000-0000-4000-8000-000000000007";
const EXTERNAL: &str = "prompt-lane-external";
/// Synthetic checkout roots with no symlinks, so realpath leaves them unchanged.
const OWNED_ROOT: &str = "/prompt-lane-fixture/owned-checkout";
const FOREIGN_ROOT: &str = "/prompt-lane-fixture/foreign-checkout";
/// 2026-01-01T00:00:00Z, the synthetic turn start.
const STARTED: i64 = 1_767_225_600;

struct Fixture {
    database: RunDatabase,
    pool: Pool,
}

fn fixture(source: &str) -> Result<Fixture> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('{OWNER}', 'prompt-lane@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES ('{HUB}', '{OWNER}'),
            ('{FOREIGN}', '{OWNER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'prompt-lane-fixture');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id)
            VALUES ('{SESSION}', '{EXTERNAL}', '{HUB}', '{source}', '{PROJECT}');"
    ))?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-prompt-lane-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    Ok(Fixture { database, pool })
}

impl Fixture {
    fn execute(&self, sql: &str) -> Result<()> {
        connect_readwrite_without_grant(self.database.url())?.batch_execute(sql)?;
        Ok(())
    }

    fn seed(&self, variables: Value) -> Result<()> {
        self.execute(&format!(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ('{SESSION}', '{variables}'::jsonb)"
        ))
    }

    fn variables(&self) -> Result<Map<String, Value>> {
        let mut admin = connect_readwrite_without_grant(self.database.url())?;
        let rows = admin.query(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?;
        Ok(match rows.first() {
            Some(row) => serde_json::from_str(&row.get::<_, String>(0))?,
            None => Map::new(),
        })
    }
}

fn uuid(id: &str) -> Result<Uuid> {
    Ok(Uuid::parse_str(id)?)
}

fn binding(machine: &str, source: &'static str) -> Result<WakeBinding<'static>> {
    Ok(WakeBinding {
        session: uuid(SESSION)?,
        scope: HookMutationScope {
            machine_id: uuid(machine)?,
            project_id: uuid(PROJECT)?,
        },
        source,
        external_id: EXTERNAL,
    })
}

fn event(source: SessionSource, data: Value) -> Result<HookEvent> {
    let Value::Object(data) = data else {
        anyhow::bail!("event data is an object");
    };
    Ok(HookEvent {
        event_type: HookEventType::BeforeAgent,
        session_id: EXTERNAL.to_owned(),
        source,
        timestamp: time::OffsetDateTime::from_unix_timestamp(STARTED)?,
        data,
        machine_id: Some(HUB.to_owned()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_owned()),
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    })
}

/// Records each cross-lane port call by name and session; `fail` makes every call fail.
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<(&'static str, Uuid)>>,
    submitted_at: Mutex<Vec<DateTime<Utc>>>,
    fail: bool,
}

impl Recorder {
    fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<(&'static str, Uuid)> {
        self.calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
    }

    fn note(&self, name: &'static str, binding: WakeBinding<'_>) -> anyhow::Result<()> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push((name, binding.session));
        }
        if self.fail {
            anyhow::bail!("synthetic {name} failure");
        }
        Ok(())
    }

    fn done<'a>(&'a self, name: &'static str, binding: WakeBinding<'a>) -> BoxFut<'a, Result<()>> {
        let result = self.note(name, binding);
        Box::pin(async move { result })
    }
}

impl TurnComposer for Recorder {
    fn submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        at: DateTime<Utc>,
    ) -> BoxFut<'a, Result<()>> {
        if let Ok(mut times) = self.submitted_at.lock() {
            times.push(at);
        }
        self.done("submitted", binding)
    }

    fn queued_submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _consumed_at: DateTime<Utc>,
    ) -> BoxFut<'a, Result<()>> {
        self.done("queued_submitted", binding)
    }

    fn clear_submit<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, Result<()>> {
        self.done("clear_submit", binding)
    }

    fn open_wait<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, Result<()>> {
        self.done("open_wait", binding)
    }

    fn close_wait<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _resolution: WaitResolution,
    ) -> BoxFut<'a, Result<()>> {
        self.done("close_wait", binding)
    }

    fn hold<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _reason: BlockReason,
    ) -> BoxFut<'a, Result<()>> {
        self.done("hold", binding)
    }

    fn begin<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<Option<TurnTransition>>> {
        let result = self.note("begin", binding).map(|()| None);
        Box::pin(async move { result })
    }

    fn resume<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _evidence: TurnEvidence,
        _tool: Option<ResumedTool>,
    ) -> BoxFut<'a, Result<()>> {
        self.done("resume", binding)
    }

    fn end<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _disposition: TurnDisposition,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<()>> {
        self.done("end", binding)
    }

    fn enter<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _kind: WaitKind,
        _token: &'a str,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<()>> {
        self.done("enter", binding)
    }

    fn resolve<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        _token: &'a str,
        _resolution: WaitResolution,
        _evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<()>> {
        self.done("resolve", binding)
    }

    fn generation<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, Result<Option<i64>>> {
        let result = self.note("generation", binding).map(|()| None);
        Box::pin(async move { result })
    }
}

impl BackgroundWaits for Recorder {
    fn clear<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, Result<(), HandlerError>> {
        let result =
            self.note("clear_background_waits", binding)
                .map_err(|err| HandlerError::Handler {
                    message: err.to_string(),
                });
        Box::pin(async move { result })
    }
}

fn run<T>(future: impl Future<Output = T>) -> Result<T> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future))
}

fn effects<'a>(fixture: &'a Fixture, ports: &'a Recorder) -> PromptEffects<'a> {
    PromptEffects {
        pool: &fixture.pool,
        turns: ports,
        waits: ports,
    }
}

// A5, Python TaskToolBindings.begin_turn (task_tool_bindings.py:234-249): a Codex prompt with a
// turn id opens the session's task tool turn with all four keys. selection_count counts the
// prior selections; with no registered checkout, checkout_tasks is empty.
#[test]
fn a_codex_prompt_with_a_turn_id_opens_the_task_tool_turn() -> Result<()> {
    let fixture = fixture("codex")?;
    fixture.seed(json!({"task_selection_history": [
        {"epoch": "2025-12-30T00:00:00+00:00", "task_id": TASK},
        {"epoch": "2025-12-31T00:00:00+00:00", "task_id": OTHER}
    ]}))?;
    let ports = Recorder::default();
    let event = event(
        SessionSource::Codex,
        json!({"prompt": "work", "turn_id": "turn-1"}),
    )?;
    run(effects(&fixture, &ports).bind_task_turn(binding(HUB, "codex")?, &event))??;
    let variables = fixture.variables()?;
    let turn = variables
        .get("task_tool_turn")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("no task_tool_turn in {variables:?}"))?;
    assert_eq!(turn.get("turn_id"), Some(&json!("turn-1")));
    assert_eq!(turn.get("started_at"), Some(&json!(STARTED as f64)));
    assert_eq!(turn.get("selection_count"), Some(&json!(2)));
    assert_eq!(turn.get("checkout_tasks"), Some(&json!({})));
    assert_eq!(turn.len(), 4, "{turn:?}");
    assert!(ports.calls().is_empty(), "A5 calls no cross-lane port");
    Ok(())
}

// A5 checkout freeze, Python checkout_task_selections (checkout_task_attribution.py:32-59): a
// registered checkout owned by a claimed task maps its root to that owner, and one owned by an
// unclaimed task maps to null. hook_edit_owners/ledger.rs reads this map.
#[test]
fn a_task_turn_freezes_the_claimed_owner_of_each_registered_checkout() -> Result<()> {
    let fixture = fixture("codex")?;
    fixture.execute(&format!(
        "INSERT INTO tasks (id, project_id, title) VALUES
            ('{TASK}', '{PROJECT}', 'claimed fixture'), ('{OTHER}', '{PROJECT}', 'other fixture');
         INSERT INTO worktrees (id, project_id, machine_id, worktree_path, task_id) VALUES
            (gen_random_uuid(), '{PROJECT}', '{HUB}', '{OWNED_ROOT}', '{TASK}'),
            (gen_random_uuid(), '{PROJECT}', '{HUB}', '{FOREIGN_ROOT}', '{OTHER}');"
    ))?;
    fixture.seed(json!({"claimed_tasks": {TASK: "#7"}}))?;
    let ports = Recorder::default();
    let event = event(
        SessionSource::Codex,
        json!({"prompt": "work", "turn_id": "turn-1"}),
    )?;
    run(effects(&fixture, &ports).bind_task_turn(binding(HUB, "codex")?, &event))??;
    let variables = fixture.variables()?;
    let checkouts = variables
        .get("task_tool_turn")
        .and_then(|turn| turn.get("checkout_tasks")?.as_str());
    assert_eq!(
        checkouts.and_then(|key| variables.get("task_tool_checkout_maps")?.get(key)),
        Some(&json!({OWNED_ROOT: TASK, FOREIGN_ROOT: null})),
        "{variables:?}"
    );
    Ok(())
}

// A5 guard: no write unless the source is Codex and the turn id is truthy.
#[test]
fn a_prompt_without_a_codex_turn_id_writes_no_task_tool_turn() -> Result<()> {
    for (source, wire, data) in [
        (
            SessionSource::Claude,
            "claude",
            json!({"prompt": "work", "turn_id": "turn-1"}),
        ),
        (SessionSource::Codex, "codex", json!({"prompt": "work"})),
        (
            SessionSource::Codex,
            "codex",
            json!({"prompt": "work", "turn_id": ""}),
        ),
    ] {
        let fixture = fixture(wire)?;
        let ports = Recorder::default();
        let event = event(source, data)?;
        run(effects(&fixture, &ports).bind_task_turn(binding(HUB, wire)?, &event))??;
        assert_eq!(fixture.variables()?.get("task_tool_turn"), None, "{wire}");
    }
    Ok(())
}

// A5 contract (L1a #26890): begin_turn runs on the binding's admitted execution machine. A
// result that writes nothing (here CheckoutSnapshotUnavailable on a foreign machine) is logged
// and the prompt continues: the port answers Ok and nothing is written.
#[test]
fn a_task_turn_that_cannot_bind_writes_nothing_and_continues() -> Result<()> {
    let fixture = fixture("codex")?;
    let ports = Recorder::default();
    let event = event(
        SessionSource::Codex,
        json!({"prompt": "work", "turn_id": "turn-1"}),
    )?;
    run(effects(&fixture, &ports).bind_task_turn(binding(FOREIGN, "codex")?, &event))??;
    assert_eq!(fixture.variables()?.get("task_tool_turn"), None);
    Ok(())
}

// Stricter than Python: a session that moved to another project of the same machine, or took
// another identity, after its admission opens no turn.
#[test]
fn a_task_turn_whose_session_left_its_admission_writes_nothing() -> Result<()> {
    for change in [
        "project_id = '4a5f0000-0000-4000-8000-000000000008'",
        "source = 'claude'",
        "external_id = 'another-external'",
    ] {
        let fixture = fixture("codex")?;
        fixture.execute(&format!(
            "INSERT INTO projects (id, name) VALUES
                ('4a5f0000-0000-4000-8000-000000000008', 'prompt-lane-destination');
             UPDATE sessions SET {change} WHERE id = '{SESSION}';"
        ))?;
        let ports = Recorder::default();
        let event = event(
            SessionSource::Codex,
            json!({"prompt": "work", "turn_id": "turn-1"}),
        )?;
        run(effects(&fixture, &ports).bind_task_turn(binding(HUB, "codex")?, &event))??;
        assert_eq!(fixture.variables()?.get("task_tool_turn"), None, "{change}");
    }
    Ok(())
}

// A2/B6 delegation: the composer submit goes to the turn reducer lane's port, bound to the
// admitted session, and nothing else is called.
#[test]
fn the_composer_submit_goes_to_the_turn_composer_port() -> Result<()> {
    let fixture = fixture("claude")?;
    let ports = Recorder::default();
    let event = event(SessionSource::Claude, json!({"prompt": "work"}))?;
    run(effects(&fixture, &ports).composer_submitted(binding(HUB, "claude")?, &event))??;
    assert_eq!(ports.calls(), vec![("submitted", uuid(SESSION)?)]);
    let raised_at = DateTime::from_timestamp(STARTED, 0).context("the event's time")?;
    assert_eq!(
        *ports.submitted_at.lock().expect("submit times"),
        [raised_at],
        "the record carries the time of the hook, not of its delivery"
    );

    let failing = Recorder::failing();
    let result =
        run(effects(&fixture, &failing).composer_submitted(binding(HUB, "claude")?, &event))?;
    assert!(
        result.is_err(),
        "a reducer failure surfaces to the handler's best effort"
    );
    Ok(())
}

// A7 delegation: background waits are cleared through the subagent lane's port.
#[test]
fn background_waits_clear_through_the_subagent_port() -> Result<()> {
    let fixture = fixture("claude")?;
    let ports = Recorder::default();
    run(effects(&fixture, &ports).clear_background_waits(binding(HUB, "claude")?))??;
    assert_eq!(
        ports.calls(),
        vec![("clear_background_waits", uuid(SESSION)?)]
    );

    let failing = Recorder::failing();
    let result = run(effects(&fixture, &failing).clear_background_waits(binding(HUB, "claude")?))?;
    assert!(
        result.is_err(),
        "a clearing failure surfaces to the handler's best effort"
    );
    Ok(())
}
