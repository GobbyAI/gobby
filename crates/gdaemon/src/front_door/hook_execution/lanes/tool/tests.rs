use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{PoolSettings, Transaction};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::handlers::skill_interceptor::{
    InstalledSkill, SkillInterceptionError, SkillMetadataSource,
};
use gobby_ingress::handlers::turns::project_turn_evidence;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{
    HookEventType, SessionSource, TurnDisposition, WaitKind, WaitResolution,
};
use gobby_workflows::seams::memory::ScriptedCheckout;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use super::super::{TurnComposer, composer_without_worker};
use super::*;
use crate::front_door::hook_runtime::git_operation_ownership::{
    GitOperationOwnership, GitOperationScope, HubGitOperationHost,
};
use crate::hook_edit_owners::HookEditOwner;
use crate::hook_fact_reads::HookFactReads;
use crate::hook_handlers::after_tool::AfterToolPorts;
use crate::hook_handlers::composer::tool_ports::NativeTools;
use crate::hook_handlers::shell_receipts::{
    OwnedPath, ShellCheckout, ShellEdits, ShellWriteLedger,
};
use crate::hook_handlers::tool::{BeforeToolAdmission, BeforeToolPorts, BeforeToolTurn};

const HUB: Uuid = Uuid::from_u128(0x81f6_1a00_0000_4000_8000_0000_0000_0001);
const NODE: Uuid = Uuid::from_u128(0x81f6_1a00_0000_4000_8000_0000_0000_0002);
const PROJECT: Uuid = Uuid::from_u128(0x81f6_1a00_0000_4000_8000_0000_0000_0004);
const SESSION: Uuid = Uuid::from_u128(0x81f6_1a00_0000_4000_8000_0000_0000_0005);
const MISSING_TASK: &str = "81f61a00-0000-4000-8000-0000000000ff";
const EXTERNAL: &str = "tool-lane-external";

struct NoAttribution;

impl SkillMetadataSource for NoAttribution {
    fn installed(
        &self,
        _project: Option<Uuid>,
        _require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn exclusions(
        &self,
        _session: Uuid,
        _project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl ToolAttribution for NoAttribution {
    fn resolve_project<'a>(
        &'a self,
        _cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>> {
        Box::pin(async { Ok(None) })
    }

    fn normalize<'a>(
        &'a self,
        _scope: EpochScope,
        _event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }

    fn schedule_handoff<'a>(
        &'a self,
        _owner: WakeBinding<'a>,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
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
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('81f61a00-0000-4000-8000-000000000003', 'tool-lane@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES
            ('81f61a00-0000-4000-8000-000000000001', '81f61a00-0000-4000-8000-000000000003'),
            ('81f61a00-0000-4000-8000-000000000002', '81f61a00-0000-4000-8000-000000000003');
         INSERT INTO projects (id, name) VALUES
            ('81f61a00-0000-4000-8000-000000000004', 'tool-lane-fixture');
         INSERT INTO sessions
            (id, external_id, machine_id, source, project_id, status, session_type)
         VALUES ('81f61a00-0000-4000-8000-000000000005', 'tool-lane-external',
            '81f61a00-0000-4000-8000-000000000001', 'codex',
            '81f61a00-0000-4000-8000-000000000004', 'active', 'terminal');",
    )?;
    Ok(database)
}

/// Run one case on a fresh migrated database with the session's variables seeded.
fn with_pool<F>(seeded: Value, case: F) -> anyhow::Result<()>
where
    F: AsyncFnOnce(&Arc<Pool>) -> anyhow::Result<()>,
{
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-tool-lane-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            pool.get()
                .await?
                .execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                    &[&SESSION, &seeded],
                )
                .await?;
            case(&pool).await
        })
}

async fn variables(pool: &Pool) -> anyhow::Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&SESSION],
        )
        .await?;
    Ok(row.try_get(0)?)
}

