use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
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
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::event::{
    HookDecision, HookEventType, HookResponse, SessionSource, TurnDisposition, WaitKind,
    WaitResolution,
};
use gobby_workflows::seams::memory::ScriptedCheckout;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use super::super::super::failures;
#[cfg(unix)]
use super::super::tool_attribution::LaneShellLedger;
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
    OwnedPath, ShellCheckout, ShellEdits, ShellReceiptOwner, ShellWriteLedger,
};
use crate::hook_handlers::tool::{BeforeToolAdmission, BeforeToolPorts, BeforeToolTurn};

#[cfg(unix)]
mod checkout_waits;
mod owner_failures;
#[cfg(unix)]
mod shell_cutoff;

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

/// The door's answer to `error` with time left in the delivery.
async fn failed_pass(
    pool: &Pool,
    event: &HookEvent,
    session: Option<Uuid>,
    error: DriverError,
) -> anyhow::Result<HookResponse> {
    let deadline = Instant::now() + Duration::from_secs(60);
    Ok(failures::failed_pass(pool, event, session, deadline, error).await?)
}

#[test]
fn stop_state_load_failure_continues_and_records_the_failure() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let mut decisions = Vec::new();
        for kind in [
            HookEventType::Stop,
            HookEventType::StopFailure,
            HookEventType::BeforeTool,
            HookEventType::PermissionRequest,
        ] {
            let event = tool_event(kind, json!({}));
            let response =
                failed_pass(pool, &event, Some(SESSION), DriverError::StopLoadFailure).await?;
            decisions.push(response.decision);
        }
        let rows = pool
            .get()
            .await?
            .query(
                "SELECT result, reason FROM workflow_audit_log WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        assert_eq!(rows.len(), 4);
        let mut results = Vec::new();
        for row in rows {
            let reason: String = row.try_get("reason")?;
            assert!(reason.contains("session state"), "{reason}");
            results.push(row.try_get::<_, String>("result")?);
        }
        assert_eq!(&decisions[2..], &[HookDecision::Block, HookDecision::Block]);
        assert_eq!(&decisions[..2], &[HookDecision::Allow, HookDecision::Allow]);
        results.sort_unstable();
        assert_eq!(results, ["allow", "allow", "block", "block"]);
        Ok(())
    })
}

