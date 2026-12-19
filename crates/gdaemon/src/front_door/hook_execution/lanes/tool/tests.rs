use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::handlers::skill_interceptor::{
    InstalledSkill, SkillInterceptionError, SkillMetadataSource,
};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use super::*;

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
    F: AsyncFnOnce(&Pool) -> anyhow::Result<()>,
{
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-tool-lane-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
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