fn tool_event(kind: HookEventType, data: Value) -> HookEvent {
    HookEvent {
        event_type: kind,
        source: SessionSource::Codex,
        session_id: EXTERNAL.into(),
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: data.as_object().cloned().unwrap_or_default(),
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

fn owner() -> WakeBinding<'static> {
    WakeBinding {
        session: SESSION,
        scope: HookMutationScope {
            machine_id: HUB,
            project_id: PROJECT,
        },
        source: "codex",
        external_id: EXTERNAL,
    }
}

fn services(pool: &Pool, execution_machine: Uuid) -> LaneToolServices<'_> {
    LaneToolServices {
        pool,
        execution_machine,
        attribution: &NoAttribution,
    }
}

#[test]
fn task_binding_start_records_a_pending_call_that_completion_settles() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let lane = services(pool, HUB);
        let before = tool_event(
            HookEventType::BeforeTool,
            json!({"tool_name": "Read", "verification_execution_id": "call"}),
        );
        let after = tool_event(
            HookEventType::AfterTool,
            json!({"tool_name": "Read", "verification_execution_id": "call"}),
        );

        assert!(lane.task_binding(owner(), &before, true).await.is_ok());
        let started = variables(pool).await?;
        assert_eq!(started["task_tool_bindings"]["codex:call"]["pending"], true);
        assert_eq!(
            started["task_tool_bindings"]["codex:call"]["tool_name"],
            "Read"
        );

        assert!(lane.task_binding(owner(), &after, false).await.is_ok());
        let settled = variables(pool).await?;
        assert_eq!(
            settled["task_tool_bindings"]["codex:call"]["pending"],
            false
        );
        Ok(())
    })
}

#[test]
fn task_binding_start_refuses_native_agents_that_lost_their_claim() -> anyhow::Result<()> {
    let seeded = json!({
        "claimed_tasks": {"kept": {}},
        "task_tool_bindings": {
            "codex:stale-b": {"pending": true, "tool_name": "Agent", "task_id": "lost"},
            "codex:stale-a": {"pending": true, "tool_name": "Task", "task_id": "gone"},
            "codex:kept": {"pending": true, "tool_name": "Task", "task_id": "kept"}
        }
    });
    let unchanged = seeded.clone();
    with_pool(seeded, async |pool| {
        let mut before = tool_event(
            HookEventType::BeforeTool,
            json!({"tool_name": "Edit", "verification_execution_id": "new"}),
        );
        before
            .metadata
            .insert("_native_subagent_binding".into(), json!(true));

        match services(pool, HUB)
            .task_binding(owner(), &before, true)
            .await
        {
            Err(BeforeToolOwnershipError::Refused(reason)) => assert_eq!(
                reason,
                "Native agent calls codex:stale-a, codex:stale-b lost task ownership; use \
                 claim_task to restore ownership or stop the native agent before retrying its \
                 edit."
            ),
            other => anyhow::bail!("expected the stale-agent refusal, got {other:?}"),
        }
        assert_eq!(variables(pool).await?, unchanged);
        Ok(())
    })
}

#[test]
fn task_binding_start_refuses_a_selected_task_that_does_not_exist() -> anyhow::Result<()> {
    let seeded = json!({
        "claimed_tasks": {MISSING_TASK: {}},
        "task_selection_history": [
            {"epoch": "1969-12-31T23:59:59+00:00", "task_id": MISSING_TASK}
        ]
    });
    let unchanged = seeded.clone();
    with_pool(seeded, async |pool| {
        let before = tool_event(
            HookEventType::BeforeTool,
            json!({"tool_name": "Read", "verification_execution_id": "call"}),
        );

        match services(pool, HUB)
            .task_binding(owner(), &before, true)
            .await
        {
            Err(BeforeToolOwnershipError::Refused(reason)) => {
                assert_eq!(reason, format!("Task {MISSING_TASK} not found"));
            }
            other => anyhow::bail!("expected the missing-task refusal, got {other:?}"),
        }
        assert_eq!(variables(pool).await?, unchanged);
        Ok(())
    })
}