#[test]
fn turn_end_stalls_continue_while_tool_rule_pass_failures_block() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        for kind in [HookEventType::Stop, HookEventType::StopFailure] {
            let event = tool_event(kind, json!({}));
            let response = failed_pass(pool, &event, None, DriverError::DeadlineExceeded).await?;
            assert_eq!(response.decision, HookDecision::Allow, "{kind:?}");
            let response =
                failed_pass(pool, &event, None, DriverError::DefinitionsUnavailable).await?;
            assert_eq!(response.decision, HookDecision::Allow, "{kind:?}");
        }
        for kind in [HookEventType::BeforeTool, HookEventType::PermissionRequest] {
            let event = tool_event(kind, json!({}));
            let response =
                failed_pass(pool, &event, None, DriverError::DefinitionsUnavailable).await?;
            assert_eq!(response.decision, HookDecision::Block, "{kind:?}");
        }
        Ok(())
    })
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
            Err(BeforeToolOwnershipError::Handler(HandlerError::SeamUnavailable { message })) => {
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
                Err(BeforeToolOwnershipError::Handler(HandlerError::SeamUnavailable {
                    message,
                })) => {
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
            // Only a call whose binding could not start is refused.
            Err(BeforeToolOwnershipError::Handler(HandlerError::SeamUnavailable { message }))
                if start =>
            {
                assert_eq!(message, STORE_UNAVAILABLE);
            }
            Err(BeforeToolOwnershipError::Handler(HandlerError::Handler { message })) if !start => {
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
        .context("starting a task binding with a broken store")?;
    Ok(())
}

#[test]
fn task_binding_completion_store_failure_warns_once_without_the_error() -> anyhow::Result<()> {
    store_failure_warns_once(HookEventType::AfterTool, false)
        .context("completing a task binding with a broken store")?;
    Ok(())
}

/// Types an absent receipt owner; a call through it would be a shell write nobody owns.
struct NoLedger;

impl ShellWriteLedger for NoLedger {
    async fn claimed_paths(
        &self,
        _: &Transaction<'_>,
        _: ShellCheckout<'_>,
        _: Option<&BTreeSet<String>>,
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
    fn submitted<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn queued_submitted<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        unexpected()
    }

    fn clear_submit<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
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

/// Run `case` over the tool ports, with a receipt owner whose ledger holds nothing.
async fn with_tools<T>(
    pool: &Arc<Pool>,
    turns: &dyn TurnComposer,
    binding: Option<WakeBinding<'_>>,
    execution_id: Option<&str>,
    case: impl AsyncFnOnce(&NativeTools<'_, ScriptedCheckout, NoLedger>) -> T,
) -> T {
    with_tools_at(
        pool,
        turns,
        binding,
        execution_id,
        (Instant::now() + Duration::from_secs(30), None),
        NoLedger,
        case,
    )
    .await
}

/// Run `case` over the tool ports, with the delivery's deadline and its shell settlement cutoff.
async fn with_tools_at<T, L: ShellWriteLedger>(
    pool: &Arc<Pool>,
    turns: &dyn TurnComposer,
    binding: Option<WakeBinding<'_>>,
    execution_id: Option<&str>,
    (deadline, cutoff): (Instant, Option<Instant>),
    ledger: L,
    case: impl AsyncFnOnce(&NativeTools<'_, ScriptedCheckout, L>) -> T,
) -> T {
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
    let receipts =
        ShellReceiptOwner::new(Arc::clone(pool), ledger, owner().scope, HUB).with_cutoff(cutoff);
    let tools = NativeTools {
        pool,
        turns,
        edits: &edits,
        receipts: &receipts,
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

/// The answers of the four shell receipt ports, in delivery order.
async fn receipt_answers(
    pool: &Arc<Pool>,
    binding: Option<WakeBinding<'_>>,
) -> [(&'static str, Result<Option<String>, HandlerError>); 4] {
    let data = json!({"tool_name": "Bash", "tool_input": {"command": "true"}});
    let before = tool_event(HookEventType::BeforeTool, data.clone());
    let after = tool_event(HookEventType::AfterTool, data);
    let mut background = after.clone();
    background.data.insert(
        "tool_response".to_owned(),
        json!("Command running in background with ID: job. Output is being written to: /tmp/job-receipt-fixture.log."),
    );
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
            (
                "job_tree",
                tools.receipt_job_tree(&background, &session).await,
            ),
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
fn every_receipt_port_requires_the_admitted_session() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        for (port, answer) in receipt_answers(pool, None).await {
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
    .context("opening a tool wait through the turn composer")?;
    Ok(())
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
    .context("resuming a tool start through the turn composer")?;
    Ok(())
}

#[test]
fn a_tool_finish_resumes_through_the_turn_composer() -> anyhow::Result<()> {
    reaches_the_composer_once(
        BeforeToolTurn::Finish,
        TurnStep::Resume(Some(ResumedTool::Finish)),
    )
    .context("resuming a tool finish through the turn composer")?;
    Ok(())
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

#[cfg(unix)]
const SHELL_CALL: &str = "deadline-call";
#[cfg(unix)]
const SHELL_TEST_CUTOFF: Duration = Duration::from_secs(3);
#[cfg(unix)]
const SHELL_TEST_CLEANUP: Duration = Duration::from_secs(5);

#[cfg(unix)]
#[derive(Clone, Copy)]
enum ShellWait {
    Checkout,
    Registration,
    Defer,
    Adoption,
    Binding,
}

#[cfg(unix)]
impl ShellWait {
    async fn hold(
        self,
        holder: &tokio_postgres::Transaction<'_>,
        root: &str,
    ) -> anyhow::Result<()> {
        match self {
            Self::Checkout => {
                let key = format!("hook-shell:{HUB}:{PROJECT}:{root}");
                holder
                    .query_one(
                        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                        &[&key],
                    )
                    .await?;
            }
            Self::Registration => {
                holder
                    .query_one(
                        "SELECT 1 FROM project_checkouts WHERE root_path = $1 FOR UPDATE",
                        &[&root],
                    )
                    .await?;
            }
            Self::Defer | Self::Adoption | Self::Binding => {
                let lock = gobby_core::session_variables::SessionVariableMutation {
                    session_id: SESSION,
                };
                let keys = gobby_core::session_variables::advisory_lock_keys(&lock);
                anyhow::ensure!(keys.len() == 1, "expected one session-variable key");
                holder
                    .query_one("SELECT pg_advisory_xact_lock(hashtext($1))", &[&keys[0]])
                    .await?;
            }
        }
        Ok(())
    }

    /// The lock type, mode and statement a backend waits with. `None`: the hook tries the lock
    /// again and again, and no backend waits.
    fn waits_with(self) -> Option<(&'static str, &'static str, &'static str)> {
        match self {
            Self::Checkout => None,
            Self::Registration => Some((
                "transactionid",
                "ShareLock",
                "SELECT EXISTS (%FROM worktrees%FROM project_checkouts%FOR SHARE%FROM clones%",
            )),
            Self::Defer | Self::Adoption | Self::Binding => Some((
                "advisory",
                "ExclusiveLock",
                "SELECT pg_advisory_xact_lock(hashtext($1))",
            )),
        }
    }

    async fn invoke(self, pool: &Arc<Pool>, deadline: Instant) -> Result<(), HandlerError> {
        let pending = matches!(self, Self::Defer);
        let event = tool_event(
            HookEventType::AfterTool,
            json!({
                "tool_name": "Bash",
                "_verification_pending": pending,
                "tool_result": pending.then_some("Command running in background with ID: task_1. Output is being written to: /tmp/shell-deadline-fixture.log."),
            }),
        );
        let turns = RecordedTurns::default();
        with_tools_at(
            pool,
            &turns,
            Some(owner()),
            Some(SHELL_CALL),
            (deadline, None),
            LaneShellLedger,
            async |tools| {
                let session = SESSION.to_string();
                match self {
                    Self::Checkout | Self::Registration | Self::Defer => {
                        tools
                            .record_worktree_shell_writes(&event, &session, None)
                            .await
                    }
                    Self::Adoption => tools.adopt_shell_writes(&event, &session, None).await,
                    Self::Binding => tools.complete_task_bindings(&event, &session).await,
                }
            },
        )
        .await
    }
}

#[cfg(unix)]
fn shell_checkout() -> anyhow::Result<(tempfile::TempDir, String)> {
    let temp = tempfile::tempdir()?;
    let init = std::process::Command::new("git")
        .args(["init", "-q", "--template="])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .current_dir(temp.path())
        .output()?;
    anyhow::ensure!(init.status.success(), "git init failed: {:?}", init.stderr);
    let root = temp.path().canonicalize()?.to_string_lossy().into_owned();
    Ok((temp, root))
}

#[cfg(unix)]
async fn shell_lock_witness(
    holder: &tokio_postgres::Transaction<'_>,
    phase: ShellWait,
    deadline: Instant,
) -> anyhow::Result<()> {
    let holder_pid: i32 = holder
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let Some((lock_type, mode, statement)) = phase.waits_with() else {
        tokio::time::sleep(SHELL_TEST_CUTOFF / 2).await;
        let waiting: bool = holder
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                 WHERE NOT granted AND $1 = ANY(pg_blocking_pids(pid)))",
                &[&holder_pid],
            )
            .await?
            .get(0);
        anyhow::ensure!(!waiting, "a backend waits for the held checkout");
        return Ok(());
    };
    let blocked_pid: i32 = loop {
        anyhow::ensure!(
            Instant::now() < deadline,
            "no blocker witness: no backend requested the expected {lock_type} {mode} behind the holder during the witness window"
        );
        let waiting = holder
            .query_opt(
                "SELECT DISTINCT waiting.pid FROM pg_locks AS waiting
                 WHERE NOT waiting.granted AND waiting.locktype = $1 AND waiting.mode = $2
                   AND $3 = ANY(pg_blocking_pids(waiting.pid))",
                &[&lock_type, &mode, &holder_pid],
            )
            .await?;
        if let Some(waiting) = waiting {
            break waiting.get(0);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    // The pool's runtime role can see the blocker graph, but not another backend's query text.
    // Only this isolated fixture's holder/observer returns to its login role, until rollback.
    holder
        .batch_execute("SET LOCAL ROLE NONE; SELECT pg_stat_clear_snapshot()")
        .await?;
    let sample = holder
        .query_opt(
            "SELECT query LIKE $2 FROM pg_stat_activity
         WHERE pid = $1 AND datname = current_database()",
            &[&blocked_pid, &statement],
        )
        .await?;
    anyhow::ensure!(
        sample.and_then(|row| row.get::<_, Option<bool>>(0)) == Some(true),
        "wrong or hidden phase: the blocked backend did not expose the expected settlement query"
    );
    Ok(())
}

#[cfg(unix)]
fn shell_wait_respects_cutoff(phase: ShellWait) -> anyhow::Result<()> {
    let (checkout, root) = shell_checkout()?;
    let started_at = OffsetDateTime::now_utc().unix_timestamp() as f64;
    let seeded = json!({
        "worktree_shell_calls": {SHELL_CALL: {
            "root": &root, "started_at": started_at, "attributable": true,
            "overlapped": false, "dirty": {}, "registration": Uuid::new_v4()
        }},
        "claimed_shell_snapshots": {SHELL_CALL: {"checkout_root": &root, "owned": {}}},
        "task_tool_bindings": {format!("codex:{SHELL_CALL}"): {"tool_name": "Bash", "pending": true}},
    });
    with_pool(seeded, async |pool| {
        pool.get().await?.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&HUB, &PROJECT, &root],
        ).await?;
        std::fs::write(checkout.path().join("edited.txt"), "original shell edit\n")?;
        if matches!(phase, ShellWait::Adoption) {
            ShellWait::Checkout
                .invoke(pool, Instant::now() + SHELL_TEST_CLEANUP)
                .await
                .map_err(|error| anyhow::anyhow!("pre-adoption settlement: {error:?}"))?;
        }
        let before = variables(pool).await?;
        if matches!(phase, ShellWait::Adoption) {
            assert!(before["worktree_shell_calls"][SHELL_CALL].is_null());
            assert!(
                before["session_unclaimed_edits"][&root]["edited.txt"].is_object(),
                "{before}"
            );
        }

        let mut client = pool.get().await?;
        let holder = client.build_transaction().start().await?;
        holder
            .batch_execute("SET LOCAL statement_timeout = '5s'")
            .await?;
        phase.hold(&holder, &root).await?;
        let deadline = Instant::now() + SHELL_TEST_CUTOFF;
        let pool_for_call = Arc::clone(pool);
        let mut contender =
            tokio::spawn(async move { phase.invoke(&pool_for_call, deadline).await });
        let witness = shell_lock_witness(&holder, phase, deadline).await;
        let early = contender.is_finished();
        // Taking a timeout on the join handle leaves the actual hook and its transaction alive.
        let observed = tokio::time::timeout_at(
            (deadline + Duration::from_millis(500)).into(),
            &mut contender,
        )
        .await;
        let released = holder.rollback().await;
        drop(client);
        let outcome = match observed {
            Ok(joined) => Ok(joined?),
            Err(elapsed) => {
                match tokio::time::timeout(SHELL_TEST_CLEANUP, &mut contender).await {
                    Ok(control) => assert_eq!(control?, Ok(()), "after releasing the fixture lock"),
                    Err(error) => {
                        contender.abort();
                        let _ = contender.await;
                        return Err(error.into());
                    }
                }
                Err(elapsed)
            }
        };
        released?;
        witness?;
        assert!(!early, "the hook ended before its cutoff: {outcome:?}");
        assert!(
            matches!(&outcome, Ok(Err(HandlerError::SeamUnavailable { message })) if message == "Scoped tool hook owner unavailable"),
            "the witnessed shell operation must return unavailable while its lock remains held: {outcome:?}"
        );
        let after = variables(pool).await?;
        assert_eq!(
            after, before,
            "a deadline failure must preserve the recorded state"
        );
        if matches!(phase, ShellWait::Checkout) {
            let retry_deadline = Instant::now() + SHELL_TEST_CLEANUP;
            assert_eq!(phase.invoke(pool, retry_deadline).await, Ok(()));
            let settled = variables(pool).await?;
            assert!(settled["worktree_shell_calls"][SHELL_CALL].is_null());
            assert!(
                settled["session_unclaimed_edits"][&root]["edited.txt"].is_object(),
                "{settled}"
            );
            assert_eq!(phase.invoke(pool, retry_deadline).await, Ok(()));
            assert_eq!(variables(pool).await?, settled, "the receipt settled twice");
        } else if matches!(phase, ShellWait::Defer) {
            assert_eq!(
                phase
                    .invoke(pool, Instant::now() + SHELL_TEST_CLEANUP)
                    .await,
                Ok(())
            );
            let stored = variables(pool).await?;
            let call = &stored["worktree_shell_calls"][SHELL_CALL];
            assert_eq!(call["job_id"], "task_1");
            assert_eq!(call["output_path"], "/tmp/shell-deadline-fixture.log");
            assert_eq!(call["pending_receipt"], false);
        }
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn after_tool_shell_checkout_lock_uses_delivery_cutoff() -> anyhow::Result<()> {
    shell_wait_respects_cutoff(ShellWait::Checkout).context("waiting for the checkout lock")?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn shell_registration_read_respects_cutoff() -> anyhow::Result<()> {
    shell_wait_respects_cutoff(ShellWait::Registration).context("reading shell registration")?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn shell_background_defer_respects_cutoff() -> anyhow::Result<()> {
    shell_wait_respects_cutoff(ShellWait::Defer).context("deferring a background shell call")?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn shell_adoption_respects_cutoff_after_settlement() -> anyhow::Result<()> {
    shell_wait_respects_cutoff(ShellWait::Adoption).context("adopting settled shell writes")?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn after_tool_bash_binding_respects_shell_cutoff() -> anyhow::Result<()> {
    shell_wait_respects_cutoff(ShellWait::Binding).context("completing a Bash task binding")?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn shell_claim_retry_exhaustion_under_outer_cutoff_keeps_receipt() -> anyhow::Result<()> {
    use crate::hook_edit_owners::claim_retry_probe::{self, Progress};

    let (checkout, root) = shell_checkout()?;
    let task = Uuid::new_v4();
    let started_at = OffsetDateTime::now_utc().unix_timestamp() as f64;
    let seeded = json!({
        "claimed_tasks": {(task.to_string()): "#1"},
        "claimed_shell_snapshots": {SHELL_CALL: {"checkout_root": &root, "owned": {}}},
        "task_selection_history": [{"epoch": "1970-01-01T00:01:40.000000", "task_id": task}],
        "worktree_shell_calls": {SHELL_CALL: {
            "root": &root, "started_at": started_at, "task_started_at": 120.0,
            "attributable": true, "overlapped": false, "dirty": {}, "registration": Uuid::new_v4()
        }},
    });
    with_pool(seeded, async |pool| {
        let mut client = pool.get().await?;
        client.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&HUB, &PROJECT, &root],
        ).await?;
        client
            .execute(
                "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
             VALUES ($1, $2, 1, 'Selected shell claim', $3)",
                &[&task, &PROJECT, &SESSION],
            )
            .await?;
        std::fs::write(checkout.path().join("edited.txt"), "selected shell edit\n")?;
        let before = variables(pool).await?;
        let holder = client.build_transaction().start().await?;
        holder
            .batch_execute("SET LOCAL statement_timeout = '5s'")
            .await?;
        holder
            .query_one("SELECT id FROM tasks WHERE id = $1 FOR UPDATE", &[&task])
            .await?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let pool_for_call = Arc::clone(pool);
        let mut contender = tokio::spawn(async move {
            claim_retry_probe::observe(
                deadline,
                ShellWait::Checkout.invoke(&pool_for_call, deadline),
            )
            .await
        });
        let observed =
            tokio::time::timeout_at((deadline + SHELL_TEST_CLEANUP).into(), &mut contender).await;
        let released = holder.rollback().await;
        drop(client);
        let (outcome, progress) = match observed {
            Ok(result) => result?,
            Err(error) => {
                if tokio::time::timeout(SHELL_TEST_CLEANUP, &mut contender)
                    .await
                    .is_err()
                {
                    contender.abort();
                    let _ = contender.await;
                }
                return Err(error.into());
            }
        };
        released?;
        assert_ne!(
            progress,
            Progress::Entry,
            "the selected claim queries were not observed"
        );
        assert_eq!(
            progress,
            Progress::LastWindow,
            "the selected claim did not reach retry exhaustion"
        );
        let after = variables(pool).await?;
        if outcome.is_ok() {
            assert!(
                after["worktree_shell_calls"][SHELL_CALL].is_null(),
                "legacy settlement did not retire the receipt"
            );
            assert!(
                after["session_unclaimed_edits"][&root]["edited.txt"].is_object(),
                "legacy settlement did not persist unclaimed credit"
            );
        }
        assert!(
            matches!(&outcome, Err(HandlerError::SeamUnavailable { message }) if message == "Scoped tool hook owner unavailable"),
            "an exhausted outer cutoff cannot downgrade a selected edit to unclaimed: {outcome:?}"
        );
        assert_eq!(
            after["claimed_shell_snapshots"][SHELL_CALL],
            before["claimed_shell_snapshots"][SHELL_CALL]
        );
        assert_eq!(after, before);
        let had_edits: bool = pool
            .get()
            .await?
            .query_one("SELECT had_edits FROM sessions WHERE id = $1", &[&SESSION])
            .await?
            .get(0);
        assert!(!had_edits);
        Ok(())
    })
}