#[test]
fn task_binding_start_on_another_execution_machine_is_a_handler_error() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let before = tool_event(
            HookEventType::BeforeTool,
            json!({"tool_name": "Read", "verification_execution_id": "call"}),
        );

        match services(pool, NODE)
            .task_binding(owner(), &before, true)
            .await
        {
            Err(BeforeToolOwnershipError::Handler(HandlerError::Handler { message })) => {
                assert_eq!(message, SNAPSHOT_UNAVAILABLE);
            }
            other => anyhow::bail!("expected the snapshot handler error, got {other:?}"),
        }
        assert_eq!(variables(pool).await?, json!({}));
        Ok(())
    })
}

/// Stricter than Python: the session moved, or took another identity, between its admission
/// and the call, so the call is refused and nothing is written.
#[test]
fn task_binding_start_refuses_a_session_that_no_longer_matches_its_admission() -> anyhow::Result<()>
{
    for change in [
        "project_id = '81f61a00-0000-4000-8000-000000000006'",
        "source = 'claude'",
        "external_id = 'another-external'",
    ] {
        with_pool(json!({}), async |pool| {
            pool.get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO projects (id, name) VALUES
                        ('81f61a00-0000-4000-8000-000000000006', 'tool-lane-destination');
                     UPDATE sessions SET {change} WHERE id = '{SESSION}';"
                ))
                .await?;
            let before = tool_event(
                HookEventType::BeforeTool,
                json!({"tool_name": "Read", "verification_execution_id": "call"}),
            );

            match services(pool, HUB)
                .task_binding(owner(), &before, true)
                .await
            {
                Err(BeforeToolOwnershipError::Handler(HandlerError::Handler { message })) => {
                    assert_eq!(message, SNAPSHOT_UNAVAILABLE, "{change}");
                }
                other => anyhow::bail!("{change}: expected the handler error, got {other:?}"),
            }
            assert_eq!(variables(pool).await?, json!({}), "{change}");
            Ok(())
        })?;
    }
    Ok(())
}

#[derive(Clone, Default)]
struct LogOutput(Arc<Mutex<Vec<u8>>>);

impl io::Write for LogOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("log").write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Break the variables store, run one binding call and hold its log to one value-safe line.
fn store_failure_warns_once(kind: HookEventType, start: bool) -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        // Only the login role owns the table; the pool discards a session left outside its role.
        pool.get()
            .await?
            .batch_execute(
                "RESET ROLE; DROP TABLE session_variables CASCADE; SET ROLE gobby_daemon_runtime",
            )
            .await?;
        let event = tool_event(
            kind,
            json!({
                "tool_name": "private-tool",
                "tool_input": {"command": "private-command"},
                "verification_execution_id": "private-call"
            }),
        );
        let output = LogOutput::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer({
                let output = output.clone();
                move || output.clone()
            })
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let answer = services(pool, HUB)
            .task_binding(owner(), &event, start)
            .await;
        drop(guard);

        match answer {
            Err(BeforeToolOwnershipError::Handler(HandlerError::Handler { message })) => {
                assert_eq!(message, STORE_UNAVAILABLE);
            }
            other => anyhow::bail!("expected the store handler error, got {other:?}"),
        }
        let logged = String::from_utf8(output.0.lock().expect("log").clone())?;
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 1, "{logged}");
        assert!(lines[0].contains("WARN"), "{logged}");
        assert!(
            lines[0].contains("Failed to update the task tool binding"),
            "{logged}"
        );
        assert!(
            lines[0].contains(&format!("session_id={SESSION}")),
            "{logged}"
        );
        // The class is PostgreSQL's code for the missing table, never its message.
        assert!(lines[0].contains("error_class="), "{logged}");
        assert!(lines[0].contains("SQLSTATE 42P01"), "{logged}");
        for private in [
            "session_variables",
            "does not exist",
            "statement failed",
            "SELECT",
            "private-",
            EXTERNAL,
        ] {
            assert!(!logged.contains(private), "{private}: {logged}");
        }
        Ok(())
    })
}

#[test]
fn task_binding_start_store_failure_warns_once_without_the_error() -> anyhow::Result<()> {
    store_failure_warns_once(HookEventType::BeforeTool, true)
}

#[test]
fn task_binding_completion_store_failure_warns_once_without_the_error() -> anyhow::Result<()> {
    store_failure_warns_once(HookEventType::AfterTool, false)
}

/// Types an absent receipt owner; a call through it would be a shell write nobody owns.
struct NoLedger;

impl ShellWriteLedger for NoLedger {
    async fn claimed_paths(
        &self,
        _: &Transaction<'_>,
        _: ShellCheckout<'_>,
    ) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        anyhow::bail!("no ledger is bound")
    }

    async fn held_paths(
        &self,
        _: &Transaction<'_>,
        _: ShellCheckout<'_>,
        _: &BTreeSet<String>,
    ) -> anyhow::Result<BTreeSet<String>> {
        anyhow::bail!("no ledger is bound")
    }

    async fn record(&self, _: &Transaction<'_>, _: ShellEdits<'_>) -> anyhow::Result<()> {
        anyhow::bail!("no ledger is bound")
    }
}

/// A turn composer double: it records each resumed turn and opened wait, and refuses the rest.
#[derive(Default)]
struct RecordedTurns {
    calls: Mutex<Vec<TurnCall>>,
    refuses: bool,
}

/// One recorded call: the whole binding, then what the tool hook passed.
#[derive(Debug, PartialEq)]
struct TurnCall {
    binding: (Uuid, Uuid, Uuid, String, String),
    step: TurnStep,
    evidence: TurnEvidence,
}

#[derive(Debug, PartialEq)]
enum TurnStep {
    Enter(WaitKind, String),
    Resume(Option<ResumedTool>),
}

impl RecordedTurns {
    fn record(
        &self,
        binding: WakeBinding<'_>,
        step: TurnStep,
        evidence: TurnEvidence,
    ) -> BoxFut<'static, anyhow::Result<()>> {
        self.calls.lock().expect("calls").push(TurnCall {
            binding: (
                binding.session,
                binding.scope.machine_id,
                binding.scope.project_id,
                binding.source.into(),
                binding.external_id.into(),
            ),
            step,
            evidence,
        });
        let refuses = self.refuses;
        Box::pin(async move {
            anyhow::ensure!(!refuses, "private composer error");
            Ok(())
        })
    }

    fn taken(&self) -> Vec<TurnCall> {
        std::mem::take(&mut *self.calls.lock().expect("calls"))
    }
}

fn unexpected<'a, T: 'a>() -> BoxFut<'a, anyhow::Result<T>> {
    Box::pin(async { anyhow::bail!("a tool hook only resumes turns and opens waits") })
}

impl TurnComposer for RecordedTurns {
    fn submitted<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn queued_submitted<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn clear_submit<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn open_wait<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn close_wait<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn hold<'a>(&'a self, _: WakeBinding<'a>, _: BlockReason) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn begin<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<Option<TurnTransition>>> {
        unexpected()
    }

    fn resume<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        evidence: TurnEvidence,
        tool: Option<ResumedTool>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.record(binding, TurnStep::Resume(tool), evidence)
    }

    fn end<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: TurnDisposition,
        _: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn enter<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        kind: WaitKind,
        token: &'a str,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        self.record(binding, TurnStep::Enter(kind, token.into()), evidence)
    }

    fn resolve<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a str,
        _: WaitResolution,
        _: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn generation<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<Option<i64>>> {
        unexpected()
    }
}

/// Run `case` over the tool ports with no receipt owner.
async fn with_tools<T>(
    pool: &Arc<Pool>,
    turns: &dyn TurnComposer,
    binding: Option<WakeBinding<'_>>,
    execution_id: Option<&str>,
    case: impl AsyncFnOnce(&NativeTools<'_, ScriptedCheckout, NoLedger>) -> T,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    let edits = HookEditOwner::new(Arc::clone(pool), ScriptedCheckout::default, None);
    let reads = HookFactReads::new(
        Arc::clone(pool),
        EpochScope::Local,
        PROJECT,
        SESSION,
        Some(HUB),
        deadline,
        ScriptedCheckout::default,
    );
    let git = HubGitOperationHost::new(
        Arc::clone(pool),
        &reads,
        GitOperationScope {
            session_id: SESSION,
            machine_id: HUB,
        },
        deadline,
    );
    let services = services(pool, HUB);
    let tools = NativeTools {
        pool,
        turns,
        edits: &edits,
        receipts: None,
        git: GitOperationOwnership::new(&git),
        services: &services,
        skills: &NoAttribution,
        catalog: "{}",
        admission: BeforeToolAdmission {
            session_id: Some(SESSION),
            execution_id: execution_id.map(str::to_owned),
            ..BeforeToolAdmission::default()
        },
        binding,
        epoch: EpochScope::Local,
        deadline,
    };
    case(&tools).await
}

/// The answers of the four shell receipt ports, in delivery order, with no receipt owner.
async fn answers_without_receipts(
    pool: &Arc<Pool>,
    binding: Option<WakeBinding<'_>>,
) -> [(&'static str, Result<Option<String>, HandlerError>); 4] {
    let data = json!({"tool_name": "Bash", "tool_input": {"command": "true"}});
    let before = tool_event(HookEventType::BeforeTool, data.clone());
    let after = tool_event(HookEventType::AfterTool, data);
    let session = SESSION.to_string();
    let turns = RecordedTurns::default();
    with_tools(pool, &turns, binding, Some("call"), async |tools| {
        [
            (
                "begin",
                tools
                    .begin_shell_receipt(&before, SESSION)
                    .await
                    .map(|()| None),
            ),
            ("job_tree", tools.receipt_job_tree(&after, &session).await),
            (
                "record",
                tools
                    .record_worktree_shell_writes(&after, &session, None)
                    .await
                    .map(|()| None),
            ),
            (
                "adopt",
                tools
                    .adopt_shell_writes(&after, &session, None)
                    .await
                    .map(|()| None),
            ),
        ]
    })
    .await
}

#[test]
fn absent_receipt_owner_leaves_shell_receipts_untouched() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        assert_eq!(
            answers_without_receipts(pool, Some(owner())).await,
            ["begin", "job_tree", "record", "adopt"].map(|port| (port, Ok(None)))
        );
        assert_eq!(variables(pool).await?, json!({}));
        Ok(())
    })
}

#[test]
fn absent_receipt_owner_still_requires_the_admitted_session() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        for (port, answer) in answers_without_receipts(pool, None).await {
            assert!(
                matches!(answer, Err(HandlerError::SeamUnavailable { .. })),
                "{port}: {answer:?}"
            );
        }
        Ok(())
    })
}

/// A tool call whose wait token is its own, apart from the execution id.
fn waiting_event(wait_token: Option<&str>) -> HookEvent {
    let mut event = tool_event(HookEventType::BeforeTool, json!({"tool_name": "Read"}));
    event.lifecycle.wait_token = wait_token.map(str::to_owned);
    event
}

/// Ask for one turn transition: its answer, and the composer calls it made.
async fn transition(
    pool: &Arc<Pool>,
    turns: &RecordedTurns,
    binding: Option<WakeBinding<'_>>,
    execution_id: Option<&str>,
    wait_token: Option<&str>,
    turn: BeforeToolTurn,
) -> (Result<(), HandlerError>, Vec<TurnCall>) {
    let event = waiting_event(wait_token);
    let answer = with_tools(pool, turns, binding, execution_id, async |tools| {
        tools.transition_turn(&event, SESSION, turn).await
    })
    .await;
    (answer, turns.taken())
}

/// The turn reaches the composer once, with the admitted binding and evidence naming this call.
fn reaches_the_composer_once(turn: BeforeToolTurn, step: TurnStep) -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns::default();
        let (answer, calls) = transition(
            pool,
            &turns,
            Some(owner()),
            Some("call"),
            Some("wait"),
            turn,
        )
        .await;
        assert_eq!(
            calls,
            [TurnCall {
                binding: (SESSION, HUB, PROJECT, "codex".into(), EXTERNAL.into()),
                step,
                evidence: TurnEvidence {
                    source: "codex".into(),
                    generation: None,
                    provider_turn_key: None,
                    request_id: Some("call".into()),
                    cursor: None,
                    event_time: DateTime::UNIX_EPOCH,
                },
            }]
        );
        assert_eq!(answer, Ok(()));
        Ok(())
    })
}

#[test]
fn a_tool_wait_opens_through_the_turn_composer() -> anyhow::Result<()> {
    reaches_the_composer_once(
        BeforeToolTurn::EnterWait(WaitKind::Approval),
        TurnStep::Enter(WaitKind::Approval, "wait".into()),
    )
}

async fn session_status(pool: &Pool) -> anyhow::Result<String> {
    let row = pool
        .get()
        .await?
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&SESSION])
        .await?;
    Ok(row.try_get(0)?)
}

#[test]
fn a_tool_wait_closes_with_the_token_its_answer_carries() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = composer_without_worker(Arc::clone(pool), Arc::new(|_| {}));
        let event = waiting_event(Some("wait"));
        let wait = BeforeToolTurn::EnterWait(WaitKind::Approval);
        let answer = with_tools(pool, &turns, Some(owner()), Some("call"), async |tools| {
            tools.transition_turn(&event, SESSION, wait).await
        })
        .await;
        assert_eq!(answer, Ok(()));
        assert_eq!(session_status(pool).await?, "awaiting_approval");

        let evidence = project_turn_evidence(&event).expect("turn evidence");
        turns
            .resolve(owner(), "wait", WaitResolution::Resumed, evidence)
            .await?;
        assert_eq!(session_status(pool).await?, "active");
        Ok(())
    })
}

#[test]
fn a_tool_wait_without_its_token_never_reaches_the_composer() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns::default();
        let wait = BeforeToolTurn::EnterWait(WaitKind::Approval);
        let (answer, calls) =
            transition(pool, &turns, Some(owner()), Some("call"), None, wait).await;
        assert!(
            matches!(answer, Err(HandlerError::SeamUnavailable { .. })),
            "{answer:?}"
        );
        assert_eq!(calls, []);
        Ok(())
    })
}

#[test]
fn a_tool_start_resumes_through_the_turn_composer() -> anyhow::Result<()> {
    reaches_the_composer_once(
        BeforeToolTurn::Start,
        TurnStep::Resume(Some(ResumedTool::Start)),
    )
}

#[test]
fn a_tool_finish_resumes_through_the_turn_composer() -> anyhow::Result<()> {
    reaches_the_composer_once(
        BeforeToolTurn::Finish,
        TurnStep::Resume(Some(ResumedTool::Finish)),
    )
}

#[test]
fn a_refusing_turn_composer_fails_each_tool_turn_without_its_error() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns {
            refuses: true,
            ..RecordedTurns::default()
        };
        for turn in [
            BeforeToolTurn::Finish,
            BeforeToolTurn::Start,
            BeforeToolTurn::EnterWait(WaitKind::Input),
        ] {
            let (answer, _) = transition(
                pool,
                &turns,
                Some(owner()),
                Some("call"),
                Some("wait"),
                turn,
            )
            .await;
            let Err(HandlerError::SeamUnavailable { message }) = answer else {
                anyhow::bail!("{turn:?}: expected a refusal, got {answer:?}");
            };
            assert_eq!(message, "Scoped tool hook owner unavailable", "{turn:?}");
        }
        Ok(())
    })
}

#[test]
fn a_tool_turn_without_its_admission_never_reaches_the_composer() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns::default();
        let wait = BeforeToolTurn::EnterWait(WaitKind::Approval);
        for (binding, execution_id, turn) in [
            (None, Some("call"), BeforeToolTurn::Start),
            (None, Some("call"), BeforeToolTurn::Finish),
            (None, Some("call"), wait),
            (Some(owner()), None, wait),
        ] {
            let (answer, calls) =
                transition(pool, &turns, binding, execution_id, Some("wait"), turn).await;
            assert!(
                matches!(answer, Err(HandlerError::SeamUnavailable { .. })),
                "{turn:?}: {answer:?}"
            );
            assert_eq!(calls, [], "{turn:?}");
        }
        Ok(())
    })
}
